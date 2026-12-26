//! Standard Model Context Protocol (MCP) client supporting both lazy-start
//! `stdio` subprocesses and Streamable HTTP (`application/json` + `text/event-stream`).
//!
//! All transport operations are strictly synchronous (`std::process::Command`
//! without any shell wrapper, and `ureq` 2.x with optional `https` TLS feature).

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::bin_resolve::{apply_linux_session_env, resolve_binary};
use crate::policy::{ToolError, ToolOutput, ToolSpec, ToolTier, sanitize_preview, truncate_utf8};
use crate::registry::{ExecutionContext, ToolHandler, ToolRegistry};

/// MCP protocol version negotiated during `initialize`.
pub const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

/// Maximum size in bytes of tool output returned from an MCP `tools/call`.
pub const MAX_MCP_OUTPUT_BYTES: usize = 16 * 1024;

/// Default HTTP request timeout for Streamable HTTP MCP servers.
pub const DEFAULT_HTTP_TIMEOUT: Duration = Duration::from_secs(30);

/// Maximum number of non-matching server notifications skipped while reading a
/// JSON-RPC response on a stdio stream before failing closed.
const MAX_SKIPPED_NOTIFICATIONS: usize = 64;

const fn default_true() -> bool {
    true
}

const fn default_confirm_required() -> ToolTier {
    ToolTier::ConfirmRequired
}

/// Transport configuration for an MCP server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum McpTransport {
    /// Local child process speaking newline-delimited JSON-RPC 2.0 on stdin/stdout.
    Stdio {
        /// Executable binary path or name (never passed through a shell).
        command: String,
        /// Literal argv arguments.
        #[serde(default)]
        args: Vec<String>,
        /// Additional environment variables for the child process.
        #[serde(default)]
        env: BTreeMap<String, String>,
    },
    /// Remote or local Streamable HTTP MCP server (`POST` JSON-RPC 2.0).
    Http {
        /// Endpoint URL (`http://` or `https://`).
        url: String,
        /// Optional extra HTTP headers (e.g. `Authorization`).
        #[serde(default)]
        headers: BTreeMap<String, String>,
    },
}

/// Configuration for one MCP server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerConfig {
    /// Stable identifier used for tool namespacing (`mcp__<id>__<tool>`).
    pub id: String,
    /// Whether this MCP server is enabled.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Transport configuration (`stdio` or `http`).
    pub transport: McpTransport,
    /// Default safety tier for tools discovered from this server (`confirm_required` by default).
    #[serde(default = "default_confirm_required")]
    pub default_tier: ToolTier,
    /// Optional per-tool tier overrides keyed by raw MCP tool name.
    #[serde(default)]
    pub tool_tiers: BTreeMap<String, ToolTier>,
}

/// Sanitize an arbitrary identifier segment to `[a-zA-Z0-9_-]`.
#[must_use]
pub fn sanitize_identifier(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() {
        "unnamed".to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Build a model-safe namespaced tool name `mcp__<server_id>__<tool_name>`
/// containing only `[a-zA-Z0-9_-]` characters.
#[must_use]
pub fn namespaced_tool_name(server_id: &str, tool_name: &str) -> String {
    format!(
        "mcp__{}__{}",
        sanitize_identifier(server_id),
        sanitize_identifier(tool_name)
    )
}

/// Metadata for one discovered MCP tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpToolInfo {
    /// Original tool name reported by the MCP server.
    pub raw_name: String,
    /// Sanitized model-visible name (`mcp__<server_id>__<tool_name>`).
    pub namespaced_name: String,
    /// Human-readable description from `tools/list`.
    pub description: String,
    /// JSON Schema for the tool input object.
    pub input_schema: Value,
    /// Resolved safety tier (`tool_tiers` override or `default_tier`).
    pub tier: ToolTier,
}

impl McpToolInfo {
    /// Convert this MCP tool descriptor into a registry [`ToolSpec`].
    #[must_use]
    pub fn to_spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.namespaced_name.clone(),
            description: self.description.clone(),
            parameters: self.input_schema.clone(),
            tier: self.tier,
        }
    }
}

/// Low-level JSON-RPC 2.0 transport boundary used by [`McpSession`].
pub trait JsonRpcTransport: Send {
    /// Send a JSON-RPC 2.0 request (with `"id"`) and return the parsed JSON response object.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::McpError`] on I/O, HTTP, or framing errors.
    fn send_request(&mut self, request: &Value) -> Result<Value, ToolError>;

