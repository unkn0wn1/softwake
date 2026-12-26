//! Core two-tier tool types, errors, policy overrides, and UTF-8 bounding helpers.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Default confirmation deadline before a Tier 2 tool fails closed.
pub const DEFAULT_CONFIRM_TIMEOUT: Duration = Duration::from_secs(20);

/// Reserved built-in tool name for the opt-in shell execution tool.
pub const SHELL_TOOL_NAME: &str = "run_shell";

/// Built-in Orca send-message tool name subject to taint-aware confirmation downgrade.
pub const ORCA_SEND_MESSAGE_TOOL_NAME: &str = "orca_send_message";

/// Return `true` iff `name` is the opt-in `run_shell` tool.
#[must_use]
pub fn is_shell_tool(name: &str) -> bool {
    name == SHELL_TOOL_NAME
}

/// Return `true` if a confirmation banner for `tool_name` is structurally
/// permitted to offer an "Always allow" button (`false` for `run_shell`).
#[must_use]
pub fn allow_always_allowed(tool_name: &str) -> bool {
    !is_shell_tool(tool_name)
}

/// Return `true` if output from `tool_name` can carry untrusted external data
/// into the active awake session.
///
/// Uses an allowlist of pure-control / pure-write tools that never return
/// untrusted external text (`media_control`, `open_url`, `launch_app`,
/// `clipboard_write`). Every other tool — including `orca_status`,
/// `orca_send_message`, `capture_screen`, `clipboard_read`, `run_shell`, and
/// all `mcp__*` tools — is treated as a taint source by default.
#[must_use]
pub fn is_taint_source(tool_name: &str) -> bool {
    !matches!(
        tool_name,
        "media_control" | "open_url" | "launch_app" | "clipboard_write"
    )
}

/// Return `true` if `tool_name` is a side-effect / exfiltration tool that must
/// be deterministically downgraded to Tier 2 confirmation once any taint source
/// has entered the active awake session.
#[must_use]
pub fn is_taint_downgraded_tool(tool_name: &str) -> bool {
    matches!(
        tool_name,
        SHELL_TOOL_NAME
            | ORCA_SEND_MESSAGE_TOOL_NAME
            | "open_url"
            | "launch_app"
            | "clipboard_write"
    ) || tool_name.starts_with("mcp__")
}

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

/// Per-tool policy override controlling whether a standard or MCP tool runs
/// unattended (`read_only`), prompts (`confirm_required`), or is blocked (`disabled`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolPolicyOverride {
    /// Auto-run while `Awake` (never applied to `run_shell`).
    ReadOnly,
    /// Require Tier 2 confirmation before executing.
    ConfirmRequired,
    /// Block execution entirely.
    Disabled,
}

/// Three-way confirmation policy specifically for the opt-in `run_shell` tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShellMode {
    /// Always require Tier 2 confirmation for `run_shell`.
    #[default]
    Ask,
    /// Auto-run `run_shell` on clean turns; deterministically downgrade `run_shell`
    /// (and `orca_send_message`) to Tier 2 confirmation once any tainted tool output
    /// enters the current turn.
    TaintAwareYolo,
    /// Auto-run `run_shell` unconditionally while `Awake` and `shell_enabled == true`.
    FullYolo,
}

/// Deterministic, thread-safe taint tracker recording which untrusted
/// external data sources have executed in the active awake session.
///
/// Taint is **sticky for the entire active awake session**: callers should reset
/// it only on `Sleep`/`Hibernate` or an explicit conversation context reset
/// (rather than blindly on every turn boundary) so prompt injections lingering
/// in LLM conversation context cannot fire unattended on a subsequent turn.
#[derive(Debug, Default)]
pub struct TurnTaint {
    sources: Mutex<Vec<String>>,
}

impl TurnTaint {
    /// Create a clean (untainted) [`TurnTaint`] tracker for a fresh awake session.
    #[must_use]
    pub fn new() -> Self {
        Self {
            sources: Mutex::new(Vec::new()),
        }
    }

    /// Record `source` as having tainted the active awake session (deduplicated in order).
    pub fn mark_tainted(&self, source: &str) {
        let mut guard = self.sources.lock().unwrap_or_else(PoisonError::into_inner);
        if !guard.iter().any(|existing| existing == source) {
            guard.push(source.to_owned());
        }
    }

