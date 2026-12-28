//! Guarded two-tier tool engine, MCP client (stdio + Streamable HTTP),
//! built-in tools (`orca_bridge`, `clipboard_helper`, `open_app_or_url`),
//! on-demand `capture_screen`, diagnostics, and opt-in `run_shell`.
//!
//! All tool execution is strictly synchronous and fails closed:
//! - Zero tool or MCP calls ever run outside `Awake`.
//! - Tier 2 (`ConfirmRequired`) tools block on [`ConfirmationHub`] and fail
//!   closed on denial, timeout, barge-in cancellation, or `Sleep`/`Hibernate`.
//! - Existing built-in tools (`orca_bridge`, `clipboard_helper`, `open_url`,
//!   `launch_app`, `media_control`, `capture_screen`) never invoke a shell
//!   wrapper; ONLY the opt-in `run_shell` tool (disabled by default, isolated
//!   from `allow_all_standard_tools`) executes system shell commands.

pub mod bin_resolve;
pub mod clipboard;
pub mod confirm;
pub mod diagnostics;
pub mod launcher;
pub mod mcp;
pub mod orca;
pub mod policy;
pub mod registry;
pub mod screen;
pub mod shell;

pub use bin_resolve::{
    apply_linux_session_env, is_executable_file, resolve_binary, resolve_binary_in_dirs,
    resolve_linux_dbus_address, resolve_linux_wayland_display,
};
pub use clipboard::{
    ClipboardBackend, ClipboardReadTool, ClipboardWriteTool, MAX_CLIPBOARD_BYTES, OsClipboard,
    register_clipboard_tools,
};
pub use confirm::{
    ConfirmNotifier, ConfirmOutcome, ConfirmationHub, NoopConfirmNotifier, PendingConfirmInfo,
    parse_confirmation_utterance,
};
pub use diagnostics::{BinaryProbe, ToolBackendsDiagnostic, probe_tool_backends};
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
    DEFAULT_CONFIRM_TIMEOUT, ORCA_SEND_MESSAGE_TOOL_NAME, SHELL_TOOL_NAME, ShellMode,
    TOOL_ARGS_DETAIL_MAX_BYTES, TOOL_OUTPUT_DETAIL_MAX_BYTES, TOOL_PREVIEW_MAX_BYTES, ToolError,
    ToolOutput, ToolPolicy, ToolPolicyOverride, ToolSpec, ToolTier, TurnTaint,
    allow_always_allowed, collapse_preview_utf8, compose_instructions, format_tool_output_detail,
    format_tool_start_details, is_shell_tool, is_taint_downgraded_tool, is_taint_source,
    sanitize_preview, scrub_tool_text, truncate_utf8,
};
pub use registry::{ExecutionContext, ToolHandler, ToolRegistry};
pub use screen::{
    CaptureScreenTool, DEFAULT_JPEG_QUALITY, DEFAULT_MAX_DIMENSION, DEFAULT_MAX_ENCODED_BYTES,
    LinuxCaptureBackend, OsScreenCapturer, PortalResponse, ScreenCaptureConfig, ScreenCapturer,
    TempFileGuard, VisionAnalyzer, build_portal_request_path, encode_capture_jpeg,
    extract_file_uri_path, match_buffered_portal_response, parse_portal_response,
    portal_response_path_matches, select_linux_capture_backends, select_portal_request_path,
};
pub use shell::{
    DEFAULT_SHELL_TIMEOUT_SECS, MAX_SHELL_OUTPUT_BYTES, MAX_SHELL_TIMEOUT_SECS, OsShellRunner,
    RunShellTool, ShellCommandOutput, ShellRunner, ShellToolConfig, register_shell_tool,
};

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    struct NoopVision;
    impl VisionAnalyzer for NoopVision {
        fn analyze(
            &self,
            _question: &str,
            _jpeg_b64: &str,
            _mime: &str,
        ) -> Result<String, ToolError> {
            Ok(String::new())
        }
    }

    #[test]
    fn builtin_tool_descriptions_do_not_claim_requires_confirmation() {
        let mut registry = ToolRegistry::with_policy(ToolPolicy {
            shell_enabled: true,
            ..ToolPolicy::default()
        });
        register_clipboard_tools(&mut registry, Arc::new(OsClipboard));
        register_launcher_tools(
            &mut registry,
            LauncherConfig::default(),
            Arc::new(OsLauncher),
        );
        register_orca_tools(
            &mut registry,
            OrcaBridgeConfig {
                enabled: true,
                ..OrcaBridgeConfig::default()
            },
            Arc::new(OsOrcaRunner),
        );
        register_shell_tool(
            &mut registry,
            ShellToolConfig {
                enabled: true,
                ..ShellToolConfig::default()
            },
            Arc::new(OsShellRunner),
        );
        registry.register(Arc::new(CaptureScreenTool::new(
            ScreenCaptureConfig {
                screen_capture_enabled: true,
                ..ScreenCaptureConfig::default()
            },
            Arc::new(OsScreenCapturer),
            Arc::new(NoopVision),
        )));

        let specs = registry.specs();
        assert!(specs.len() >= 9, "expected all built-in tools registered");
        for spec in specs {
            let lower = spec.description.to_ascii_lowercase();
            assert!(
                !lower.contains("requires confirmation"),
                "tool '{}' description must not hardcode confirmation claims: {:?}",
                spec.name,
                spec.description
            );
        }
    }
}
