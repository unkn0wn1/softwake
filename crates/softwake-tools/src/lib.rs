//! Guarded two-tier tool engine, MCP client (stdio + Streamable HTTP),
//! built-in tools (`orca_bridge`, `clipboard_helper`, `open_app_or_url`),
//! and on-demand `capture_screen` primitive.
//!
//! All tool execution is strictly synchronous and fails closed:
//! - Zero tool or MCP calls ever run outside `Awake`.
//! - Tier 2 (`ConfirmRequired`) tools block on [`ConfirmationHub`] and fail
//!   closed on denial, timeout, barge-in cancellation, or `Sleep`/`Hibernate`.
//! - Zero shell wrappers (`sh -c` / `cmd /C`) or user-interpolated scripts are
//!   ever executed.

pub mod clipboard;
pub mod confirm;
pub mod launcher;
pub mod mcp;
pub mod orca;
pub mod policy;
pub mod registry;
pub mod screen;

pub use clipboard::{
    ClipboardBackend, ClipboardReadTool, ClipboardWriteTool, MAX_CLIPBOARD_BYTES, OsClipboard,
    register_clipboard_tools,
};
pub use confirm::{
    ConfirmNotifier, ConfirmOutcome, ConfirmationHub, NoopConfirmNotifier, PendingConfirmInfo,
    parse_confirmation_utterance,
};
pub use launcher::{
    AllowedAppConfig, LaunchAppTool, LauncherBackend, LauncherConfig, MediaAction,
    MediaControlTool, OpenUrlTool, OsLauncher, register_launcher_tools, validate_http_url,
};
pub use mcp::{
    HttpMcpClient, HttpMcpTransport, HttpResponse, HttpTransport, JsonRpcTransport,
    MAX_MCP_OUTPUT_BYTES, MCP_PROTOCOL_VERSION, McpClient, McpServerConfig, McpSession,
    McpToolHandler, McpToolInfo, McpTransport, StdioMcpClient, UreqHttpTransport,
    namespaced_tool_name, parse_sse_json_rpc, sanitize_identifier, validate_mcp_http_url,
};
pub use orca::{
    OrcaBridgeConfig, OrcaCommandOutput, OrcaCommandRunner, OrcaSendMessageTool, OrcaStatusTool,
    OsOrcaRunner, register_orca_tools,
};
pub use policy::{
    DEFAULT_CONFIRM_TIMEOUT, ToolError, ToolOutput, ToolPolicy, ToolSpec, ToolTier,
    sanitize_preview, truncate_utf8,
};
pub use registry::{ExecutionContext, ToolHandler, ToolRegistry};
pub use screen::{
    CaptureScreenTool, DEFAULT_JPEG_QUALITY, DEFAULT_MAX_DIMENSION, DEFAULT_MAX_ENCODED_BYTES,
    OsScreenCapturer, ScreenCaptureConfig, ScreenCapturer, TempFileGuard, VisionAnalyzer,
    encode_capture_jpeg,
};
