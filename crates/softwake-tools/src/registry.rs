//! Guarded two-tier tool registry enforcing the hard `Awake` gate, argument
//! validation, fail-closed Tier 2 confirmation, and race guards.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use crate::confirm::{ConfirmOutcome, ConfirmationHub};
use crate::policy::{
    DEFAULT_CONFIRM_TIMEOUT, ShellMode, ToolError, ToolOutput, ToolPolicy, ToolSpec, ToolTier,
    TurnTaint, allow_always_allowed, is_taint_source,
};

/// Runtime execution context passed into [`ToolRegistry::execute`] and [`ToolHandler::execute`].
pub struct ExecutionContext<'a> {
    is_awake: &'a dyn Fn() -> bool,
    is_cancelled: &'a dyn Fn() -> bool,
    confirm_hub: &'a ConfirmationHub,
    confirm_timeout: Duration,
    on_screen_capture: Option<&'a dyn Fn()>,
    turn_taint: Option<Arc<TurnTaint>>,
}

impl<'a> ExecutionContext<'a> {
    /// Construct a new [`ExecutionContext`].
    #[must_use]
    pub fn new(
        is_awake: &'a dyn Fn() -> bool,
        is_cancelled: &'a dyn Fn() -> bool,
        confirm_hub: &'a ConfirmationHub,
    ) -> Self {
        Self {
            is_awake,
            is_cancelled,
            confirm_hub,
            confirm_timeout: DEFAULT_CONFIRM_TIMEOUT,
            on_screen_capture: None,
            turn_taint: None,
        }
    }

    /// Override the confirmation timeout for Tier 2 tool calls.
    #[must_use]
    pub const fn with_confirm_timeout(mut self, timeout: Duration) -> Self {
        self.confirm_timeout = timeout;
        self
    }

    /// Attach a callback invoked immediately before capturing a screen frame
    /// so the UI can show an unmistakable capture indicator.
    #[must_use]
    pub fn with_screen_capture_hook(mut self, hook: &'a dyn Fn()) -> Self {
        self.on_screen_capture = Some(hook);
        self
    }

    /// Attach a per-turn [`TurnTaint`] tracker for deterministic taint-aware
    /// confirmation downgrades.
    #[must_use]
    pub fn with_turn_taint(mut self, turn_taint: Arc<TurnTaint>) -> Self {
        self.turn_taint = Some(turn_taint);
        self
    }

    /// Return `true` iff the assistant is currently in `Awake` state.
    #[must_use]
    pub fn is_awake(&self) -> bool {
        (self.is_awake)()
    }

    /// Return `true` if the current turn/operation has been cancelled.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        (self.is_cancelled)()
    }

    /// Access the shared [`ConfirmationHub`].
    #[must_use]
    pub const fn confirm_hub(&self) -> &'a ConfirmationHub {
        self.confirm_hub
    }

    /// Return the configured confirmation timeout.
    #[must_use]
    pub const fn confirm_timeout(&self) -> Duration {
        self.confirm_timeout
    }

    /// Access the optional per-turn [`TurnTaint`] tracker.
    #[must_use]
    pub fn turn_taint(&self) -> Option<&Arc<TurnTaint>> {
        self.turn_taint.as_ref()
    }

    /// Trigger the optional screen-capture indicator callback.
    pub fn notify_screen_capture(&self) {
        if let Some(hook) = self.on_screen_capture {
            hook();
        }
    }
}

/// Trait implemented by every built-in and MCP-backed tool handler.
pub trait ToolHandler: Send + Sync {
    /// Model-visible specification (name, description, JSON schema, default tier).
    fn spec(&self) -> ToolSpec;

    /// Validate parsed JSON arguments and build a concise human-readable summary
    /// BEFORE any Tier 2 confirmation is requested.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::InvalidArguments`], [`ToolError::PolicyDenied`], or
    /// [`ToolError::Disabled`] if the call cannot proceed.
    fn validate_and_summarize(&self, args: &serde_json::Value) -> Result<String, ToolError>;

    /// Execute the validated tool call.
    ///
    /// # Errors
    ///
    /// Returns a [`ToolError`] if execution fails, is cancelled, or is refused.
    fn execute(
        &self,
        args: &serde_json::Value,
        ctx: &ExecutionContext<'_>,
    ) -> Result<ToolOutput, ToolError>;
}

/// Central registry of built-in and MCP tools enforcing two-tier execution policy.
pub struct ToolRegistry {
    tools: BTreeMap<String, Arc<dyn ToolHandler>>,
    policy: ToolPolicy,
}