    /// Atomically read the current taint banner note AND — when
    /// `mark_self_as_taint` is `true` — record `tool_name` under the same lock.
    ///
    /// Prevents a TOCTOU race where two concurrent calls (for example two
    /// `run_shell` calls or a `clipboard_read` + `run_shell` pair in the same
    /// response) both observe a clean state before either records taint.
    #[must_use]
    pub fn check_and_mark(&self, tool_name: &str, mark_self_as_taint: bool) -> Option<String> {
        let mut guard = self.sources.lock().unwrap_or_else(PoisonError::into_inner);
        let note = format_taint_note(&guard);
        if mark_self_as_taint && !guard.iter().any(|existing| existing == tool_name) {
            guard.push(tool_name.to_owned());
        }
        note
    }

    /// Return `true` if any taint source has executed in the active awake session.
    #[must_use]
    pub fn is_tainted(&self) -> bool {
        !self
            .sources
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_empty()
    }

    /// Return the distinct taint source tool names recorded so far in this session.
    #[must_use]
    pub fn sources(&self) -> Vec<String> {
        self.sources
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Clear all taint sources (call on `Sleep`/`Hibernate` or explicit context reset).
    pub fn reset(&self) {
        self.sources
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    /// Build a human-readable confirmation banner reason if the session is tainted.
    #[must_use]
    pub fn taint_banner_note(&self) -> Option<String> {
        let guard = self.sources.lock().unwrap_or_else(PoisonError::into_inner);
        format_taint_note(&guard)
    }
}

fn format_taint_note(sources: &[String]) -> Option<String> {
    if sources.is_empty() {
        None
    } else {
        Some(format!(
            "External data read in this awake session ({}) — confirm required",
            sources.join(", ")
        ))
    }
}

const fn default_confirm_timeout_ms() -> u64 {
    20_000
}

const fn default_true() -> bool {
    true
}

/// Policy configuration controlling per-tool tier overrides, `Allow All`,
/// `run_shell` YOLO isolation, and enablement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolPolicy {
    /// Legacy explicit per-tool tier overrides keyed by tool name.
    #[serde(default)]
    pub tier_overrides: BTreeMap<String, ToolTier>,
    /// Tool names explicitly disabled even if registered.
    #[serde(default)]
    pub disabled_tools: BTreeSet<String>,
    /// Confirmation timeout in milliseconds (default: 20 000 ms).
    #[serde(default = "default_confirm_timeout_ms")]
    pub confirm_timeout_ms: u64,
    /// Explicit per-tool policy overrides (`read_only`, `confirm_required`, `disabled`).
    #[serde(default)]
    pub per_tool_overrides: BTreeMap<String, ToolPolicyOverride>,
    /// Auto-approve standard built-in and MCP tools unless overridden (never affects `run_shell`).
    #[serde(default)]
    pub allow_all_standard_tools: bool,
    /// Explicit opt-in switch for `run_shell` (default `false`).
    #[serde(default)]
    pub shell_enabled: bool,
    /// 3-way confirmation guard for `run_shell` (default `ShellMode::Ask`).
    #[serde(default)]
    pub shell_mode: ShellMode,
    /// Disarm `ShellMode::FullYolo -> ShellMode::Ask` when transitioning to `Sleep` (default `true`).
    #[serde(default = "default_true")]
    pub reset_yolo_on_sleep: bool,
}

impl Default for ToolPolicy {
    fn default() -> Self {
        Self {
            tier_overrides: BTreeMap::new(),
            disabled_tools: BTreeSet::new(),
            confirm_timeout_ms: default_confirm_timeout_ms(),
            per_tool_overrides: BTreeMap::new(),
            allow_all_standard_tools: false,
            shell_enabled: false,
            shell_mode: ShellMode::Ask,
            reset_yolo_on_sleep: true,
        }
    }
}

impl ToolPolicy {
    /// Resolve the effective [`ToolTier`] for `tool_name` on a clean (untainted) turn.
    #[must_use]
    pub fn effective_tier(&self, tool_name: &str, default_tier: ToolTier) -> ToolTier {
        self.effective_tier_for_turn(tool_name, default_tier, false)
    }