    /// Send a JSON-RPC 2.0 notification (no `"id"`).
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::McpError`] on I/O or HTTP errors.
    fn send_notification(&mut self, notification: &Value) -> Result<(), ToolError>;

    /// Cleanly shut down the underlying transport.
    fn close(&mut self) {}
}

/// Line-delimited JSON-RPC 2.0 transport over any `BufRead` + `Write` pair.
///
/// Used both by [`StdioMcpClient`] and offline unit tests.
pub struct FramedIoTransport<R: BufRead + Send, W: Write + Send> {
    reader: R,
    writer: W,
}

impl<R: BufRead + Send, W: Write + Send> FramedIoTransport<R, W> {
    /// Wrap a buffered reader and writer as a line-delimited JSON-RPC 2.0 transport.
    #[must_use]
    pub const fn new(reader: R, writer: W) -> Self {
        Self { reader, writer }
    }

    fn write_frame(&mut self, payload: &Value) -> Result<(), ToolError> {
        let line = serde_json::to_string(payload)
            .map_err(|err| ToolError::McpError(format!("failed to serialize JSON-RPC: {err}")))?;
        self.writer
            .write_all(line.as_bytes())
            .and_then(|()| self.writer.write_all(b"\n"))
            .and_then(|()| self.writer.flush())
            .map_err(|err| ToolError::McpError(format!("failed to write MCP stdio frame: {err}")))
    }
}

impl<R: BufRead + Send, W: Write + Send> JsonRpcTransport for FramedIoTransport<R, W> {
    fn send_request(&mut self, request: &Value) -> Result<Value, ToolError> {
        let expected_id = request.get("id").cloned().ok_or_else(|| {
            ToolError::McpError("JSON-RPC request is missing an 'id' field".to_owned())
        })?;
        self.write_frame(request)?;

        let mut skipped = 0usize;
        let mut line = String::new();
        loop {
            line.clear();
            let bytes = self.reader.read_line(&mut line).map_err(|err| {
                ToolError::McpError(format!("failed reading MCP stdio response: {err}"))
            })?;
            if bytes == 0 {
                return Err(ToolError::McpError(
                    "MCP stdio server closed stdout unexpectedly".to_owned(),
                ));
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let msg: Value = serde_json::from_str(trimmed).map_err(|err| {
                ToolError::McpError(format!(
                    "malformed JSON-RPC response from MCP server: {err}"
                ))
            })?;
            if !msg.is_object() {
                return Err(ToolError::McpError(
                    "malformed JSON-RPC response: expected JSON object".to_owned(),
                ));
            }
            // Skip asynchronous server notifications (no `id` field).
            if msg.get("id").is_none() || msg.get("id") == Some(&Value::Null) {
                if msg.get("method").is_some() {
                    skipped += 1;
                    if skipped > MAX_SKIPPED_NOTIFICATIONS {
                        return Err(ToolError::McpError(
                            "too many server notifications while awaiting JSON-RPC response"
                                .to_owned(),
                        ));
                    }
                    continue;
                }
                return Err(ToolError::McpError(
                    "malformed JSON-RPC response: missing 'id' field".to_owned(),
                ));
            }
            if msg.get("id") == Some(&expected_id) {
                return Ok(msg);
            }
            return Err(ToolError::McpError(format!(
                "mismatched JSON-RPC response id: expected {expected_id}, got {}",
                msg.get("id").unwrap_or(&Value::Null)
            )));
        }
    }

    fn send_notification(&mut self, notification: &Value) -> Result<(), ToolError> {
        self.write_frame(notification)
    }
}

/// Core protocol state machine speaking MCP JSON-RPC 2.0 over any [`JsonRpcTransport`].
pub struct McpSession<T: JsonRpcTransport> {
    server_id: String,
    default_tier: ToolTier,
    tool_tiers: BTreeMap<String, ToolTier>,
    transport: T,
    next_id: u64,
    initialized: bool,
}

impl<T: JsonRpcTransport> McpSession<T> {
    /// Construct a new uninitialized [`McpSession`].
    #[must_use]
    pub fn new(
        server_id: impl Into<String>,
        default_tier: ToolTier,
        tool_tiers: BTreeMap<String, ToolTier>,
        transport: T,
    ) -> Self {
        Self {
            server_id: server_id.into(),
            default_tier,
            tool_tiers,
            transport,
            next_id: 1,
            initialized: false,
        }
    }

    /// Return whether the MCP `initialize` handshake has succeeded.
    #[must_use]
    pub const fn is_initialized(&self) -> bool {
        self.initialized
    }

    /// Perform the MCP `initialize` -> `notifications/initialized` handshake.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::McpError`] on transport or protocol errors.
    pub fn initialize(&mut self) -> Result<Value, ToolError> {
        let params = json!({
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {
                "name": "softwake",
                "version": env!("CARGO_PKG_VERSION"),
            }
        });
        let result = self.request("initialize", &params)?;
        let notification = json!({
            "jsonrpc": "2.0",
            "method": "notifications/initialized",
        });
        self.transport.send_notification(&notification)?;
        self.initialized = true;
        Ok(result)
    }

    /// Call `tools/list` and return namespaced [`McpToolInfo`] descriptors.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::McpError`] if the session is not initialized or the
    /// server returns an invalid tool list.
    pub fn list_tools(&mut self) -> Result<Vec<McpToolInfo>, ToolError> {
        if !self.initialized {
            return Err(ToolError::McpError(
                "MCP session must be initialized before calling tools/list".to_owned(),
            ));
        }
        let result = self.request("tools/list", &json!({}))?;
        let tools_val = result
            .get("tools")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                ToolError::McpError("MCP tools/list response missing 'tools' array".to_owned())
            })?;

        let mut tools = Vec::with_capacity(tools_val.len());
        for entry in tools_val {
            let raw_name = entry
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    ToolError::McpError("MCP tool descriptor missing non-empty 'name'".to_owned())
                })?
                .to_owned();
            let description = entry
                .get("description")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let input_schema = entry
                .get("inputSchema")
                .cloned()
                .filter(Value::is_object)
                .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
            let tier = self
                .tool_tiers
                .get(&raw_name)
                .copied()
                .unwrap_or(self.default_tier);
            let namespaced_name = namespaced_tool_name(&self.server_id, &raw_name);
            tools.push(McpToolInfo {
                raw_name,
                namespaced_name,
                description,
                input_schema,
                tier,
            });
        }
        Ok(tools)
    }

    /// Call `tools/call` for `raw_tool_name` with JSON `arguments`, parsing text
    /// content items cleanly and bounding the returned output to [`MAX_MCP_OUTPUT_BYTES`].
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::McpError`] if the session is not initialized or the
    /// remote JSON-RPC call fails.
    pub fn call_tool(
        &mut self,
        raw_tool_name: &str,
        arguments: &Value,
    ) -> Result<ToolOutput, ToolError> {
        if !self.initialized {
            return Err(ToolError::McpError(
                "MCP session must be initialized before calling tools/call".to_owned(),
            ));
        }
        let params = json!({
            "name": raw_tool_name,
            "arguments": arguments,
        });
        let result = self.request("tools/call", &params)?;
        let is_error = result
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false);

        let content_text = extract_mcp_content_text(&result);
        let bounded = truncate_utf8(&content_text, MAX_MCP_OUTPUT_BYTES);
        let summary = if is_error {
            format!("MCP tool '{raw_tool_name}' returned an error")
        } else {
            format!(
                "MCP tool '{raw_tool_name}' completed: {}",
                sanitize_preview(&bounded, 80)
            )
        };

        if is_error {
            Ok(ToolOutput::failure(bounded, summary))
        } else {
            Ok(ToolOutput::success(bounded, summary))
        }
    }

    /// Close the underlying transport.
    pub fn close(&mut self) {
        self.transport.close();
        self.initialized = false;
    }

    fn request(&mut self, method: &str, params: &Value) -> Result<Value, ToolError> {
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let response = self.transport.send_request(&payload)?;
        validate_json_rpc_response(&response, id)
    }
}

fn validate_json_rpc_response(response: &Value, expected_id: u64) -> Result<Value, ToolError> {
    let Some(obj) = response.as_object() else {
        return Err(ToolError::McpError(
            "malformed JSON-RPC response: expected object".to_owned(),
        ));
    };
    if obj.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return Err(ToolError::McpError(
            "malformed JSON-RPC response: jsonrpc must be \"2.0\"".to_owned(),
        ));
    }
    if obj.get("id").and_then(Value::as_u64) != Some(expected_id) {
        return Err(ToolError::McpError(format!(
            "JSON-RPC response id mismatch (expected {expected_id})"
        )));
    }
    if let Some(err_obj) = obj.get("error") {
        let code = err_obj.get("code").and_then(Value::as_i64).unwrap_or(-1);
        let message = err_obj
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown MCP error");
        return Err(ToolError::McpError(format!(
            "MCP JSON-RPC error ({code}): {message}"
        )));
    }
    obj.get("result").cloned().ok_or_else(|| {
        ToolError::McpError("malformed JSON-RPC response: missing 'result' field".to_owned())
    })
}

fn extract_mcp_content_text(result: &Value) -> String {
    let Some(items) = result.get("content").and_then(Value::as_array) else {
        return match result.get("content") {
            Some(Value::String(s)) => s.clone(),
            Some(other) => other.to_string(),
            None => String::new(),
        };
    };

    let mut parts = Vec::new();
    for item in items {
        if let Some(text) = item.get("text").and_then(Value::as_str) {
            parts.push(text.to_owned());
        } else if let Some(resource_text) = item
            .get("resource")
            .and_then(|r| r.get("text"))
            .and_then(Value::as_str)
        {
            parts.push(resource_text.to_owned());
        } else if let Some(kind) = item.get("type").and_then(Value::as_str) {
            parts.push(format!("[{kind} content]"));
        }
    }
    parts.join("\n")
}

/// Child-process stdio transport with clean drop/shutdown reaping.
struct ChildStdioTransport {
    child: Child,
    framed: Option<FramedIoTransport<BufReader<ChildStdout>, ChildStdin>>,
}

impl ChildStdioTransport {
    fn spawn(
        command: &str,
        args: &[String],
        env: &BTreeMap<String, String>,
    ) -> Result<Self, ToolError> {
        if command.trim().is_empty() {
            return Err(ToolError::McpError(
                "stdio MCP command must not be empty".to_owned(),
            ));
        }
        let resolved = resolve_binary(command).unwrap_or_else(|| PathBuf::from(command));
        let mut cmd = Command::new(&resolved);
        apply_linux_session_env(&mut cmd);
        let mut child = cmd
            .args(args)
            .envs(env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|err| {
                ToolError::McpError(format!(
                    "failed to spawn MCP stdio server '{command}': {err}"
                ))
            })?;

        let stdin = child.stdin.take().ok_or_else(|| {
            ToolError::McpError("failed to capture stdin of MCP stdio server".to_owned())
        })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            ToolError::McpError("failed to capture stdout of MCP stdio server".to_owned())
        })?;

        Ok(Self {
            child,
            framed: Some(FramedIoTransport::new(BufReader::new(stdout), stdin)),
        })
    }

    fn has_exited(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(Some(_)))
    }

    fn shutdown_child(&mut self) {
        // Drop stdin first so well-behaved stdio servers exit cleanly on EOF.
        let _ = self.framed.take();

        let deadline = Instant::now() + Duration::from_millis(250);
        loop {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(20));
                }
                _ => break,
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for ChildStdioTransport {
    fn drop(&mut self) {
        self.shutdown_child();
    }
}

impl JsonRpcTransport for ChildStdioTransport {
    fn send_request(&mut self, request: &Value) -> Result<Value, ToolError> {
        let framed = self.framed.as_mut().ok_or_else(|| {
            ToolError::McpError("MCP stdio transport has already been shut down".to_owned())
        })?;
        framed.send_request(request)
    }

    fn send_notification(&mut self, notification: &Value) -> Result<(), ToolError> {
        let framed = self.framed.as_mut().ok_or_else(|| {
            ToolError::McpError("MCP stdio transport has already been shut down".to_owned())
        })?;
        framed.send_notification(notification)
    }

    fn close(&mut self) {
        self.shutdown_child();
    }
}

/// Lazy-start stdio MCP client.
///
/// Never spawns a child process during construction; the subprocess is launched
/// only when [`Self::ensure_connected`] is called (while `Awake`) and cleanly
/// terminated/reaped on [`Self::shutdown`].
pub struct StdioMcpClient {
    config: McpServerConfig,
    session: Mutex<Option<McpSession<ChildStdioTransport>>>,
}

impl std::fmt::Debug for StdioMcpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StdioMcpClient")
            .field("id", &self.config.id)
            .field("connected", &self.is_connected())
            .finish_non_exhaustive()
    }
}

impl StdioMcpClient {
    /// Create a lazy-start [`StdioMcpClient`] without spawning any child process.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::McpError`] if `config.transport` is not [`McpTransport::Stdio`].
    pub fn new(config: McpServerConfig) -> Result<Self, ToolError> {
        if !matches!(config.transport, McpTransport::Stdio { .. }) {
            return Err(ToolError::McpError(format!(
                "server '{}' is not configured for stdio transport",
                config.id
            )));
        }
        Ok(Self {
            config,
            session: Mutex::new(None),
        })
    }

    /// Return the server identifier.
    #[must_use]
    pub fn server_id(&self) -> &str {
        &self.config.id
    }

    /// Return `true` if a child session is currently active.
    #[must_use]
    pub fn is_connected(&self) -> bool {
        self.session
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    /// Lazily spawn the stdio MCP server and run the MCP `initialize` handshake.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::Disabled`] if the server is disabled, or
    /// [`ToolError::McpError`] if spawning or handshake fails.
    pub fn ensure_connected(&self) -> Result<(), ToolError> {
        if !self.config.enabled {
            return Err(ToolError::Disabled(format!(
                "MCP server '{}' is disabled",
                self.config.id
            )));
        }
        let mut guard = self.session.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.is_some() {
            return Ok(());
        }
        let McpTransport::Stdio { command, args, env } = &self.config.transport else {
            return Err(ToolError::McpError("expected stdio transport".to_owned()));
        };
        let transport = ChildStdioTransport::spawn(command, args, env)?;
        let mut session = McpSession::new(
            self.config.id.clone(),
            self.config.default_tier,
            self.config.tool_tiers.clone(),
            transport,
        );
        session.initialize()?;
        *guard = Some(session);
        Ok(())
    }

    /// Connect if needed and call `tools/list`.
    ///
    /// Clears the cached session if the stdio subprocess crashes or closes its pipe
    /// so the next awake call respawns cleanly.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError`] on connection or protocol failure.
    pub fn list_tools(&self) -> Result<Vec<McpToolInfo>, ToolError> {
        self.ensure_connected()?;
        let mut guard = self.session.lock().unwrap_or_else(PoisonError::into_inner);
        let result = {
            let session = guard.as_mut().ok_or_else(|| {
                ToolError::McpError("MCP stdio session disconnected unexpectedly".to_owned())
            })?;
            let res = session.list_tools();
            let dead = res
                .as_ref()
                .is_err_and(|err| is_stdio_transport_broken(err) || session.transport.has_exited());
            (res, dead)
        };
        if result.1
            && let Some(mut dead_session) = guard.take()
        {
            dead_session.close();
        }
        result.0
    }

    /// Connect if needed and call `tools/call`.
    ///
    /// Clears the cached session if the stdio subprocess crashes or closes its pipe
    /// so the next awake call respawns cleanly.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError`] on connection or protocol failure.
    pub fn call_tool(
        &self,
        raw_tool_name: &str,
        arguments: &Value,
    ) -> Result<ToolOutput, ToolError> {
        self.ensure_connected()?;
        let mut guard = self.session.lock().unwrap_or_else(PoisonError::into_inner);
        let result = {
            let session = guard.as_mut().ok_or_else(|| {
                ToolError::McpError("MCP stdio session disconnected unexpectedly".to_owned())
            })?;
            let res = session.call_tool(raw_tool_name, arguments);
            let dead = res
                .as_ref()
                .is_err_and(|err| is_stdio_transport_broken(err) || session.transport.has_exited());
            (res, dead)
        };
        if result.1
            && let Some(mut dead_session) = guard.take()
        {
            dead_session.close();
        }
        result.0
    }

    /// Gracefully close stdin, wait briefly, and kill/reap the child process.
    pub fn shutdown(&self) {
        let mut guard = self.session.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(mut session) = guard.take() {
            session.close();
        }
    }
}

