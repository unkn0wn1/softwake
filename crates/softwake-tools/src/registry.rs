//! Guarded two-tier tool registry enforcing the hard `Awake` gate, argument
//! validation, fail-closed Tier 2 confirmation, and race guards.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use crate::confirm::{ConfirmOutcome, ConfirmationHub};
use crate::policy::{
    DEFAULT_CONFIRM_TIMEOUT, ToolError, ToolOutput, ToolPolicy, ToolSpec, ToolTier,
};

/// Runtime execution context passed into [`ToolRegistry::execute`] and [`ToolHandler::execute`].
pub struct ExecutionContext<'a> {
    is_awake: &'a dyn Fn() -> bool,
    is_cancelled: &'a dyn Fn() -> bool,
    confirm_hub: &'a ConfirmationHub,
    confirm_timeout: Duration,
    on_screen_capture: Option<&'a dyn Fn()>,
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

        let spec = handler.spec();
        let effective_tier = self.policy.effective_tier(name, spec.tier);

        // 4. Parse JSON arguments and validate/summarize BEFORE requesting confirmation.
        let args = parse_arguments_object(arguments_json)?;
        let summary = handler.validate_and_summarize(&args)?;

        // 5. Tier 2 confirmation gate (fail-closed).
        if effective_tier == ToolTier::ConfirmRequired {
            tracing::debug!(call_id, tool = name, "awaiting Tier 2 confirmation");
            let outcome = ctx.confirm_hub().request_confirmation(
                call_id,
                name,
                &summary,
                ctx.confirm_timeout(),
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

        // 6. Race guard right before running the handler.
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
}