    /// Resolve the effective [`ToolTier`] for `tool_name` given whether the current
    /// turn has been tainted by untrusted external tool output.
    ///
    /// Security invariants:
    /// - `run_shell` is NEVER promoted by `allow_all_standard_tools`,
    ///   `per_tool_overrides`, or `tier_overrides`.
    /// - `run_shell` returns `ReadOnly` ONLY when `shell_enabled` is `true` AND
    ///   either `shell_mode == FullYolo` or (`shell_mode == TaintAwareYolo && !is_tainted`).
    /// - When `is_tainted` is `true`, `orca_send_message` is deterministically
    ///   downgraded to `ConfirmRequired` even if `allow_all_standard_tools` or a
    ///   per-tool override would otherwise auto-approve it.
    #[must_use]
    pub fn effective_tier_for_turn(
        &self,
        tool_name: &str,
        default_tier: ToolTier,
        is_tainted: bool,
    ) -> ToolTier {
        if is_shell_tool(tool_name) {
            if !self.shell_enabled {
                return ToolTier::ConfirmRequired;
            }
            return match self.shell_mode {
                ShellMode::Ask => ToolTier::ConfirmRequired,
                ShellMode::TaintAwareYolo => {
                    if is_tainted {
                        ToolTier::ConfirmRequired
                    } else {
                        ToolTier::ReadOnly
                    }
                }
                ShellMode::FullYolo => ToolTier::ReadOnly,
            };
        }

        let base_tier = match self.per_tool_overrides.get(tool_name) {
            Some(ToolPolicyOverride::ReadOnly) => ToolTier::ReadOnly,
            Some(ToolPolicyOverride::ConfirmRequired | ToolPolicyOverride::Disabled) => {
                ToolTier::ConfirmRequired
            }
            None => {
                if self.allow_all_standard_tools {
                    ToolTier::ReadOnly
                } else {
                    self.tier_overrides
                        .get(tool_name)
                        .copied()
                        .unwrap_or(default_tier)
                }
            }
        };

        if is_tainted && is_taint_downgraded_tool(tool_name) {
            ToolTier::ConfirmRequired
        } else {
            base_tier
        }
    }

    /// Return whether `tool_name` is disabled under this policy.
    #[must_use]
    pub fn is_disabled(&self, tool_name: &str) -> bool {
        if is_shell_tool(tool_name) && !self.shell_enabled {
            return true;
        }
        self.per_tool_overrides.get(tool_name) == Some(&ToolPolicyOverride::Disabled)
            || self.disabled_tools.contains(tool_name)
    }

    /// Return the configured confirmation timeout as a [`Duration`].
    #[must_use]
    pub const fn confirm_timeout(&self) -> Duration {
        Duration::from_millis(self.confirm_timeout_ms)
    }

    /// Disarm `ShellMode::FullYolo -> ShellMode::Ask` when entering `Sleep`
    /// if [`Self::reset_yolo_on_sleep`] is enabled.
    ///
    /// Returns `true` iff `shell_mode` changed.
    pub fn on_sleep(&mut self) -> bool {
        if self.reset_yolo_on_sleep && self.shell_mode == ShellMode::FullYolo {
            self.shell_mode = ShellMode::Ask;
            true
        } else {
            false
        }
    }