fn is_stdio_transport_broken(err: &ToolError) -> bool {
    let ToolError::McpError(msg) = err else {
        return false;
    };
    msg.contains("closed stdout unexpectedly")
        || msg.contains("failed to write MCP stdio frame")
        || msg.contains("failed reading MCP stdio response")
        || msg.contains("already been shut down")
}

/// Validate a Streamable HTTP MCP endpoint URL (`http://` or `https://` only).
///
/// # Errors
///
/// Returns [`ToolError::McpError`] if the URL scheme is unsupported, contains
/// whitespace/control characters, or has an empty host.
pub fn validate_mcp_http_url(url: &str) -> Result<(), ToolError> {
    let trimmed = url.trim();
    if trimmed.is_empty() || trimmed != url {
        return Err(ToolError::McpError(
            "MCP HTTP URL must not be empty or have surrounding whitespace".to_owned(),
        ));
    }
    if url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(ToolError::McpError(
            "MCP HTTP URL must not contain whitespace or control characters".to_owned(),
        ));
    }
    let rest = if let Some(r) = url.strip_prefix("https://") {
        r
    } else if let Some(r) = url.strip_prefix("http://") {
        r
    } else {
        return Err(ToolError::McpError(
            "MCP HTTP URL must use http:// or https:// scheme".to_owned(),
        ));
    };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    if host.is_empty() {
        return Err(ToolError::McpError(
            "MCP HTTP URL must include a non-empty host".to_owned(),
        ));
    }
    Ok(())
}

