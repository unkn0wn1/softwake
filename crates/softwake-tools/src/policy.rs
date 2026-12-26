//! Core two-tier tool types, errors, policy overrides, and UTF-8 bounding helpers.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Default confirmation deadline before a Tier 2 tool fails closed.
pub const DEFAULT_CONFIRM_TIMEOUT: Duration = Duration::from_secs(20);

/// Execution safety tier for a tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolTier {
    /// Tier 1: executes automatically while `Awake`; strictly forbidden in `Sleep`/`Hibernate`.
    ReadOnly,
    /// Tier 2: must pass `ConfirmationHub` before executing; fail-closed on timeout/cancel/Sleep.
    ConfirmRequired,
}

/// Model-visible specification of a registered tool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolSpec {
    /// Unique tool name exposed to the model (e.g. `"orca_status"` or `"mcp__srv__tool"`).
    pub name: String,
    /// Concise description of what the tool does.
    pub description: String,
    /// JSON Schema describing the tool's object parameters.
    pub parameters: serde_json::Value,
    /// Effective safety tier for this tool.
    pub tier: ToolTier,
}

/// Structured output returned by a tool execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolOutput {
    /// Whether the tool completed its intended operation cleanly.
    pub ok: bool,
    /// Full (bounded) payload returned to the model.
    pub content: String,
    /// Concise human-readable summary suitable for logs or UI display.
    pub summary: String,
}

impl ToolOutput {
    /// Construct a successful [`ToolOutput`].
    #[must_use]
    pub fn success(content: impl Into<String>, summary: impl Into<String>) -> Self {
        Self {
            ok: true,
            content: content.into(),
            summary: summary.into(),
        }
    }

    /// Construct a non-fatal failure [`ToolOutput`] (e.g. an MCP tool returning `isError: true`).
    #[must_use]
    pub fn failure(content: impl Into<String>, summary: impl Into<String>) -> Self {
        Self {
            ok: false,
            content: content.into(),
            summary: summary.into(),
        }
    }
}

/// Errors returned by the guarded tool engine, MCP clients, or built-in tools.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ToolError {
    /// Refused because the assistant is not in `Awake` state (`Sleep` or `Hibernate`).
    #[error("tool execution refused: assistant is not awake")]
    NotAwake,

    /// Refused because the tool or capability is disabled by configuration.
    #[error("tool is disabled: {0}")]
    Disabled(String),

    /// Requested tool name is not registered in the [`crate::ToolRegistry`].
    #[error("unknown tool: {0}")]
    UnknownTool(String),

    /// Tool arguments failed JSON parsing or schema/safety validation.
    #[error("invalid arguments: {0}")]
    InvalidArguments(String),

    /// User explicitly denied a Tier 2 confirmation request.
    #[error("tool confirmation denied")]
    ConfirmationDenied,

    /// Tier 2 confirmation deadline expired without approval (fail-closed).
    #[error("tool confirmation timed out")]
    ConfirmationTimedOut,

    /// Execution or confirmation was cancelled (barge-in, `Sleep`, `Hibernate`, or shutdown).
    #[error("tool execution cancelled")]
    Cancelled,

    /// Denied by security policy (e.g. unallowlisted app or blocked URL scheme).
    #[error("policy denied: {0}")]
    PolicyDenied(String),

    /// Underlying OS command, backend, or analyzer failed during execution.
    #[error("tool execution failed: {0}")]
    ExecutionFailed(String),

    /// MCP protocol, transport, or remote server error.
    #[error("MCP error: {0}")]
    McpError(String),
}

/// Policy configuration controlling per-tool tier overrides and enablement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolPolicy {
    /// Explicit per-tool tier overrides keyed by tool name.
    #[serde(default)]
    pub tier_overrides: BTreeMap<String, ToolTier>,
    /// Tool names explicitly disabled even if registered.
    #[serde(default)]
    pub disabled_tools: BTreeSet<String>,
    /// Confirmation timeout in milliseconds (default: 20 000 ms).
    #[serde(default = "default_confirm_timeout_ms")]
    pub confirm_timeout_ms: u64,
}