impl std::fmt::Debug for ToolRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let names: Vec<&str> = self.tools.keys().map(String::as_str).collect();
        f.debug_struct("ToolRegistry")
            .field("tools", &names)
            .field("policy", &self.policy)
            .finish()
    }
}

impl Default for ToolRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ToolRegistry {
    /// Create an empty [`ToolRegistry`] with default [`ToolPolicy`].
    #[must_use]
    pub fn new() -> Self {
        Self::with_policy(ToolPolicy::default())
    }

    /// Create an empty [`ToolRegistry`] with an explicit [`ToolPolicy`].
    #[must_use]
    pub fn with_policy(policy: ToolPolicy) -> Self {
        Self {
            tools: BTreeMap::new(),
            policy,
        }
    }

    /// Return the active [`ToolPolicy`].
    #[must_use]
    pub const fn policy(&self) -> &ToolPolicy {
        &self.policy
    }

    /// Replace the active [`ToolPolicy`].
    pub fn set_policy(&mut self, policy: ToolPolicy) {
        self.policy = policy;
    }

    /// Register (or replace) a tool handler by its `spec().name`.
    pub fn register(&mut self, handler: Arc<dyn ToolHandler>) {
        let name = handler.spec().name;
        self.tools.insert(name, handler);
    }

    /// Remove a tool handler by name, returning `true` if it was present.
    pub fn unregister(&mut self, name: &str) -> bool {
        self.tools.remove(name).is_some()
    }

    /// Remove all registered tools whose names start with `prefix`
    /// (e.g. `"mcp__server__"` on MCP server teardown).
    pub fn unregister_prefix(&mut self, prefix: &str) -> usize {
        let before = self.tools.len();
        self.tools.retain(|name, _| !name.starts_with(prefix));
        before - self.tools.len()
    }

    /// Look up a registered tool handler by name.
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&Arc<dyn ToolHandler>> {
        self.tools.get(name)
    }

    /// Return all enabled tool specifications with policy tier overrides applied.
    #[must_use]
    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools
            .values()
            .filter_map(|handler| {
                let mut spec = handler.spec();
                if self.policy.is_disabled(&spec.name) {
                    return None;
                }
                spec.tier = self.policy.effective_tier(&spec.name, spec.tier);
                Some(spec)
            })
            .collect()
    }

    /// Execute a tool call under the full two-tier security pipeline:
    ///
    /// 1. Hard `Awake` gate — refuses with [`ToolError::NotAwake`] immediately if not awake.
    /// 2. Cancellation check — refuses with [`ToolError::Cancelled`].
    /// 3. Tool lookup, disable check, and effective [`ToolTier`] resolution.
    /// 4. JSON argument parsing + `validate_and_summarize` BEFORE requesting confirmation.
    /// 5. If `ConfirmRequired`, blocks on [`ConfirmationHub`] and proceeds ONLY on `Approved`.
    /// 6. Re-checks `is_awake()` and `!is_cancelled()` right before invoking the handler.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError`] on gate refusal, validation failure, denied/timed-out/cancelled
    /// confirmation, or handler execution error.
    pub fn execute(
        &self,
        call_id: &str,
        name: &str,
        arguments_json: &str,
        ctx: &ExecutionContext<'_>,
    ) -> Result<ToolOutput, ToolError> {
        // 1. Hard Awake Gate: zero tool/MCP calls ever run in Sleep or Hibernate.
        if !ctx.is_awake() {
            tracing::warn!(call_id, tool = name, "refused tool call while not awake");
            return Err(ToolError::NotAwake);
        }

        // 2. Cancellation check.
        if ctx.is_cancelled() {
            return Err(ToolError::Cancelled);
        }

        // 3. Lookup tool, policy disable check, and effective tier.
        let handler = self
            .tools
            .get(name)
            .ok_or_else(|| ToolError::UnknownTool(name.to_owned()))?;

        if self.policy.is_disabled(name) {
            return Err(ToolError::Disabled(format!(
                "tool '{name}' is disabled by policy"
            )));
        }

        // 4. Parse JSON arguments and validate/summarize BEFORE requesting confirmation
        //    or recording session taint.
        let args = parse_arguments_object(arguments_json)?;
        let summary = handler.validate_and_summarize(&args)?;

        // 5. Atomically inspect session taint and — if this tool is a taint source —
        //    mark taint BEFORE confirmation / handler execution so concurrent tool calls
        //    cannot race past taint-aware confirmation. When `TaintAwareYolo` is active
        //    without an attached `TurnTaint`, fail closed as tainted.
        let spec = handler.spec();
        let taint_note = match ctx.turn_taint() {
            Some(taint) => taint.check_and_mark(name, is_taint_source(name)),
            None if self.policy.shell_mode == ShellMode::TaintAwareYolo => {
                Some("No taint tracker attached — confirm required".to_owned())
            }
            None => None,
        };
        let is_tainted = taint_note.is_some();
        let effective_tier = self
            .policy
            .effective_tier_for_turn(name, spec.tier, is_tainted);

        // 6. Tier 2 confirmation gate (fail-closed).
        if effective_tier == ToolTier::ConfirmRequired {
            tracing::debug!(
                call_id,
                tool = name,
                is_tainted,
                "awaiting Tier 2 confirmation"
            );
            let allow_always = allow_always_allowed(name) && !is_tainted;
            let outcome = ctx.confirm_hub().request_confirmation_with_policy(
                call_id,
                name,
                &summary,
                ctx.confirm_timeout(),
                allow_always,
                taint_note,
                &|| !ctx.is_awake() || ctx.is_cancelled(),
            );
            match outcome {
                ConfirmOutcome::Approved => {}
                ConfirmOutcome::Denied => return Err(ToolError::ConfirmationDenied),
                ConfirmOutcome::TimedOut => return Err(ToolError::ConfirmationTimedOut),
                ConfirmOutcome::Cancelled => {
                    if !ctx.is_awake() {
                        return Err(ToolError::NotAwake);
                    }
                    return Err(ToolError::Cancelled);
                }
            }
        }

        // 7. Race guard right before running the handler.
        if !ctx.is_awake() {
            return Err(ToolError::NotAwake);
        }
        if ctx.is_cancelled() {
            return Err(ToolError::Cancelled);
        }

        handler.execute(&args, ctx)
    }
}