/// Raw HTTP response returned by [`HttpTransport`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    /// HTTP status code (e.g. `200`, `202`).
    pub status: u16,
    /// `Content-Type` response header value, if present.
    pub content_type: Option<String>,
    /// `Mcp-Session-Id` response header value, if present.
    pub session_id: Option<String>,
    /// UTF-8 response body.
    pub body: String,
}

/// Mockable synchronous HTTP transport boundary for Streamable HTTP MCP.
pub trait HttpTransport: Send + Sync {
    /// Issue an HTTP `POST` with a JSON body and headers.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::McpError`] on TLS gating or network transport errors.
    fn post_json(
        &self,
        url: &str,
        headers: &[(String, String)],
        body: &str,
    ) -> Result<HttpResponse, ToolError>;
}

/// Live Streamable HTTP transport backed by `ureq` 2.x.
#[derive(Debug, Clone)]
pub struct UreqHttpTransport {
    timeout: Duration,
}

impl Default for UreqHttpTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl UreqHttpTransport {
    /// Construct a `ureq` transport with [`DEFAULT_HTTP_TIMEOUT`].
    #[must_use]
    pub const fn new() -> Self {
        Self {
            timeout: DEFAULT_HTTP_TIMEOUT,
        }
    }

    /// Override the HTTP request timeout.
    #[must_use]
    pub const fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

impl HttpTransport for UreqHttpTransport {
    fn post_json(
        &self,
        url: &str,
        headers: &[(String, String)],
        body: &str,
    ) -> Result<HttpResponse, ToolError> {
        validate_mcp_http_url(url)?;

        #[cfg(not(feature = "https"))]
        if url.starts_with("https://") {
            return Err(ToolError::McpError(
                "HTTPS MCP servers require TLS support; rebuild with `--features https`".to_owned(),
            ));
        }

        let agent = ureq::AgentBuilder::new().timeout(self.timeout).build();
        let mut req = agent
            .post(url)
            .set("Content-Type", "application/json")
            .set("Accept", "application/json, text/event-stream");
        for (key, value) in headers {
            req = req.set(key, value);
        }

        match req.send_string(body) {
            Ok(resp) => Ok(extract_ureq_response(resp)),
            Err(ureq::Error::Status(_status, resp)) => Ok(extract_ureq_response(resp)),
            Err(ureq::Error::Transport(err)) => Err(ToolError::McpError(format!(
                "MCP HTTP request failed: {err}"
            ))),
        }
    }
}

fn extract_ureq_response(resp: ureq::Response) -> HttpResponse {
    let status = resp.status();
    let content_type = resp.header("content-type").map(str::to_owned);
    let session_id = resp.header("mcp-session-id").map(str::to_owned);
    let body = resp.into_string().unwrap_or_default();
    HttpResponse {
        status,
        content_type,
        session_id,
        body,
    }
}

/// Parse a `text/event-stream` SSE body from a Streamable HTTP MCP server,
/// extracting the JSON-RPC response matching `expected_id` (or the first
/// JSON-RPC message if `expected_id` is `None`).
///
/// # Errors
///
/// Returns [`ToolError::McpError`] if no valid JSON-RPC message is present or
/// if a `data:` event contains malformed JSON.
pub fn parse_sse_json_rpc(body: &str, expected_id: Option<&Value>) -> Result<Value, ToolError> {
    let mut current_data = Vec::<String>::new();
    let mut parsed_messages = Vec::<Value>::new();

    for raw_line in body.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() {
            if !current_data.is_empty() {
                let joined = current_data.join("\n");
                current_data.clear();
                let trimmed = joined.trim();
                if !trimmed.is_empty() && trimmed != "[DONE]" {
                    let msg: Value = serde_json::from_str(trimmed).map_err(|err| {
                        ToolError::McpError(format!("malformed JSON in MCP SSE data event: {err}"))
                    })?;
                    parsed_messages.push(msg);
                }
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("data:") {
            let data_line = rest.strip_prefix(' ').unwrap_or(rest);
            current_data.push(data_line.to_owned());
        }
    }

    if !current_data.is_empty() {
        let joined = current_data.join("\n");
        let trimmed = joined.trim();
        if !trimmed.is_empty() && trimmed != "[DONE]" {
            let msg: Value = serde_json::from_str(trimmed).map_err(|err| {
                ToolError::McpError(format!("malformed JSON in MCP SSE data event: {err}"))
            })?;
            parsed_messages.push(msg);
        }
    }

    if let Some(id) = expected_id {
        if let Some(found) = parsed_messages.iter().find(|m| m.get("id") == Some(id)) {
            return Ok(found.clone());
        }
    } else if let Some(first) = parsed_messages.into_iter().next() {
        return Ok(first);
    }

    Err(ToolError::McpError(
        "MCP SSE stream did not contain a matching JSON-RPC response".to_owned(),
    ))
}

/// [`JsonRpcTransport`] implementation speaking Streamable HTTP MCP over an [`HttpTransport`].
pub struct HttpMcpTransport {
    url: String,
    headers: BTreeMap<String, String>,
    session_id: Option<String>,
    http: Arc<dyn HttpTransport>,
}

impl HttpMcpTransport {
    /// Construct a new [`HttpMcpTransport`] with a validated endpoint URL.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::McpError`] if `url` fails [`validate_mcp_http_url`].
    pub fn new(
        url: impl Into<String>,
        headers: BTreeMap<String, String>,
        http: Arc<dyn HttpTransport>,
    ) -> Result<Self, ToolError> {
        let url = url.into();
        validate_mcp_http_url(&url)?;
        Ok(Self {
            url,
            headers,
            session_id: None,
            http,
        })
    }

    /// Return the currently tracked `Mcp-Session-Id`, if any.
    #[must_use]
    pub fn session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    fn build_headers(&self) -> Vec<(String, String)> {
        let mut out: Vec<(String, String)> = self
            .headers
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        if let Some(sid) = &self.session_id {
            out.push(("Mcp-Session-Id".to_owned(), sid.clone()));
        }
        out
    }

    fn send_raw(&mut self, payload: &Value) -> Result<HttpResponse, ToolError> {
        let body = serde_json::to_string(payload)
            .map_err(|err| ToolError::McpError(format!("failed to serialize JSON-RPC: {err}")))?;
        let headers = self.build_headers();
        let resp = self.http.post_json(&self.url, &headers, &body)?;
        if let Some(sid) = &resp.session_id
            && !sid.is_empty()
        {
            self.session_id = Some(sid.clone());
        }
        if !(200..300).contains(&resp.status) {
            return Err(ToolError::McpError(format!(
                "MCP HTTP server returned status {}: {}",
                resp.status,
                sanitize_preview(&resp.body, 200)
            )));
        }
        Ok(resp)
    }
}

impl JsonRpcTransport for HttpMcpTransport {
    fn send_request(&mut self, request: &Value) -> Result<Value, ToolError> {
        let resp = self.send_raw(request)?;
        let content_type = resp
            .content_type
            .as_deref()
            .unwrap_or("application/json")
            .to_ascii_lowercase();

        if content_type.contains("text/event-stream") {
            return parse_sse_json_rpc(&resp.body, request.get("id"));
        }

        let trimmed = resp.body.trim();
        if trimmed.is_empty() {
            return Err(ToolError::McpError(
                "MCP HTTP server returned an empty body for JSON-RPC request".to_owned(),
            ));
        }

        serde_json::from_str(trimmed).map_err(|err| {
            ToolError::McpError(format!(
                "malformed JSON-RPC response from MCP HTTP server: {err}"
            ))
        })
    }

    fn send_notification(&mut self, notification: &Value) -> Result<(), ToolError> {
        let _resp = self.send_raw(notification)?;
        Ok(())
    }

    fn close(&mut self) {
        self.session_id = None;
    }
}

/// Lazy-start Streamable HTTP MCP client.
pub struct HttpMcpClient {
    config: McpServerConfig,
    http: Arc<dyn HttpTransport>,
    session: Mutex<Option<McpSession<HttpMcpTransport>>>,
}

impl std::fmt::Debug for HttpMcpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpMcpClient")
            .field("id", &self.config.id)
            .field("connected", &self.is_connected())
            .finish_non_exhaustive()
    }
}