const fn default_confirm_timeout_ms() -> u64 {
    20_000
}

impl Default for ToolPolicy {
    fn default() -> Self {
        Self {
            tier_overrides: BTreeMap::new(),
            disabled_tools: BTreeSet::new(),
            confirm_timeout_ms: default_confirm_timeout_ms(),
        }
    }
}

impl ToolPolicy {
    /// Resolve the effective [`ToolTier`] for `tool_name`, falling back to `default_tier`.
    #[must_use]
    pub fn effective_tier(&self, tool_name: &str, default_tier: ToolTier) -> ToolTier {
        self.tier_overrides
            .get(tool_name)
            .copied()
            .unwrap_or(default_tier)
    }

    /// Return whether `tool_name` is explicitly disabled in this policy.
    #[must_use]
    pub fn is_disabled(&self, tool_name: &str) -> bool {
        self.disabled_tools.contains(tool_name)
    }

    /// Return the configured confirmation timeout as a [`Duration`].
    #[must_use]
    pub const fn confirm_timeout(&self) -> Duration {
        Duration::from_millis(self.confirm_timeout_ms)
    }
}

/// Truncate `input` cleanly on a UTF-8 character boundary to at most `max_bytes`.
#[must_use]
pub fn truncate_utf8(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_owned();
    }
    if max_bytes == 0 {
        return String::new();
    }
    let suffix = "... [truncated]";
    if max_bytes <= suffix.len() {
        let mut end = max_bytes;
        while end > 0 && !input.is_char_boundary(end) {
            end -= 1;
        }
        return input[..end].to_owned();
    }
    let mut end = max_bytes - suffix.len();
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + suffix.len());
    out.push_str(&input[..end]);
    out.push_str(suffix);
    out
}

/// Collapse control characters / whitespace into single spaces and bound by `max_chars`
/// for safe display in confirmation summaries.
#[must_use]
pub fn sanitize_preview(input: &str, max_chars: usize) -> String {
    let mut cleaned = String::new();
    let mut prev_space = true;
    let mut count = 0usize;
    let mut truncated = false;

    for ch in input.chars() {
        let mapped = if ch.is_control() || ch.is_whitespace() {
            ' '
        } else {
            ch
        };
        if mapped == ' ' {
            if prev_space {
                continue;
            }
            prev_space = true;
        } else {
            prev_space = false;
        }
        if count >= max_chars {
            truncated = true;
            break;
        }
        cleaned.push(mapped);
        count += 1;
    }

    let trimmed = cleaned.trim_end();
    if truncated {
        format!("{trimmed}...")
    } else {
        trimmed.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_tier_serde_snake_case() {
        assert_eq!(
            serde_json::to_string(&ToolTier::ReadOnly).expect("serialize"),
            "\"read_only\""
        );
        assert_eq!(
            serde_json::to_string(&ToolTier::ConfirmRequired).expect("serialize"),
            "\"confirm_required\""
        );
        let parsed: ToolTier = serde_json::from_str("\"confirm_required\"").expect("deserialize");
        assert_eq!(parsed, ToolTier::ConfirmRequired);
    }

    #[test]
    fn truncate_utf8_preserves_multibyte_boundaries() {
        let text = "héllo 🌍 world ".repeat(10);
        let truncated = truncate_utf8(&text, 32);
        assert!(truncated.len() <= 32);
        assert!(truncated.ends_with("... [truncated]"));
    }

    #[test]
    fn sanitize_preview_collapses_control_chars() {
        assert_eq!(sanitize_preview("  hello\n\t\rworld  ", 40), "hello world");
        assert_eq!(sanitize_preview("abcdefghij", 5), "abcde...");
    }
}