fn parse_arguments_object(arguments_json: &str) -> Result<serde_json::Value, ToolError> {
    let trimmed = arguments_json.trim();
    if trimmed.is_empty() {
        return Ok(serde_json::json!({}));
    }
    let value: serde_json::Value = serde_json::from_str(trimmed)
        .map_err(|err| ToolError::InvalidArguments(format!("malformed JSON arguments: {err}")))?;
    if !value.is_object() {
        return Err(ToolError::InvalidArguments(
            "tool arguments must be a JSON object".to_owned(),
        ));
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::thread;

    use serde_json::json;

    use super::*;

    struct CountingTool {
        name: String,
        tier: ToolTier,
        invocations: Arc<AtomicUsize>,
    }

    impl CountingTool {
        fn new(name: &str, tier: ToolTier) -> (Arc<Self>, Arc<AtomicUsize>) {
            let invocations = Arc::new(AtomicUsize::new(0));
            let tool = Arc::new(Self {
                name: name.to_owned(),
                tier,
                invocations: Arc::clone(&invocations),
            });
            (tool, invocations)
        }
    }

    impl ToolHandler for CountingTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: self.name.clone(),
                description: format!("Counting test tool {}", self.name),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "value": { "type": "string" }
                    }
                }),
                tier: self.tier,
            }
        }

        fn validate_and_summarize(&self, args: &serde_json::Value) -> Result<String, ToolError> {
            if let Some(val) = args.get("value")
                && !val.is_string()
            {
                return Err(ToolError::InvalidArguments(
                    "value must be a string".to_owned(),
                ));
            }
            Ok(format!("Run {}", self.name))
        }

        fn execute(
            &self,
            args: &serde_json::Value,
            _ctx: &ExecutionContext<'_>,
        ) -> Result<ToolOutput, ToolError> {
            let count = self.invocations.fetch_add(1, Ordering::SeqCst) + 1;
            let val = args
                .get("value")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("ok");
            Ok(ToolOutput::success(
                format!("{val}:{count}"),
                format!("Executed {}", self.name),
            ))
        }
    }

    #[test]
    fn refuses_both_tiers_when_not_awake() {
        let mut registry = ToolRegistry::new();
        let (t1, c1) = CountingTool::new("read_tool", ToolTier::ReadOnly);
        let (t2, c2) = CountingTool::new("write_tool", ToolTier::ConfirmRequired);
        registry.register(t1);
        registry.register(t2);

        let hub = ConfirmationHub::new();
        let ctx = ExecutionContext::new(&|| false, &|| false, &hub);

        assert_eq!(
            registry.execute("c1", "read_tool", "{}", &ctx),
            Err(ToolError::NotAwake)
        );
        assert_eq!(
            registry.execute("c2", "write_tool", "{}", &ctx),
            Err(ToolError::NotAwake)
        );
        assert_eq!(c1.load(Ordering::SeqCst), 0);
        assert_eq!(c2.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn tier1_executes_automatically_while_awake() {
        let mut registry = ToolRegistry::new();
        let (t1, c1) = CountingTool::new("read_tool", ToolTier::ReadOnly);
        registry.register(t1);

        let hub = ConfirmationHub::new();
        let ctx = ExecutionContext::new(&|| true, &|| false, &hub);

        let out = registry
            .execute("c1", "read_tool", r#"{"value":"hello"}"#, &ctx)
            .expect("tier 1 succeeds");
        assert!(out.ok);
        assert_eq!(out.content, "hello:1");
        assert_eq!(c1.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn tier2_executes_only_when_approved_and_fails_closed_otherwise() {
        let mut registry = ToolRegistry::new();
        let (t2, c2) = CountingTool::new("write_tool", ToolTier::ConfirmRequired);
        registry.register(t2);

        let hub = Arc::new(ConfirmationHub::new());

        // 1. Timeout -> ConfirmationTimedOut, handler NOT called.
        let ctx_timeout = ExecutionContext::new(&|| true, &|| false, &hub)
            .with_confirm_timeout(Duration::from_millis(80));
        assert_eq!(
            registry.execute("call-timeout", "write_tool", "{}", &ctx_timeout),
            Err(ToolError::ConfirmationTimedOut)
        );
        assert_eq!(c2.load(Ordering::SeqCst), 0);

        // 2. Denied -> ConfirmationDenied, handler NOT called.
        let hub_bg = Arc::clone(&hub);
        let deny_thread = thread::spawn(move || {
            while !hub_bg.has_pending() {
                thread::sleep(Duration::from_millis(10));
            }
            assert!(hub_bg.resolve("call-deny", false));
        });
        let ctx = ExecutionContext::new(&|| true, &|| false, &hub)
            .with_confirm_timeout(Duration::from_secs(2));
        assert_eq!(
            registry.execute("call-deny", "write_tool", "{}", &ctx),
            Err(ToolError::ConfirmationDenied)
        );
        deny_thread.join().expect("join");
        assert_eq!(c2.load(Ordering::SeqCst), 0);

        // 3. Cancelled via cancel_all() -> Cancelled, handler NOT called.
        let hub_bg = Arc::clone(&hub);
        let cancel_all_thread = thread::spawn(move || {
            while !hub_bg.has_pending() {
                thread::sleep(Duration::from_millis(10));
            }
            hub_bg.cancel_all();
        });
        assert_eq!(
            registry.execute("call-cancel-all", "write_tool", "{}", &ctx),
            Err(ToolError::Cancelled)
        );
        cancel_all_thread.join().expect("join");
        assert_eq!(c2.load(Ordering::SeqCst), 0);

        // 4. Cancelled via cancel flag -> Cancelled, handler NOT called.
        let cancelled = Arc::new(AtomicBool::new(false));
        let flag_bg = Arc::clone(&cancelled);
        let flag_thread = thread::spawn(move || {
            thread::sleep(Duration::from_millis(60));
            flag_bg.store(true, Ordering::SeqCst);
        });
        let is_cancelled = || cancelled.load(Ordering::SeqCst);
        let ctx_cancel = ExecutionContext::new(&|| true, &is_cancelled, &hub)
            .with_confirm_timeout(Duration::from_secs(2));
        assert_eq!(
            registry.execute("call-cancel-flag", "write_tool", "{}", &ctx_cancel),
            Err(ToolError::Cancelled)
        );
        flag_thread.join().expect("join");
        assert_eq!(c2.load(Ordering::SeqCst), 0);

        // 5. Concurrent Sleep during confirmation -> NotAwake, handler NOT called.
        let awake = Arc::new(AtomicBool::new(true));
        let awake_bg = Arc::clone(&awake);
        let sleep_thread = thread::spawn(move || {
            thread::sleep(Duration::from_millis(60));
            awake_bg.store(false, Ordering::SeqCst);
        });
        let is_awake = || awake.load(Ordering::SeqCst);
        let ctx_sleep = ExecutionContext::new(&is_awake, &|| false, &hub)
            .with_confirm_timeout(Duration::from_secs(2));
        assert_eq!(
            registry.execute("call-sleep", "write_tool", "{}", &ctx_sleep),
            Err(ToolError::NotAwake)
        );
        sleep_thread.join().expect("join");
        assert_eq!(c2.load(Ordering::SeqCst), 0);

        // 6. Approved -> handler executes once.
        let hub_bg = Arc::clone(&hub);
        let approve_thread = thread::spawn(move || {
            while !hub_bg.has_pending() {
                thread::sleep(Duration::from_millis(10));
            }
            assert!(hub_bg.resolve("call-approve", true));
        });
        let out = registry
            .execute("call-approve", "write_tool", r#"{"value":"go"}"#, &ctx)
            .expect("approved executes");
        approve_thread.join().expect("join");
        assert!(out.ok);
        assert_eq!(out.content, "go:1");
        assert_eq!(c2.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn invalid_args_fail_before_requesting_confirmation() {
        let mut registry = ToolRegistry::new();
        let (t2, c2) = CountingTool::new("write_tool", ToolTier::ConfirmRequired);
        registry.register(t2);

        let hub = ConfirmationHub::new();
        let ctx = ExecutionContext::new(&|| true, &|| false, &hub)
            .with_confirm_timeout(Duration::from_secs(5));

        let err = registry
            .execute("call-bad", "write_tool", r#"{"value":123}"#, &ctx)
            .expect_err("invalid args must fail immediately");
        assert!(matches!(err, ToolError::InvalidArguments(_)));
        assert!(!hub.has_pending());
        assert_eq!(c2.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn allow_all_standard_tools_and_overrides_still_require_confirm_for_run_shell() {
        use crate::policy::{SHELL_TOOL_NAME, ShellMode, ToolPolicyOverride};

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
            .per_tool_overrides
            .insert("open_url".to_owned(), ToolPolicyOverride::ConfirmRequired);
        policy
            .per_tool_overrides
            .insert("launch_app".to_owned(), ToolPolicyOverride::Disabled);

        let mut registry = ToolRegistry::with_policy(policy);
        let (clip, c_clip) = CountingTool::new("clipboard_write", ToolTier::ConfirmRequired);
        let (mcp, c_mcp) = CountingTool::new("mcp__srv__act", ToolTier::ConfirmRequired);
        let (url, c_url) = CountingTool::new("open_url", ToolTier::ConfirmRequired);
        let (app, _c_app) = CountingTool::new("launch_app", ToolTier::ConfirmRequired);
        let (shell, c_shell) = CountingTool::new(SHELL_TOOL_NAME, ToolTier::ConfirmRequired);
        registry.register(clip);
        registry.register(mcp);
        registry.register(url);
        registry.register(app);
        registry.register(shell);

        let hub = Arc::new(ConfirmationHub::new());
        let ctx = ExecutionContext::new(&|| true, &|| false, &hub)
            .with_confirm_timeout(Duration::from_secs(2));

        // Standard & MCP tools auto-run without confirmation
        assert!(
            registry
                .execute("c1", "clipboard_write", "{}", &ctx)
                .is_ok()
        );
        assert!(registry.execute("c2", "mcp__srv__act", "{}", &ctx).is_ok());
        assert_eq!(c_clip.load(Ordering::SeqCst), 1);
        assert_eq!(c_mcp.load(Ordering::SeqCst), 1);

        // Disabled per_tool_override is honored even under allow_all_standard_tools
        assert!(matches!(
            registry.execute("c3", "launch_app", "{}", &ctx),
            Err(ToolError::Disabled(_))
        ));

        // Explicit ConfirmRequired override on open_url prompts with allow_always_allowed == true
        let hub_bg = Arc::clone(&hub);
        let url_t = thread::spawn(move || {
            while !hub_bg.has_pending() {
                thread::sleep(Duration::from_millis(5));
            }
            let info = hub_bg.pending_info_for("c4").expect("pending url info");
            assert!(info.allow_always_allowed);
            assert_eq!(info.taint_reason, None);
            assert!(hub_bg.resolve("c4", true));
        });
        assert!(registry.execute("c4", "open_url", "{}", &ctx).is_ok());
        url_t.join().expect("join");
        assert_eq!(c_url.load(Ordering::SeqCst), 1);

        // run_shell STILL requires confirmation with allow_always_allowed == false
        let hub_bg = Arc::clone(&hub);
        let shell_t = thread::spawn(move || {
            while !hub_bg.has_pending() {
                thread::sleep(Duration::from_millis(5));
            }
            let info = hub_bg.pending_info_for("c5").expect("pending shell info");
            assert!(!info.allow_always_allowed);
            assert!(hub_bg.resolve("c5", true));
        });
        assert!(registry.execute("c5", SHELL_TOOL_NAME, "{}", &ctx).is_ok());
        shell_t.join().expect("join");
        assert_eq!(c_shell.load(Ordering::SeqCst), 1);
    }

    fn spawn_tainted_approver(
        hub: &Arc<ConfirmationHub>,
        call_id: &str,
        expected_source: &str,
    ) -> thread::JoinHandle<()> {
        let hub_bg = Arc::clone(hub);
        let call_id_bg = call_id.to_owned();
        let expected_src = expected_source.to_owned();
        thread::spawn(move || {
            while !hub_bg.has_pending() {
                thread::sleep(Duration::from_millis(5));
            }
            let info = hub_bg
                .pending_info_for(&call_id_bg)
                .expect("pending tainted confirmation");
            assert!(!info.allow_always_allowed);
            assert!(
                info.taint_reason
                    .as_deref()
                    .is_some_and(|r| r.contains(&expected_src))
            );
            assert!(hub_bg.resolve(&call_id_bg, true));
        })
    }

    #[test]
    fn taint_aware_yolo_auto_runs_clean_turn_and_downgrades_after_taint() {
        use crate::policy::{ORCA_SEND_MESSAGE_TOOL_NAME, SHELL_TOOL_NAME, ShellMode};

        let policy = ToolPolicy {
            allow_all_standard_tools: true,
            shell_enabled: true,
            shell_mode: ShellMode::TaintAwareYolo,
            ..ToolPolicy::default()
        };
        let mut registry = ToolRegistry::with_policy(policy);
        let (shell, c_shell) = CountingTool::new(SHELL_TOOL_NAME, ToolTier::ConfirmRequired);
        let (orca_send, c_orca) =
            CountingTool::new(ORCA_SEND_MESSAGE_TOOL_NAME, ToolTier::ConfirmRequired);
        let (clip_read, _) = CountingTool::new("clipboard_read", ToolTier::ReadOnly);
        let (cap_screen, _) = CountingTool::new("capture_screen", ToolTier::ReadOnly);
        let (mcp_tool, _) = CountingTool::new("mcp__ext__fetch", ToolTier::ReadOnly);
        registry.register(shell);
        registry.register(orca_send);
        registry.register(clip_read);
        registry.register(cap_screen);
        registry.register(mcp_tool);

        let hub = Arc::new(ConfirmationHub::new());
        let taint = Arc::new(TurnTaint::new());
        let ctx = ExecutionContext::new(&|| true, &|| false, &hub)
            .with_confirm_timeout(Duration::from_secs(2))
            .with_turn_taint(Arc::clone(&taint));

        // 1. Clean turn: first run_shell auto-runs without confirmation AND taints the turn.
        assert!(
            registry
                .execute("sh-1", SHELL_TOOL_NAME, "{}", &ctx)
                .is_ok()
        );
        assert_eq!(c_shell.load(Ordering::SeqCst), 1);
        assert!(taint.is_tainted());
        assert_eq!(taint.sources(), vec![SHELL_TOOL_NAME]);

        // 2. Second run_shell in same turn MUST prompt with taint_reason and allow_always_allowed == false.
        let t = spawn_tainted_approver(&hub, "sh-2", "run_shell");
        assert!(
            registry
                .execute("sh-2", SHELL_TOOL_NAME, "{}", &ctx)
                .is_ok()
        );
        t.join().expect("join");
        assert_eq!(c_shell.load(Ordering::SeqCst), 2);

        // 3. Reset restores clean-turn auto-run.
        taint.reset();
        assert!(
            registry
                .execute("sh-3", SHELL_TOOL_NAME, "{}", &ctx)
                .is_ok()
        );
        assert_eq!(c_shell.load(Ordering::SeqCst), 3);

        // 4. Test capture_screen, clipboard_read, and mcp__* each taint the turn and
        //    downgrade BOTH run_shell and orca_send_message (even with allow_all_standard_tools).
        for (idx, source) in ["capture_screen", "clipboard_read", "mcp__ext__fetch"]
            .into_iter()
            .enumerate()
        {
            taint.reset();
            assert!(
                registry
                    .execute(&format!("src-{idx}"), source, "{}", &ctx)
                    .is_ok()
            );
            assert!(taint.is_tainted());

            let call_sh = format!("tainted-sh-{idx}");
            let t_sh = spawn_tainted_approver(&hub, &call_sh, source);
            assert!(
                registry
                    .execute(&call_sh, SHELL_TOOL_NAME, "{}", &ctx)
                    .is_ok()
            );
            t_sh.join().expect("join");

            let call_orca = format!("tainted-orca-{idx}");
            let t_orca = spawn_tainted_approver(&hub, &call_orca, source);
            assert!(
                registry
                    .execute(&call_orca, ORCA_SEND_MESSAGE_TOOL_NAME, "{}", &ctx)
                    .is_ok()
            );
            t_orca.join().expect("join");
        }
        assert_eq!(c_orca.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn full_yolo_auto_runs_tainted_shell_but_fails_closed_when_disabled_or_not_awake() {
        use crate::policy::{SHELL_TOOL_NAME, ShellMode};

        let policy = ToolPolicy {
            shell_enabled: true,
            shell_mode: ShellMode::FullYolo,
            ..ToolPolicy::default()
        };
        let mut registry = ToolRegistry::with_policy(policy);
        let (shell, c_shell) = CountingTool::new(SHELL_TOOL_NAME, ToolTier::ConfirmRequired);
        registry.register(shell);

        let hub = ConfirmationHub::new();
        let taint = Arc::new(TurnTaint::new());
        taint.mark_tainted("capture_screen");

        // Awake + shell_enabled + FullYolo: runs without confirmation even when tainted
        let ctx_awake =
            ExecutionContext::new(&|| true, &|| false, &hub).with_turn_taint(Arc::clone(&taint));
        assert!(
            registry
                .execute("fy-1", SHELL_TOOL_NAME, "{}", &ctx_awake)
                .is_ok()
        );
        assert_eq!(c_shell.load(Ordering::SeqCst), 1);

        // Not awake: fails closed
        let ctx_sleep =
            ExecutionContext::new(&|| false, &|| false, &hub).with_turn_taint(Arc::clone(&taint));
        assert_eq!(
            registry.execute("fy-2", SHELL_TOOL_NAME, "{}", &ctx_sleep),
            Err(ToolError::NotAwake)
        );
        assert_eq!(c_shell.load(Ordering::SeqCst), 1);

        // shell_enabled == false: fails closed even under FullYolo
        registry.set_policy(ToolPolicy {
            shell_enabled: false,
            shell_mode: ShellMode::FullYolo,
            ..ToolPolicy::default()
        });
        assert!(matches!(
            registry.execute("fy-3", SHELL_TOOL_NAME, "{}", &ctx_awake),
            Err(ToolError::Disabled(_))
        ));
        assert_eq!(c_shell.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn taint_aware_yolo_fails_closed_when_turn_taint_is_absent() {
        use crate::policy::SHELL_TOOL_NAME;

        let policy = ToolPolicy {
            shell_enabled: true,
            shell_mode: ShellMode::TaintAwareYolo,
            ..ToolPolicy::default()
        };
        let mut registry = ToolRegistry::with_policy(policy);
        let (shell, c_shell) = CountingTool::new(SHELL_TOOL_NAME, ToolTier::ConfirmRequired);
        registry.register(shell);

        let hub = Arc::new(ConfirmationHub::new());
        // No `.with_turn_taint(...)` attached!
        let ctx = ExecutionContext::new(&|| true, &|| false, &hub)
            .with_confirm_timeout(Duration::from_secs(2));

        let hub_bg = Arc::clone(&hub);
        let t = thread::spawn(move || {
            while !hub_bg.has_pending() {
                thread::sleep(Duration::from_millis(5));
            }
            let info = hub_bg
                .pending_info_for("no-taint-call")
                .expect("must require confirmation when TurnTaint is absent");
            assert!(!info.allow_always_allowed);
            assert!(
                info.taint_reason
                    .as_deref()
                    .is_some_and(|r| r.contains("No taint tracker attached"))
            );
            assert!(hub_bg.resolve("no-taint-call", false));
        });

        assert_eq!(
            registry.execute("no-taint-call", SHELL_TOOL_NAME, "{}", &ctx),
            Err(ToolError::ConfirmationDenied)
        );
        t.join().expect("join");
        assert_eq!(c_shell.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn concurrent_taint_source_blocks_parallel_run_shell_before_handler_finishes() {
        use std::sync::mpsc;

        use crate::policy::SHELL_TOOL_NAME;

        struct SlowClipboardRead {
            entered_tx: std::sync::Mutex<Option<mpsc::SyncSender<()>>>,
        }

        impl ToolHandler for SlowClipboardRead {
            fn spec(&self) -> ToolSpec {
                ToolSpec {
                    name: "clipboard_read".to_owned(),
                    description: "Slow clipboard read".to_owned(),
                    parameters: json!({ "type": "object" }),
                    tier: ToolTier::ReadOnly,
                }
            }

            fn validate_and_summarize(
                &self,
                _args: &serde_json::Value,
            ) -> Result<String, ToolError> {
                Ok("Read clipboard".to_owned())
            }

            fn execute(
                &self,
                _args: &serde_json::Value,
                _ctx: &ExecutionContext<'_>,
            ) -> Result<ToolOutput, ToolError> {
                if let Some(tx) = self.entered_tx.lock().expect("lock").take() {
                    let _ = tx.send(());
                }
                thread::sleep(Duration::from_millis(60));
                Ok(ToolOutput::success("untrusted clipboard data", "Read"))
            }
        }

        let policy = ToolPolicy {
            allow_all_standard_tools: true,
            shell_enabled: true,
            shell_mode: ShellMode::TaintAwareYolo,
            ..ToolPolicy::default()
        };
        let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
        let mut registry = ToolRegistry::with_policy(policy);
        registry.register(Arc::new(SlowClipboardRead {
            entered_tx: std::sync::Mutex::new(Some(entered_tx)),
        }));
        let (shell, c_shell) = CountingTool::new(SHELL_TOOL_NAME, ToolTier::ConfirmRequired);
        registry.register(shell);

        let registry = Arc::new(registry);
        let hub = Arc::new(ConfirmationHub::new());
        let taint = Arc::new(TurnTaint::new());

        let reg_read = Arc::clone(&registry);
        let hub_read = Arc::clone(&hub);
        let taint_read = Arc::clone(&taint);
        let read_thread = thread::spawn(move || {
            let ctx =
                ExecutionContext::new(&|| true, &|| false, &hub_read).with_turn_taint(taint_read);
            reg_read
                .execute("parallel-read", "clipboard_read", "{}", &ctx)
                .expect("clipboard_read succeeds")
        });

        // Wait until clipboard_read is mid-flight inside execute() (before it returns).
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("clipboard_read entered execute");

        // Concurrent run_shell MUST already observe taint and require Tier 2 confirmation.
        let approver = spawn_tainted_approver(&hub, "parallel-shell", "clipboard_read");
        let ctx_shell = ExecutionContext::new(&|| true, &|| false, &hub)
            .with_confirm_timeout(Duration::from_secs(2))
            .with_turn_taint(Arc::clone(&taint));
        let shell_out = registry
            .execute("parallel-shell", SHELL_TOOL_NAME, "{}", &ctx_shell)
            .expect("approved after taint downgrade");
        approver.join().expect("join approver");
        let read_out = read_thread.join().expect("join read thread");

        assert!(read_out.ok);
        assert!(shell_out.ok);
        assert_eq!(c_shell.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn tainted_session_downgrades_all_side_effect_tools_even_under_allow_all() {
        use crate::policy::ORCA_SEND_MESSAGE_TOOL_NAME;

        let policy = ToolPolicy {
            allow_all_standard_tools: true,
            shell_enabled: true,
            shell_mode: ShellMode::TaintAwareYolo,
            ..ToolPolicy::default()
        };
        let mut registry = ToolRegistry::with_policy(policy);
        for name in [
            "orca_status",
            ORCA_SEND_MESSAGE_TOOL_NAME,
            "open_url",
            "launch_app",
            "clipboard_write",
            "mcp__github__post",
        ] {
            let tier = if name == "orca_status" {
                ToolTier::ReadOnly
            } else {
                ToolTier::ConfirmRequired
            };
            let (tool, _) = CountingTool::new(name, tier);
            registry.register(tool);
        }

        let hub = Arc::new(ConfirmationHub::new());
        let taint = Arc::new(TurnTaint::new());
        let ctx = ExecutionContext::new(&|| true, &|| false, &hub)
            .with_confirm_timeout(Duration::from_secs(2))
            .with_turn_taint(Arc::clone(&taint));

        // orca_status is now a taint source!
        assert!(registry.execute("st-1", "orca_status", "{}", &ctx).is_ok());
        assert!(taint.is_tainted());

        // Every side-effect / exfiltration tool downgrades back to ConfirmRequired.
        for (i, tool_name) in [
            ORCA_SEND_MESSAGE_TOOL_NAME,
            "open_url",
            "launch_app",
            "clipboard_write",
            "mcp__github__post",
        ]
        .into_iter()
        .enumerate()
        {
            let call_id = format!("side-effect-{i}");
            let approver = spawn_tainted_approver(&hub, &call_id, "orca_status");
            assert!(registry.execute(&call_id, tool_name, "{}", &ctx).is_ok());
            approver.join().expect("join");
        }
    }
}