impl HttpMcpClient {
    /// Create a Streamable HTTP MCP client backed by [`UreqHttpTransport`].
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::McpError`] if `config.transport` is not HTTP or has an invalid URL.
    pub fn new(config: McpServerConfig) -> Result<Self, ToolError> {
        Self::with_transport(config, Arc::new(UreqHttpTransport::new()))
    }

    /// Create a Streamable HTTP MCP client with a custom [`HttpTransport`] (useful for testing).
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::McpError`] if `config.transport` is not HTTP or has an invalid URL.
    pub fn with_transport(
        config: McpServerConfig,
        http: Arc<dyn HttpTransport>,
    ) -> Result<Self, ToolError> {
        let McpTransport::Http { url, .. } = &config.transport else {
            return Err(ToolError::McpError(format!(
                "server '{}' is not configured for HTTP transport",
                config.id
            )));
        };
        validate_mcp_http_url(url)?;
        Ok(Self {
            config,
            http,
            session: Mutex::new(None),
        })
    }

    /// Return the server identifier.
    #[must_use]
    pub fn server_id(&self) -> &str {
        &self.config.id
    }

    /// Return `true` if the HTTP session has been initialized.
    #[must_use]
    pub fn is_connected(&self) -> bool {
        self.session
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    /// Lazily initialize the Streamable HTTP MCP session.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::Disabled`] if disabled, or [`ToolError::McpError`] on failure.
    pub fn ensure_connected(&self) -> Result<(), ToolError> {
        if !self.config.enabled {
            return Err(ToolError::Disabled(format!(
                "MCP server '{}' is disabled",
                self.config.id
            )));
        }
        let mut guard = self.session.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.is_some() {
            return Ok(());
        }
        let McpTransport::Http { url, headers } = &self.config.transport else {
            return Err(ToolError::McpError("expected HTTP transport".to_owned()));
        };
        let transport =
            HttpMcpTransport::new(url.clone(), headers.clone(), Arc::clone(&self.http))?;
        let mut session = McpSession::new(
            self.config.id.clone(),
            self.config.default_tier,
            self.config.tool_tiers.clone(),
            transport,
        );
        session.initialize()?;
        *guard = Some(session);
        Ok(())
    }

    /// Connect if needed and call `tools/list`.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError`] on connection or protocol failure.
    pub fn list_tools(&self) -> Result<Vec<McpToolInfo>, ToolError> {
        self.ensure_connected()?;
        let mut guard = self.session.lock().unwrap_or_else(PoisonError::into_inner);
        let session = guard
            .as_mut()
            .ok_or_else(|| ToolError::McpError("MCP HTTP session not initialized".to_owned()))?;
        session.list_tools()
    }

    /// Connect if needed and call `tools/call`.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError`] on connection or protocol failure.
    pub fn call_tool(
        &self,
        raw_tool_name: &str,
        arguments: &Value,
    ) -> Result<ToolOutput, ToolError> {
        self.ensure_connected()?;
        let mut guard = self.session.lock().unwrap_or_else(PoisonError::into_inner);
        let session = guard
            .as_mut()
            .ok_or_else(|| ToolError::McpError("MCP HTTP session not initialized".to_owned()))?;
        session.call_tool(raw_tool_name, arguments)
    }

    /// Clear session state cleanly.
    pub fn shutdown(&self) {
        let mut guard = self.session.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(mut session) = guard.take() {
            session.close();
        }
    }
}