    /// Render the authoritative `# Live Tool Execution Policy` prompt block
    /// appended after the rendered soul pack instructions.
    #[must_use]
    pub fn render_runtime_prompt(
        &self,
        taint_sources: &[String],
        enabled_tools: &[String],
    ) -> String {
        let mut out = String::new();
        out.push_str("# Live Tool Execution Policy\n\n");
        out.push_str(
            "Runtime authority: this live tool execution policy supersedes any older static rule in `rules.md` or identity notes regarding shell commands or asking permission. The Softwake daemon enforces every confirmation gate in code (`ConfirmationHub`). NEVER verbally ask for permission or refuse to invoke an enabled tool because of confirmation rules — call the tool directly, and if confirmation is required the daemon will pause and prompt the user automatically.\n\n",
        );

        if enabled_tools.is_empty() {
            out.push_str("- Tools: no tools are currently enabled.\n");
            out.push_str("- Shell (`run_shell`): `run_shell` is disabled.\n");
            return out;
        }

        let _ = writeln!(out, "- Enabled tools: {}.", enabled_tools.join(", "));

        if self.allow_all_standard_tools {
            out.push_str(
                "- Standard tools: Allow All is enabled (standard and MCP tools auto-run while awake unless overridden below or downgraded by session taint).\n",
            );
        } else {
            out.push_str(
                "- Standard tools: default policy (read-only tools auto-run while awake; mutating tools prompt automatically via ConfirmationHub unless overridden below).\n",
            );
        }

        let overrides: Vec<String> = self
            .per_tool_overrides
            .iter()
            .filter(|(tool, ov)| !is_shell_tool(tool) || **ov == ToolPolicyOverride::Disabled)
            .map(|(tool, ov)| {
                let label = match ov {
                    ToolPolicyOverride::ReadOnly => "Always",
                    ToolPolicyOverride::ConfirmRequired => "Ask",
                    ToolPolicyOverride::Disabled => "Disabled",
                };
                format!("{tool}={label}")
            })
            .collect();
        if !overrides.is_empty() {
            let _ = writeln!(out, "- Per-tool overrides: {}.", overrides.join(", "));
        }

        let taint_joined = taint_sources.join(", ");
        if !taint_sources.is_empty() {
            let _ = writeln!(
                out,
                "- Session taint: tainted by {taint_joined} (side-effect tools automatically require daemon confirmation)."
            );
        }

        let shell_active = self.shell_enabled
            && !self.is_disabled(SHELL_TOOL_NAME)
            && enabled_tools.iter().any(|t| t == SHELL_TOOL_NAME);
        if shell_active {
            match self.shell_mode {
                ShellMode::FullYolo => {
                    out.push_str(
                        "- Shell (`run_shell`): `run_shell` is enabled in Full YOLO mode — execute shell commands immediately via `run_shell` without asking first.\n",
                    );
                }
                ShellMode::TaintAwareYolo if taint_sources.is_empty() => {
                    out.push_str(
                        "- Shell (`run_shell`): `run_shell` is enabled in Taint-Aware YOLO (session clean) — invoke `run_shell` directly without asking first.\n",
                    );
                }
                ShellMode::TaintAwareYolo => {
                    let _ = writeln!(
                        out,
                        "- Shell (`run_shell`): `run_shell` is enabled in Taint-Aware YOLO (session tainted by {taint_joined}) — invoke `run_shell` directly when requested; the daemon will automatically prompt the user to confirm."
                    );
                }
                ShellMode::Ask => {
                    out.push_str(
                        "- Shell (`run_shell`): `run_shell` is enabled — invoke `run_shell` directly when requested; the daemon will automatically prompt the user to confirm.\n",
                    );
                }
            }
        } else {
            out.push_str("- Shell (`run_shell`): `run_shell` is disabled.\n");
        }

        out
    }
}

/// Compose `base_soul` and `live_policy` within `max_chars` Unicode scalar values,
/// clipping `base_soul` **before** appending `live_policy` so the authoritative live
/// policy suffix is never truncated away by downstream instruction caps.
#[must_use]
pub fn compose_instructions(base_soul: &str, live_policy: &str, max_chars: usize) -> String {
    let base = base_soul.trim();
    let policy = live_policy.trim();

    if max_chars == 0 {
        return String::new();
    }
    if policy.is_empty() {
        return base.chars().take(max_chars).collect();
    }
    if base.is_empty() {
        return policy.chars().take(max_chars).collect();
    }

    let policy_chars = policy.chars().count();
    if policy_chars >= max_chars {
        return policy.chars().take(max_chars).collect();
    }

    let separator = "\n\n";
    let sep_chars = 2;
    let remaining = max_chars - policy_chars;
    if remaining <= sep_chars {
        return policy.to_owned();
    }

    let base_budget = remaining - sep_chars;
    let base_chars = base.chars().count();
    if base_chars <= base_budget {
        return format!("{base}{separator}{policy}");
    }

    let clipped_base: String = base.chars().take(base_budget).collect();
    let clipped_base = clipped_base.trim_end();
    if clipped_base.is_empty() {
        policy.to_owned()
    } else {
        format!("{clipped_base}{separator}{policy}")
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

    #[test]
    fn tool_policy_isolates_run_shell_from_allow_all_and_per_tool_overrides() {
        let mut policy = ToolPolicy {
            allow_all_standard_tools: true,
            shell_enabled: true,
            shell_mode: ShellMode::Ask,
            ..ToolPolicy::default()
        };
        policy
            .per_tool_overrides
            .insert(SHELL_TOOL_NAME.to_owned(), ToolPolicyOverride::ReadOnly);
        policy
            .tier_overrides
            .insert(SHELL_TOOL_NAME.to_owned(), ToolTier::ReadOnly);
        policy
            .per_tool_overrides
            .insert("open_url".to_owned(), ToolPolicyOverride::ConfirmRequired);
        policy
            .per_tool_overrides
            .insert("launch_app".to_owned(), ToolPolicyOverride::Disabled);

        // Standard & MCP tools auto-approved via allow_all_standard_tools
        assert_eq!(
            policy.effective_tier("clipboard_write", ToolTier::ConfirmRequired),
            ToolTier::ReadOnly
        );
        assert_eq!(
            policy.effective_tier("mcp__github__create_issue", ToolTier::ConfirmRequired),
            ToolTier::ReadOnly
        );

        // Explicit per_tool_overrides take precedence over allow_all_standard_tools
        assert_eq!(
            policy.effective_tier("open_url", ToolTier::ConfirmRequired),
            ToolTier::ConfirmRequired
        );
        assert!(policy.is_disabled("launch_app"));

        // run_shell is STRICTLY immune to allow_all_standard_tools and overrides
        assert_eq!(
            policy.effective_tier(SHELL_TOOL_NAME, ToolTier::ConfirmRequired),
            ToolTier::ConfirmRequired
        );
        assert!(!allow_always_allowed(SHELL_TOOL_NAME));
        assert!(allow_always_allowed("open_url"));
        assert!(allow_always_allowed("mcp__srv__tool"));

        // Shell disabled fails closed even under FullYolo
        let disabled_yolo = ToolPolicy {
            shell_enabled: false,
            shell_mode: ShellMode::FullYolo,
            ..ToolPolicy::default()
        };
        assert!(disabled_yolo.is_disabled(SHELL_TOOL_NAME));
        assert_eq!(
            disabled_yolo.effective_tier(SHELL_TOOL_NAME, ToolTier::ConfirmRequired),
            ToolTier::ConfirmRequired
        );
    }

    #[test]
    fn shell_mode_and_turn_taint_resolution_rules() {
        let policy = ToolPolicy {
            allow_all_standard_tools: true,
            shell_enabled: true,
            shell_mode: ShellMode::TaintAwareYolo,
            ..ToolPolicy::default()
        };

        // Clean turn: run_shell & orca_send_message auto-run
        assert_eq!(
            policy.effective_tier_for_turn(SHELL_TOOL_NAME, ToolTier::ConfirmRequired, false),
            ToolTier::ReadOnly
        );
        assert_eq!(
            policy.effective_tier_for_turn(
                ORCA_SEND_MESSAGE_TOOL_NAME,
                ToolTier::ConfirmRequired,
                false
            ),
            ToolTier::ReadOnly
        );

        // Tainted turn: both run_shell and orca_send_message deterministically downgrade
        assert_eq!(
            policy.effective_tier_for_turn(SHELL_TOOL_NAME, ToolTier::ConfirmRequired, true),
            ToolTier::ConfirmRequired
        );
        assert_eq!(
            policy.effective_tier_for_turn(
                ORCA_SEND_MESSAGE_TOOL_NAME,
                ToolTier::ConfirmRequired,
                true
            ),
            ToolTier::ConfirmRequired
        );

        // FullYolo keeps run_shell ReadOnly when tainted (if shell_enabled), while orca_send_message still downgrades
        let full_yolo = ToolPolicy {
            allow_all_standard_tools: true,
            shell_enabled: true,
            shell_mode: ShellMode::FullYolo,
            ..ToolPolicy::default()
        };
        assert_eq!(
            full_yolo.effective_tier_for_turn(SHELL_TOOL_NAME, ToolTier::ConfirmRequired, true),
            ToolTier::ReadOnly
        );
        assert_eq!(
            full_yolo.effective_tier_for_turn(
                ORCA_SEND_MESSAGE_TOOL_NAME,
                ToolTier::ConfirmRequired,
                true
            ),
            ToolTier::ConfirmRequired
        );

        // TurnTaint deduplication, banner note, and reset
        let taint = TurnTaint::new();
        assert!(!taint.is_tainted());
        assert_eq!(taint.taint_banner_note(), None);

        taint.mark_tainted("capture_screen");
        taint.mark_tainted("capture_screen");
        taint.mark_tainted("mcp__web__fetch");
        assert!(taint.is_tainted());
        assert_eq!(taint.sources(), vec!["capture_screen", "mcp__web__fetch"]);
        assert_eq!(
            taint.taint_banner_note().as_deref(),
            Some(
                "External data read in this awake session (capture_screen, mcp__web__fetch) — confirm required"
            )
        );

        taint.reset();
        assert!(!taint.is_tainted());
        assert_eq!(taint.taint_banner_note(), None);

        // Inverted allowlist taint source classification
        assert!(is_taint_source("capture_screen"));
        assert!(is_taint_source("clipboard_read"));
        assert!(is_taint_source("run_shell"));
        assert!(is_taint_source("orca_status"));
        assert!(is_taint_source("orca_send_message"));
        assert!(is_taint_source("mcp__srv__tool"));
        assert!(is_taint_source("custom_unknown_tool"));
        assert!(!is_taint_source("media_control"));
        assert!(!is_taint_source("open_url"));
        assert!(!is_taint_source("launch_app"));
        assert!(!is_taint_source("clipboard_write"));

        // Broadened taint-downgraded side-effect / exfiltration tools
        for downgraded in [
            SHELL_TOOL_NAME,
            ORCA_SEND_MESSAGE_TOOL_NAME,
            "open_url",
            "launch_app",
            "clipboard_write",
            "mcp__github__create_issue",
        ] {
            assert!(
                is_taint_downgraded_tool(downgraded),
                "expected {downgraded} to be taint-downgraded"
            );
            if downgraded != SHELL_TOOL_NAME {
                assert_eq!(
                    policy.effective_tier_for_turn(downgraded, ToolTier::ConfirmRequired, true),
                    ToolTier::ConfirmRequired
                );
            }
        }
        assert!(!is_taint_downgraded_tool("media_control"));
        assert!(!is_taint_downgraded_tool("orca_status"));
    }

    #[test]
    fn on_sleep_disarms_full_yolo_when_reset_yolo_on_sleep_enabled() {
        let mut policy = ToolPolicy {
            shell_enabled: true,
            shell_mode: ShellMode::FullYolo,
            reset_yolo_on_sleep: true,
            ..ToolPolicy::default()
        };
        assert!(policy.on_sleep());
        assert_eq!(policy.shell_mode, ShellMode::Ask);
        assert!(!policy.on_sleep());

        policy.shell_mode = ShellMode::TaintAwareYolo;
        assert!(!policy.on_sleep());
        assert_eq!(policy.shell_mode, ShellMode::TaintAwareYolo);

        policy.shell_mode = ShellMode::FullYolo;
        policy.reset_yolo_on_sleep = false;
        assert!(!policy.on_sleep());
        assert_eq!(policy.shell_mode, ShellMode::FullYolo);
    }

    #[test]
    fn tool_policy_deserializes_legacy_json_with_safe_defaults() {
        let parsed: ToolPolicy = serde_json::from_str("{}").expect("deserialize legacy");
        assert!(!parsed.allow_all_standard_tools);
        assert!(!parsed.shell_enabled);
        assert_eq!(parsed.shell_mode, ShellMode::Ask);
        assert!(parsed.reset_yolo_on_sleep);
        assert!(parsed.per_tool_overrides.is_empty());
        assert_eq!(parsed.confirm_timeout_ms, 20_000);
    }

    #[test]
    fn render_runtime_prompt_covers_disabled_overrides_shell_modes_and_taint() {
        let enabled = vec!["clipboard_read".to_owned(), "open_url".to_owned()];
        let enabled_with_shell = vec![
            "clipboard_read".to_owned(),
            "open_url".to_owned(),
            SHELL_TOOL_NAME.to_owned(),
        ];

        // 1. No tools enabled
        let disabled_prompt = ToolPolicy::default().render_runtime_prompt(&[], &[]);
        assert!(disabled_prompt.contains("# Live Tool Execution Policy"));
        assert!(disabled_prompt.contains("Runtime authority:"));
        assert!(disabled_prompt.contains("NEVER verbally ask for permission"));
        assert!(disabled_prompt.contains("no tools are currently enabled"));
        assert!(disabled_prompt.contains("`run_shell` is disabled"));

        // 2. Allow All + per_tool_overrides (Always/Ask/Disabled) + run_shell disabled
        let mut policy = ToolPolicy {
            allow_all_standard_tools: true,
            shell_enabled: false,
            shell_mode: ShellMode::Ask,
            ..ToolPolicy::default()
        };
        policy
            .per_tool_overrides
            .insert("clipboard_write".to_owned(), ToolPolicyOverride::ReadOnly);
        policy
            .per_tool_overrides
            .insert("open_url".to_owned(), ToolPolicyOverride::ConfirmRequired);
        policy
            .per_tool_overrides
            .insert("launch_app".to_owned(), ToolPolicyOverride::Disabled);
        // Bogus ReadOnly override on run_shell must never be advertised as Always.
        policy
            .per_tool_overrides
            .insert(SHELL_TOOL_NAME.to_owned(), ToolPolicyOverride::ReadOnly);

        let std_prompt = policy.render_runtime_prompt(&[], &enabled);
        assert!(std_prompt.contains("Allow All is enabled"));
        assert!(std_prompt.contains("clipboard_write=Always"));
        assert!(std_prompt.contains("open_url=Ask"));
        assert!(std_prompt.contains("launch_app=Disabled"));
        assert!(!std_prompt.contains("run_shell=Always"));
        assert!(std_prompt.contains("`run_shell` is disabled"));

        // 3. ShellMode::Ask
        policy.shell_enabled = true;
        policy.shell_mode = ShellMode::Ask;
        let ask_prompt = policy.render_runtime_prompt(&[], &enabled_with_shell);
        assert!(
            ask_prompt
                .contains("`run_shell` is enabled — invoke `run_shell` directly when requested; the daemon will automatically prompt the user to confirm.")
        );

        // 4. ShellMode::FullYolo
        policy.shell_mode = ShellMode::FullYolo;
        let yolo_prompt = policy.render_runtime_prompt(&[], &enabled_with_shell);
        assert!(
            yolo_prompt
                .contains("`run_shell` is enabled in Full YOLO mode — execute shell commands immediately via `run_shell` without asking first.")
        );

        // 5. ShellMode::TaintAwareYolo (clean)
        policy.shell_mode = ShellMode::TaintAwareYolo;
        let clean_prompt = policy.render_runtime_prompt(&[], &enabled_with_shell);
        assert!(
            clean_prompt
                .contains("`run_shell` is enabled in Taint-Aware YOLO (session clean) — invoke `run_shell` directly without asking first.")
        );

        // 6. ShellMode::TaintAwareYolo (tainted)
        let taint = vec!["capture_screen".to_owned(), "clipboard_read".to_owned()];
        let tainted_prompt = policy.render_runtime_prompt(&taint, &enabled_with_shell);
        assert!(tainted_prompt.contains(
            "`run_shell` is enabled in Taint-Aware YOLO (session tainted by capture_screen, clipboard_read)"
        ));
        assert!(
            tainted_prompt.contains("the daemon will automatically prompt the user to confirm")
        );
    }

    #[test]
    fn compose_instructions_clips_base_soul_before_appending_live_policy() {
        let policy = ToolPolicy {
            shell_enabled: true,
            shell_mode: ShellMode::FullYolo,
            ..ToolPolicy::default()
        };
        let live_policy = policy.render_runtime_prompt(&[], &[SHELL_TOOL_NAME.to_owned()]);

        // Short base soul: both preserved in full, policy comes AFTER soul.
        let short = compose_instructions("# Identity\nYou are Softwake.", &live_policy, 8_000);
        let id_pos = short.find("# Identity").expect("identity");
        let pol_pos = short
            .find("# Live Tool Execution Policy")
            .expect("live policy");
        assert!(id_pos < pol_pos);
        assert!(short.ends_with(live_policy.trim()));

        // Oversized custom soul pack with multi-byte UTF-8 (> 8_000 chars):
        // base soul is clipped BEFORE appending live_policy so live_policy is NEVER truncated.
        let huge_soul = format!("# Identity\n{}", "héllo 🌍 ".repeat(1_500));
        assert!(huge_soul.chars().count() > 8_000);
        let composed = compose_instructions(&huge_soul, &live_policy, 8_000);
        assert!(composed.chars().count() <= 8_000);
        assert!(composed.starts_with("# Identity"));
        assert!(
            composed.ends_with(live_policy.trim()),
            "live policy suffix must remain completely intact after clipping long soul"
        );
        assert!(composed.contains("Full YOLO mode"));

        // Edge cases: empty inputs and tiny caps
        assert_eq!(
            compose_instructions("", &live_policy, 8_000),
            live_policy.trim()
        );
        assert_eq!(compose_instructions("hello world", "", 5), "hello");
        assert_eq!(compose_instructions("hello", &live_policy, 0), "");
    }
}