/// Unified MCP client facade wrapping either [`StdioMcpClient`] or [`HttpMcpClient`].
#[derive(Debug)]
pub enum McpClient {
    /// Local child process speaking stdio JSON-RPC 2.0.
    Stdio(StdioMcpClient),
    /// Streamable HTTP server speaking JSON-RPC 2.0 over HTTP/SSE.
    Http(HttpMcpClient),
}

impl McpClient {
    /// Construct a lazy-start [`McpClient`] from [`McpServerConfig`] without
    /// spawning any subprocess or issuing any network request.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::McpError`] if an HTTP config URL is invalid.
    pub fn from_config(config: McpServerConfig) -> Result<Self, ToolError> {
        match &config.transport {
            McpTransport::Stdio { .. } => Ok(Self::Stdio(StdioMcpClient::new(config)?)),
            McpTransport::Http { .. } => Ok(Self::Http(HttpMcpClient::new(config)?)),
        }
    }

    /// Return the server identifier.
    #[must_use]
    pub fn server_id(&self) -> &str {
        match self {
            Self::Stdio(c) => c.server_id(),
            Self::Http(c) => c.server_id(),
        }
    }

    /// Lazily connect and perform the MCP `initialize` handshake.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError`] on failure.
    pub fn ensure_connected(&self) -> Result<(), ToolError> {
        match self {
            Self::Stdio(c) => c.ensure_connected(),
            Self::Http(c) => c.ensure_connected(),
        }
    }

    /// Discover tools via `tools/list`.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError`] on failure.
    pub fn list_tools(&self) -> Result<Vec<McpToolInfo>, ToolError> {
        match self {
            Self::Stdio(c) => c.list_tools(),
            Self::Http(c) => c.list_tools(),
        }
    }

    /// Invoke a tool via `tools/call`.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError`] on failure.
    pub fn call_tool(
        &self,
        raw_tool_name: &str,
        arguments: &Value,
    ) -> Result<ToolOutput, ToolError> {
        match self {
            Self::Stdio(c) => c.call_tool(raw_tool_name, arguments),
            Self::Http(c) => c.call_tool(raw_tool_name, arguments),
        }
    }

    /// Tear down any active connection / subprocess cleanly.
    pub fn shutdown(&self) {
        match self {
            Self::Stdio(c) => c.shutdown(),
            Self::Http(c) => c.shutdown(),
        }
    }

    /// Discover tools from `client` and register each as a guarded [`McpToolHandler`]
    /// in `registry`.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError`] if connection or `tools/list` fails.
    pub fn register_tools(
        client: &Arc<Self>,
        registry: &mut ToolRegistry,
    ) -> Result<Vec<McpToolInfo>, ToolError> {
        let tools = client.list_tools()?;
        for info in &tools {
            registry.register(Arc::new(McpToolHandler::new(
                Arc::clone(client),
                info.clone(),
            )));
        }
        Ok(tools)
    }
}

/// [`ToolHandler`] adapter exposing a discovered MCP tool inside [`ToolRegistry`].
pub struct McpToolHandler {
    client: Arc<McpClient>,
    info: McpToolInfo,
}

impl McpToolHandler {
    /// Create a [`ToolHandler`] wrapping one discovered MCP tool.
    #[must_use]
    pub const fn new(client: Arc<McpClient>, info: McpToolInfo) -> Self {
        Self { client, info }
    }
}

impl ToolHandler for McpToolHandler {
    fn spec(&self) -> ToolSpec {
        self.info.to_spec()
    }

    fn validate_and_summarize(&self, args: &Value) -> Result<String, ToolError> {
        if !args.is_object() {
            return Err(ToolError::InvalidArguments(
                "MCP tool arguments must be a JSON object".to_owned(),
            ));
        }
        let preview = sanitize_preview(&args.to_string(), 80);
        Ok(format!(
            "Run MCP tool '{}' on server '{}' with {}",
            self.info.raw_name,
            self.client.server_id(),
            preview
        ))
    }

    fn execute(&self, args: &Value, ctx: &ExecutionContext<'_>) -> Result<ToolOutput, ToolError> {
        if !ctx.is_awake() {
            return Err(ToolError::NotAwake);
        }
        if ctx.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        self.client.call_tool(&self.info.raw_name, args)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::io::Cursor;

    use super::*;

    #[test]
    fn namespaced_tool_name_sanitizes_characters() {
        assert_eq!(
            namespaced_tool_name("my.server/1", "search:docs v2"),
            "mcp__my_server_1__search_docs_v2"
        );
        assert_eq!(
            namespaced_tool_name("local-fs", "read_file"),
            "mcp__local-fs__read_file"
        );
    }

    #[test]
    fn framed_stdio_handshake_list_call_and_tiers() {
        // Preload responses for:
        // 1. initialize (id = 1)
        // 2. a server notification that must be skipped before tools/list (id = 2)
        // 3. tools/call (id = 3)
        let server_stdout = concat!(
            r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2024-11-05","capabilities":{"tools":{}}}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","method":"notifications/progress","params":{"progress":1}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"search.docs","description":"Search docs","inputSchema":{"type":"object","properties":{"q":{"type":"string"}}}},{"name":"delete.item","description":"Delete item"}]}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":3,"result":{"content":[{"type":"text","text":"Result line 1"},{"type":"text","text":"Result line 2"}],"isError":false}}"#,
            "\n"
        );

        let reader = Cursor::new(server_stdout.as_bytes().to_vec());
        let writer = Vec::<u8>::new();
        let transport = FramedIoTransport::new(reader, writer);

        let mut overrides = BTreeMap::new();
        overrides.insert("search.docs".to_owned(), ToolTier::ReadOnly);

        let mut session =
            McpSession::new("docs.srv", ToolTier::ConfirmRequired, overrides, transport);

        let init = session.initialize().expect("initialize succeeds");
        assert_eq!(init["protocolVersion"], MCP_PROTOCOL_VERSION);
        assert!(session.is_initialized());

        let tools = session.list_tools().expect("list_tools succeeds");
        assert_eq!(tools.len(), 2);
        assert_eq!(tools[0].namespaced_name, "mcp__docs_srv__search_docs");
        assert_eq!(tools[0].tier, ToolTier::ReadOnly);
        assert_eq!(tools[1].namespaced_name, "mcp__docs_srv__delete_item");
        assert_eq!(tools[1].tier, ToolTier::ConfirmRequired);

        let out = session
            .call_tool("search.docs", &json!({"q": "softwake"}))
            .expect("call_tool succeeds");
        assert!(out.ok);
        assert_eq!(out.content, "Result line 1\nResult line 2");

        // Verify exact outgoing JSON-RPC frames written to stdin.
        let written = String::from_utf8(session.transport.writer).expect("utf8");
        let lines: Vec<Value> = written
            .lines()
            .map(|l| serde_json::from_str(l).expect("valid json"))
            .collect();
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0]["method"], "initialize");
        assert_eq!(lines[0]["params"]["protocolVersion"], MCP_PROTOCOL_VERSION);
        assert_eq!(lines[1]["method"], "notifications/initialized");
        assert!(lines[1].get("id").is_none());
        assert_eq!(lines[2]["method"], "tools/list");
        assert_eq!(lines[3]["method"], "tools/call");
        assert_eq!(lines[3]["params"]["name"], "search.docs");
    }

    #[test]
    fn framed_stdio_rejects_malformed_json_rpc() {
        let reader = Cursor::new(b"not valid json\n".to_vec());
        let transport = FramedIoTransport::new(reader, Vec::new());
        let mut session =
            McpSession::new("srv", ToolTier::ConfirmRequired, BTreeMap::new(), transport);
        let err = session.initialize().expect_err("malformed json must fail");
        assert!(matches!(err, ToolError::McpError(_)));

        // JSON-RPC error object
        let err_payload =
            r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"method not found"}}"#;
        let reader2 = Cursor::new(format!("{err_payload}\n").into_bytes());
        let transport2 = FramedIoTransport::new(reader2, Vec::new());
        let mut session2 = McpSession::new(
            "srv",
            ToolTier::ConfirmRequired,
            BTreeMap::new(),
            transport2,
        );
        let err2 = session2.initialize().expect_err("jsonrpc error must fail");
        assert!(err2.to_string().contains("-32601"));
    }

    #[test]
    fn stdio_broken_transport_classifier_distinguishes_eof_and_pipe_errors() {
        assert!(is_stdio_transport_broken(&ToolError::McpError(
            "MCP stdio server closed stdout unexpectedly".to_owned()
        )));
        assert!(is_stdio_transport_broken(&ToolError::McpError(
            "failed to write MCP stdio frame: Broken pipe (os error 32)".to_owned()
        )));
        assert!(is_stdio_transport_broken(&ToolError::McpError(
            "failed reading MCP stdio response: connection reset".to_owned()
        )));
        assert!(!is_stdio_transport_broken(&ToolError::McpError(
            "MCP JSON-RPC error (-32601): method not found".to_owned()
        )));
    }

    struct MockHttpTransport {
        responses: Mutex<VecDeque<HttpResponse>>,
        recorded_headers: Mutex<Vec<Vec<(String, String)>>>,
    }

    impl MockHttpTransport {
        fn new(responses: Vec<HttpResponse>) -> Self {
            Self {
                responses: Mutex::new(responses.into()),
                recorded_headers: Mutex::new(Vec::new()),
            }
        }
    }

    impl HttpTransport for MockHttpTransport {
        fn post_json(
            &self,
            _url: &str,
            headers: &[(String, String)],
            _body: &str,
        ) -> Result<HttpResponse, ToolError> {
            self.recorded_headers
                .lock()
                .expect("lock")
                .push(headers.to_vec());
            self.responses
                .lock()
                .expect("lock")
                .pop_front()
                .ok_or_else(|| ToolError::McpError("no mock HTTP response queued".to_owned()))
        }
    }

    #[test]
    fn http_mcp_parses_sse_and_json_and_tracks_session_id() {
        let sse_init = concat!(
            "event: message\n",
            "data: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"protocolVersion\":\"2024-11-05\"}}\n",
            "\n"
        );
        let json_list =
            r#"{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"ping","description":"Ping"}]}}"#;
        let sse_call = concat!(
            "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/log\",\"params\":{}}\n\n",
            "data: {\"jsonrpc\":\"2.0\",\"id\":3,\"result\":{\"content\":[{\"type\":\"text\",\"text\":\"pong\"}]}}\n\n"
        );

        let mock = Arc::new(MockHttpTransport::new(vec![
            HttpResponse {
                status: 200,
                content_type: Some("text/event-stream; charset=utf-8".to_owned()),
                session_id: Some("sess-abc-123".to_owned()),
                body: sse_init.to_owned(),
            },
            HttpResponse {
                status: 202,
                content_type: None,
                session_id: None,
                body: String::new(),
            },
            HttpResponse {
                status: 200,
                content_type: Some("application/json".to_owned()),
                session_id: None,
                body: json_list.to_owned(),
            },
            HttpResponse {
                status: 200,
                content_type: Some("text/event-stream".to_owned()),
                session_id: None,
                body: sse_call.to_owned(),
            },
        ]));

        let config = McpServerConfig {
            id: "remote".to_owned(),
            enabled: true,
            transport: McpTransport::Http {
                url: "http://127.0.0.1:9000/mcp".to_owned(),
                headers: BTreeMap::from([("X-Test".to_owned(), "1".to_owned())]),
            },
            default_tier: ToolTier::ConfirmRequired,
            tool_tiers: BTreeMap::new(),
        };

        let client = HttpMcpClient::with_transport(config, mock.clone()).expect("client");
        assert!(!client.is_connected());

        let tools = client.list_tools().expect("list tools");
        assert!(client.is_connected());
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].namespaced_name, "mcp__remote__ping");
        assert_eq!(tools[0].tier, ToolTier::ConfirmRequired);

        let out = client.call_tool("ping", &json!({})).expect("call ping");
        assert!(out.ok);
        assert_eq!(out.content, "pong");

        // Verify Mcp-Session-Id was forwarded after initialize.
        let headers = mock.recorded_headers.lock().expect("lock");
        assert_eq!(headers.len(), 4);
        assert!(!headers[0].iter().any(|(k, _)| k == "Mcp-Session-Id"));
        assert!(
            headers[1]
                .iter()
                .any(|(k, v)| k == "Mcp-Session-Id" && v == "sess-abc-123")
        );
        assert!(
            headers[2]
                .iter()
                .any(|(k, v)| k == "Mcp-Session-Id" && v == "sess-abc-123")
        );
    }

    #[test]
    fn http_url_scheme_validation_and_tls_feature_gate() {
        assert!(validate_mcp_http_url("http://127.0.0.1:8080/mcp").is_ok());
        assert!(validate_mcp_http_url("https://mcp.example.com/v1").is_ok());

        for bad in [
            "",
            "file:///etc/passwd",
            "ftp://example.com/mcp",
            "javascript:alert(1)",
            "http://",
            "http://example.com/bad path",
            "https://example.com/\nheader",
        ] {
            assert!(
                validate_mcp_http_url(bad).is_err(),
                "expected invalid MCP URL for {bad:?}"
            );
        }

        #[cfg(not(feature = "https"))]
        {
            let transport = UreqHttpTransport::new();
            let err = transport
                .post_json("https://mcp.example.com/v1", &[], "{}")
                .expect_err("https without feature must fail cleanly");
            assert!(err.to_string().contains("--features https"));
        }
    }
}
