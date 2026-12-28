//! Guarded Phase 2 tool runtime (`ToolsRuntime`) wiring `softwake-tools` into
//! both xAI S2S and local `LocalConversationEngine` execution paths.
//!
//! Hard invariants enforced here:
//! - **Zero tools / zero MCP in Sleep or Hibernate:** `is_awake` is synchronized
//!   strictly with `softwake_state::Machine::permit_tool_dispatch().is_ok()`.
//!   MCP stdio subprocesses are NEVER spawned during boot (`Sleep`) or while
//!   `is_awake == false`, and [`ToolsRuntime::shutdown_mcp_servers`] tears down
//!   every active MCP client synchronously inside `Effect::ReleaseActingResources`.
//! - **Zero locks held across tool execution or confirmation waits:** tool
//!   dispatch snapshots `Arc<ToolRegistry>` under a brief read lock and releases
//!   it immediately before calling `ToolRegistry::execute`.
//! - **Fail-closed Tier 2 confirmation:** [`ConfirmationHub`] notifies the
//!   Supervisor via [`SupervisorConfirmNotifier`] and unblocks immediately on
//!   UI approval/denial, typed/spoken confirmation, timeout, barge-in, or `Sleep`.

use std::fmt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::SyncSender;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::{Duration, Instant};

use softwake_tools::{
    CaptureScreenTool, ClipboardBackend, ConfirmNotifier, ConfirmOutcome, ConfirmationHub,
    ExecutionContext, LauncherBackend, LauncherConfig, McpClient, McpToolHandler, OrcaBridgeConfig,
    OrcaCommandRunner, OsClipboard, OsLauncher, OsOrcaRunner, OsScreenCapturer, OsShellRunner,
    PendingConfirmInfo, ScreenCaptureConfig, ScreenCapturer, ShellRunner, ShellToolConfig,
    ToolError, ToolHandler, ToolOutput, ToolRegistry, ToolSpec, ToolTier, TurnTaint,
    VisionAnalyzer, format_tool_output_detail, format_tool_start_details, register_clipboard_tools,
    register_launcher_tools, register_orca_tools, register_shell_tool,
};
use softwake_voice::{
    CancelToken, GeminiVisionConfig, LocalVisionConfig, OpenAiVisionClient, ProviderKeyId,
    ToolDefinition, ToolTurnDispatcher, VisionBackendConfig, XaiVisionConfig, load_saved_key,
    load_xai_tokens, provider_keys_path, xai_auth_path,
};

use crate::config::{PersistedToolsConfig, PersistedVisionConfig, tool_tier_to_wire};
use crate::setup::DEFAULT_LLM_URL;
use crate::supervisor::SupervisorMsg;

/// Injectable OS/tool backends for [`ToolsRuntime`].
///
/// Production uses [`ToolsBackends::default`] (real OS clipboard, launcher,
/// `orca` CLI runner, single-frame screen capturer, and [`OpenAiVisionClient`]).
/// Integration tests inject deterministic mocks and short confirmation timeouts.
pub struct ToolsBackends {
    /// Runner for built-in `orca_status` and `orca_send_message` tools.
    pub orca_runner: Arc<dyn OrcaCommandRunner>,
    /// Backend for built-in `clipboard_read` and `clipboard_write` tools.
    pub clipboard: Arc<dyn ClipboardBackend>,
    /// Backend for built-in `open_url`, `launch_app`, and `media_control` tools.
    pub launcher: Arc<dyn LauncherBackend>,
    /// Backend for single-frame `capture_screen` capture.
    pub screen_capturer: Arc<dyn ScreenCapturer>,
    /// Runner for opt-in `run_shell` tool.
    pub shell_runner: Arc<dyn ShellRunner>,
    /// Optional mock vision analyzer overriding [`OpenAiVisionClient`].
    pub vision_analyzer_override: Option<Arc<dyn VisionAnalyzer>>,
    /// Extra registered tool handlers (primarily for deterministic E2E tests).
    pub extra_tools: Vec<Arc<dyn ToolHandler>>,
    /// Optional sub-second confirmation timeout override (for fast timeout tests).
    pub confirm_timeout_override: Option<Duration>,
    /// Additional secret values to scrub from IPC tool events (primarily for deterministic tests;
    /// redacted in `Debug`).
    pub extra_secrets: Vec<String>,
}

impl Default for ToolsBackends {
    fn default() -> Self {
        Self {
            orca_runner: Arc::new(OsOrcaRunner),
            clipboard: Arc::new(OsClipboard),
            launcher: Arc::new(OsLauncher),
            screen_capturer: Arc::new(OsScreenCapturer),
            shell_runner: Arc::new(OsShellRunner),
            vision_analyzer_override: None,
            extra_tools: Vec::new(),
            confirm_timeout_override: None,
            extra_secrets: Vec::new(),
        }
    }
}

impl fmt::Debug for ToolsBackends {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ToolsBackends")
            .field(
                "has_vision_override",
                &self.vision_analyzer_override.is_some(),
            )
            .field("extra_tools_count", &self.extra_tools.len())
            .field("confirm_timeout_override", &self.confirm_timeout_override)
            .field("extra_secrets_count", &self.extra_secrets.len())
            .finish_non_exhaustive()
    }
}

const MIN_RUNTIME_SECRET_LEN: usize = 6;

fn collect_runtime_secrets_from(
    provider_keys_file: Option<&Path>,
    xai_auth_file: Option<&Path>,
    env_lookup: &dyn Fn(&str) -> Option<String>,
    extra: &[String],
) -> Vec<String> {
    let mut secrets: Vec<String> = Vec::new();
    let mut push_secret = |raw: &str| {
        let trimmed = raw.trim();
        if trimmed.len() >= MIN_RUNTIME_SECRET_LEN && !secrets.iter().any(|s| s == trimmed) {
            secrets.push(trimmed.to_owned());
        }
    };

    if let Some(path) = provider_keys_file.filter(|p| p.exists()) {
        for provider in ProviderKeyId::ALL {
            if let Ok(Some(saved)) = load_saved_key(path, *provider) {
                push_secret(&saved);
            }
        }
    }

    if let Some(path) = xai_auth_file.filter(|p| p.exists()) {
        if let Ok(Some(tokens)) = load_xai_tokens(path) {
            push_secret(&tokens.access_token);
            push_secret(&tokens.refresh_token);
        }
    }

    for provider in ProviderKeyId::ALL {
        if let Some(val) = env_lookup(provider.env_var()) {
            push_secret(&val);
        }
    }

    for value in extra {
        push_secret(value);
    }

    secrets
}

/// [`ConfirmNotifier`] forwarding Tier 2 confirmation lifecycle events into the
/// Supervisor actor channel while synchronously updating the shared atomic
/// `awaiting_confirmation` flag before any channel hop so `audio_loop` never
/// races Thinking-phase barge-in against a newly registered confirmation.
struct SupervisorConfirmNotifier {
    supervisor_tx: SyncSender<SupervisorMsg>,
    awaiting_confirmation: Arc<AtomicBool>,
    active_confirmations: Arc<AtomicUsize>,
}

impl ConfirmNotifier for SupervisorConfirmNotifier {
    fn on_requested(&self, info: &PendingConfirmInfo) {
        self.active_confirmations.fetch_add(1, Ordering::AcqRel);
        self.awaiting_confirmation.store(true, Ordering::Release);
        let _ = self
            .supervisor_tx
            .send(SupervisorMsg::ToolConfirmRequested(info.clone()));
    }

    fn on_resolved(&self, call_id: &str, tool_name: &str, outcome: ConfirmOutcome) {
        let prev = self.active_confirmations.fetch_sub(1, Ordering::AcqRel);
        if prev <= 1 {
            self.awaiting_confirmation.store(false, Ordering::Release);
        }
        let _ = self.supervisor_tx.send(SupervisorMsg::ToolConfirmResolved {
            call_id: call_id.to_owned(),
            tool_name: tool_name.to_owned(),
            outcome,
        });
    }
}

/// RAII guard clearing the screen-capture UI flash indicator once `capture_screen` finishes.
struct ScreenCaptureFlashGuard<'a> {
    fired: &'a AtomicBool,
    supervisor_tx: &'a SyncSender<SupervisorMsg>,
}

impl Drop for ScreenCaptureFlashGuard<'_> {
    fn drop(&mut self) {
        if self.fired.load(Ordering::Acquire) {
            let _ = self
                .supervisor_tx
                .try_send(SupervisorMsg::ScreenCaptureIndicator {
                    active: false,
                    detail: None,
                });
        }
    }
}

struct RuntimeSnapshot {
    generation: u64,
    config: PersistedToolsConfig,
    registry: Arc<ToolRegistry>,
    mcp_clients: Vec<Arc<McpClient>>,
    mcp_handlers: Vec<Arc<dyn ToolHandler>>,
    mcp_discovered: bool,
}

/// Thread-safe guarded tool runtime shared across Supervisor, Worker, and S2S threads.
pub struct ToolsRuntime {
    is_awake: Arc<AtomicBool>,
    awaiting_confirmation: Arc<AtomicBool>,
    confirm_hub: Arc<ConfirmationHub>,
    session_taint: Arc<TurnTaint>,
    supervisor_tx: SyncSender<SupervisorMsg>,
    backends: ToolsBackends,
    state: RwLock<RuntimeSnapshot>,
}

impl fmt::Debug for ToolsRuntime {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ToolsRuntime")
            .field("is_awake", &self.is_awake())
            .field("enabled", &self.is_enabled())
            .field("has_pending_confirm", &self.confirm_hub.has_pending())
            .field("session_tainted", &self.session_taint.is_tainted())
            .finish_non_exhaustive()
    }
}

impl ToolsRuntime {
    /// Construct a new [`ToolsRuntime`] strictly in passive mode (zero MCP
    /// subprocesses spawned and zero network calls).
    #[must_use]
    pub fn new(
        config: PersistedToolsConfig,
        is_awake: Arc<AtomicBool>,
        supervisor_tx: SyncSender<SupervisorMsg>,
        backends: ToolsBackends,
    ) -> Self {
        let awaiting_confirmation = Arc::new(AtomicBool::new(false));
        let active_confirmations = Arc::new(AtomicUsize::new(0));
        let notifier = Arc::new(SupervisorConfirmNotifier {
            supervisor_tx: supervisor_tx.clone(),
            awaiting_confirmation: Arc::clone(&awaiting_confirmation),
            active_confirmations,
        });
        let confirm_hub = Arc::new(ConfirmationHub::with_notifier(notifier));
        let session_taint = Arc::new(TurnTaint::new());
        let registry = Arc::new(build_base_registry(&config, &backends));
        let mcp_clients = build_lazy_mcp_clients(&config);

        Self {
            is_awake,
            awaiting_confirmation,
            confirm_hub,
            session_taint,
            supervisor_tx,
            backends,
            state: RwLock::new(RuntimeSnapshot {
                generation: 1,
                config,
                registry,
                mcp_clients,
                mcp_handlers: Vec::new(),
                mcp_discovered: false,
            }),
        }
    }

    /// Return the shared atomic flag set synchronously whenever a Tier 2 tool
    /// confirmation is pending (read lock-free by `audio_loop` on every 10 ms frame).
    #[must_use]
    pub fn awaiting_confirmation_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.awaiting_confirmation)
    }

    /// Return a handle to the sticky awake-session [`TurnTaint`] tracker.
    #[must_use]
    pub fn session_taint(&self) -> Arc<TurnTaint> {
        Arc::clone(&self.session_taint)
    }

    /// Clear all sticky awake-session taint sources (call on `OpenSession`,
    /// `ReleaseActingResources` / `Sleep` / `Hibernate`, or backend switch).
    pub fn reset_session_taint(&self) {
        self.session_taint.reset();
    }

    /// Return whether the hard `Awake` gate currently permits tool dispatch.
    #[must_use]
    pub fn is_awake(&self) -> bool {
        self.is_awake.load(Ordering::Acquire)
    }

    /// Return whether tool execution is enabled by configuration.
    #[must_use]
    pub fn is_enabled(&self) -> bool {
        self.state
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .config
            .enabled
    }

    /// Return the configured maximum multi-step tool loop iterations (`1..=8`).
    #[must_use]
    pub fn max_tool_steps(&self) -> usize {
        self.state
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .config
            .max_tool_steps
    }

    /// Access the shared Tier 2 [`ConfirmationHub`].
    #[must_use]
    pub const fn confirmation_hub(&self) -> &Arc<ConfirmationHub> {
        &self.confirm_hub
    }

    /// Update tool policy, `run_shell`, and `capture_screen` configuration in-place
    /// WITHOUT tearing down live MCP client sessions or dropping discovered MCP tools.
    pub fn update_policy(&self, next_config: PersistedToolsConfig) {
        let mut guard = self.state.write().unwrap_or_else(PoisonError::into_inner);
        guard.config = next_config;
        guard.registry = Arc::new(build_registry_with_mcp(
            &guard.config,
            &self.backends,
            &guard.mcp_handlers,
        ));
    }

    /// Reconfigure built-in tools and lazy MCP clients after `SetToolsSettings`.
    ///
    /// Preserves live MCP sessions in-place whenever `mcp_servers` did not change.
    /// Never spawns MCP subprocesses here (connection remains strictly lazy
    /// while `Awake`) and shuts down replaced MCP clients outside the lock.
    pub fn reconfigure(&self, next_config: PersistedToolsConfig) {
        let old_clients = {
            let mut guard = self.state.write().unwrap_or_else(PoisonError::into_inner);
            if guard.config.mcp_servers == next_config.mcp_servers {
                guard.config = next_config;
                guard.registry = Arc::new(build_registry_with_mcp(
                    &guard.config,
                    &self.backends,
                    &guard.mcp_handlers,
                ));
                return;
            }
            let next_registry = Arc::new(build_base_registry(&next_config, &self.backends));
            let next_mcp_clients = build_lazy_mcp_clients(&next_config);
            guard.generation = guard.generation.wrapping_add(1);
            guard.config = next_config;
            guard.registry = next_registry;
            guard.mcp_handlers.clear();
            guard.mcp_discovered = false;
            std::mem::replace(&mut guard.mcp_clients, next_mcp_clients)
        };

        for client in old_clients {
            client.shutdown();
        }
    }

    /// Lazily connect enabled MCP servers and register their discovered tools.
    ///
    /// Strictly refuses to spawn or connect when `!self.is_awake()` or tools are disabled.
    pub fn ensure_mcp_connected(&self) {
        if !self.is_awake() {
            return;
        }

        let (generation, clients) = {
            let guard = self.state.read().unwrap_or_else(PoisonError::into_inner);
            if !guard.config.enabled || guard.mcp_discovered || guard.mcp_clients.is_empty() {
                return;
            }
            (guard.generation, guard.mcp_clients.clone())
        };

        let mut discovered = Vec::new();
        for client in &clients {
            if !self.is_awake() {
                for c in &clients {
                    c.shutdown();
                }
                return;
            }
            match client.list_tools() {
                Ok(tools) => {
                    tracing::info!(
                        server = client.server_id(),
                        tool_count = tools.len(),
                        "connected MCP server and discovered tools"
                    );
                    discovered.push((Arc::clone(client), tools));
                }
                Err(err) => {
                    tracing::warn!(
                        server = client.server_id(),
                        error = %err,
                        "failed to connect/discover tools from MCP server"
                    );
                }
            }
        }

        if !self.is_awake() {
            for c in &clients {
                c.shutdown();
            }
            return;
        }

        let mut guard = self.state.write().unwrap_or_else(PoisonError::into_inner);
        if guard.generation != generation || !self.is_awake() {
            drop(guard);
            for c in &clients {
                c.shutdown();
            }
            return;
        }

        let mut mcp_handlers: Vec<Arc<dyn ToolHandler>> = Vec::new();
        for (client, tools) in discovered {
            for info in tools {
                mcp_handlers.push(Arc::new(McpToolHandler::new(Arc::clone(&client), info)));
            }
        }
        let next_registry = build_registry_with_mcp(&guard.config, &self.backends, &mcp_handlers);
        guard.mcp_handlers = mcp_handlers;
        guard.registry = Arc::new(next_registry);
        guard.mcp_discovered = true;
    }

    /// Tear down every active MCP client/subprocess synchronously and strip MCP
    /// handlers from the registry.
    ///
    /// Called inside `Effect::ReleaseActingResources` (`Sleep` / `Hibernate`) and
    /// on daemon exit so zero MCP child processes ever survive outside `Awake`.
    pub fn shutdown_mcp_servers(&self) {
        let clients = {
            let mut guard = self.state.write().unwrap_or_else(PoisonError::into_inner);
            guard.generation = guard.generation.wrapping_add(1);
            guard.mcp_handlers.clear();
            if guard.mcp_discovered {
                guard.registry = Arc::new(build_base_registry(&guard.config, &self.backends));
                guard.mcp_discovered = false;
            }
            guard.mcp_clients.clone()
        };

        for client in clients {
            client.shutdown();
        }
    }

    /// Return model-visible [`ToolSpec`] definitions for currently enabled tools.
    ///
    /// Returns an empty list when `!self.is_awake()` or `!tools.enabled`.
    /// Omits `capture_screen` from advertised specs while `screen_capture_enabled` is `false`.
    #[must_use]
    pub fn tool_specs(&self) -> Vec<ToolSpec> {
        if !self.is_awake() {
            return Vec::new();
        }
        let guard = self.state.read().unwrap_or_else(PoisonError::into_inner);
        if !guard.config.enabled {
            return Vec::new();
        }
        let screen_enabled = guard.config.screen_capture_enabled;
        guard
            .registry
            .specs()
            .into_iter()
            .filter(|spec| screen_enabled || spec.name != "capture_screen")
            .collect()
    }

    /// Execute one guarded tool call using the sticky awake-session [`TurnTaint`],
    /// returning structured `Result<ToolOutput, ToolError>`.
    ///
    /// Never holds any internal lock across confirmation waits or tool execution.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::NotAwake`], [`ToolError::Disabled`],
    /// [`ToolError::ConfirmationDenied`], [`ToolError::ConfirmationTimedOut`],
    /// [`ToolError::Cancelled`], or handler errors.
    pub fn execute_checked(
        &self,
        call_id: &str,
        name: &str,
        arguments_json: &str,
        cancel: &CancelToken,
    ) -> Result<ToolOutput, ToolError> {
        self.execute_checked_with_taint(
            call_id,
            name,
            arguments_json,
            cancel,
            Some(self.session_taint()),
        )
    }

    /// Execute one guarded tool call with an explicit (or sticky session default)
    /// [`TurnTaint`] tracker, returning structured `Result<ToolOutput, ToolError>`.
    ///
    /// Never holds any internal lock across confirmation waits or tool execution.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::NotAwake`], [`ToolError::Disabled`],
    /// [`ToolError::ConfirmationDenied`], [`ToolError::ConfirmationTimedOut`],
    /// [`ToolError::Cancelled`], or handler errors.
    pub fn execute_checked_with_taint(
        &self,
        call_id: &str,
        name: &str,
        arguments_json: &str,
        cancel: &CancelToken,
        turn_taint: Option<Arc<TurnTaint>>,
    ) -> Result<ToolOutput, ToolError> {
        // Hard Awake Gate: fail closed immediately before touching anything.
        if !self.is_awake() {
            tracing::warn!(call_id, tool = name, "blocked tool dispatch outside Awake");
            return Err(ToolError::NotAwake);
        }

        let (registry, enabled, confirm_timeout) = {
            let guard = self.state.read().unwrap_or_else(PoisonError::into_inner);
            let timeout = self
                .backends
                .confirm_timeout_override
                .unwrap_or_else(|| Duration::from_secs(guard.config.confirm_timeout_secs));
            (Arc::clone(&guard.registry), guard.config.enabled, timeout)
        };

        if !enabled {
            return Err(ToolError::Disabled(
                "tools are disabled in configuration".to_owned(),
            ));
        }

        // Always attach a TurnTaint tracker (defaulting to the sticky awake-session tracker)
        // so TaintAwareYolo and taint-downgraded tools are enforced deterministically.
        let active_taint = turn_taint.unwrap_or_else(|| Arc::clone(&self.session_taint));
        let effective_tier = registry.get(name).map_or(ToolTier::ConfirmRequired, |h| {
            registry.policy().effective_tier_for_turn(
                name,
                h.spec().tier,
                active_taint.is_tainted(),
            )
        });

        let runtime_secrets = self.collect_runtime_secrets();
        let secret_refs: Vec<&str> = runtime_secrets.iter().map(String::as_str).collect();

        let (command_preview, args_detail) =
            format_tool_start_details(name, arguments_json, &secret_refs);
        let _ = self
            .supervisor_tx
            .send(SupervisorMsg::ToolExecutionStarted {
                call_id: call_id.to_owned(),
                tool_name: name.to_owned(),
                tier: tool_tier_to_wire(effective_tier),
                command_preview,
                args_detail,
            });

        let flash_fired = AtomicBool::new(false);
        let _flash_guard = ScreenCaptureFlashGuard {
            fired: &flash_fired,
            supervisor_tx: &self.supervisor_tx,
        };
        let flash_detail = format!("Capturing screen for {name}");
        let on_screen_capture = || {
            flash_fired.store(true, Ordering::Release);
            let _ = self
                .supervisor_tx
                .send(SupervisorMsg::ScreenCaptureIndicator {
                    active: true,
                    detail: Some(flash_detail.clone()),
                });
        };

        let is_awake = || self.is_awake.load(Ordering::Acquire);
        let is_cancelled = || cancel.is_cancelled();
        let ctx = ExecutionContext::new(&is_awake, &is_cancelled, &self.confirm_hub)
            .with_confirm_timeout(confirm_timeout)
            .with_screen_capture_hook(&on_screen_capture)
            .with_turn_taint(active_taint);

        let started = Instant::now();
        let result = registry.execute(call_id, name, arguments_json, &ctx);
        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

        let (ok, summary, output_detail, exit_code) = match &result {
            Ok(out) => (
                out.ok,
                softwake_tools::scrub_tool_text(&out.summary, &secret_refs),
                format_tool_output_detail(&out.content, &secret_refs),
                out.exit_code,
            ),
            Err(err) => {
                let err_text = err.to_string();
                let scrubbed_summary = softwake_tools::scrub_tool_text(&err_text, &secret_refs);
                (
                    false,
                    scrubbed_summary,
                    format_tool_output_detail(&err_text, &secret_refs),
                    None,
                )
            }
        };
        let _ = self
            .supervisor_tx
            .send(SupervisorMsg::ToolExecutionFinished {
                call_id: call_id.to_owned(),
                tool_name: name.to_owned(),
                ok,
                summary,
                output_detail,
                exit_code,
                duration_ms: Some(duration_ms),
            });

        result
    }

    fn collect_runtime_secrets(&self) -> Vec<String> {
        let keys_file = provider_keys_path();
        let xai_file = xai_auth_path();
        collect_runtime_secrets_from(
            Some(keys_file.as_path()),
            Some(xai_file.as_path()),
            &|name| std::env::var(name).ok(),
            &self.backends.extra_secrets,
        )
    }

    /// Execute one guarded tool call and convert errors into structured model-facing
    /// [`ToolOutput::failure`] payloads (never panicking or crashing the voice loop).
    #[must_use]
    pub fn execute_for_model(
        &self,
        call_id: &str,
        name: &str,
        arguments_json: &str,
        cancel: &CancelToken,
        turn_taint: Option<Arc<TurnTaint>>,
    ) -> ToolOutput {
        match self.execute_checked_with_taint(call_id, name, arguments_json, cancel, turn_taint) {
            Ok(output) => output,
            Err(err) => {
                let msg = err.to_string();
                ToolOutput::failure(msg.clone(), msg)
            }
        }
    }
}

/// [`ToolTurnDispatcher`] adapter allowing `LocalConversationEngine` to dispatch
/// local LLM tool calls through [`ToolsRuntime`].
#[derive(Debug, Clone)]
pub struct DaemonToolDispatcher {
    runtime: Arc<ToolsRuntime>,
}

impl DaemonToolDispatcher {
    /// Wrap a shared [`ToolsRuntime`] as a [`ToolTurnDispatcher`].
    #[must_use]
    pub const fn new(runtime: Arc<ToolsRuntime>) -> Self {
        Self { runtime }
    }
}

impl ToolTurnDispatcher for DaemonToolDispatcher {
    fn tool_definitions(&self) -> Vec<ToolDefinition> {
        if !self.runtime.is_awake() || !self.runtime.is_enabled() {
            return Vec::new();
        }
        self.runtime.ensure_mcp_connected();
        self.runtime
            .tool_specs()
            .iter()
            .map(ToolDefinition::from_tool_spec)
            .collect()
    }

    fn execute_tool(
        &self,
        call_id: &str,
        name: &str,
        arguments: &str,
        cancel: &CancelToken,
    ) -> ToolOutput {
        self.runtime.execute_for_model(
            call_id,
            name,
            arguments,
            cancel,
            Some(self.runtime.session_taint()),
        )
    }
}

fn vision_backend_config_from_persisted(cfg: &PersistedVisionConfig) -> VisionBackendConfig {
    let xai_cfg = XaiVisionConfig {
        model: cfg.xai_model.clone(),
        ..XaiVisionConfig::default()
    };
    let gemini_cfg = GeminiVisionConfig {
        model: cfg.gemini_model.clone(),
        ..GeminiVisionConfig::default()
    };

    let build_local = || {
        let endpoint = cfg
            .local_endpoint
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_LLM_URL);
        let model = cfg
            .local_model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("local-model");
        LocalVisionConfig::new(endpoint, model)
    };

    match cfg.provider.trim().to_ascii_lowercase().as_str() {
        "xai" => VisionBackendConfig::Xai(xai_cfg),
        "gemini" => VisionBackendConfig::Gemini(gemini_cfg),
        "local" => VisionBackendConfig::Local(build_local()),
        _ => {
            let local_opt = cfg
                .local_endpoint
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|ep| {
                    let model = cfg
                        .local_model
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("local-model");
                    LocalVisionConfig::new(ep, model)
                });
            VisionBackendConfig::Auto {
                xai: xai_cfg,
                gemini: gemini_cfg,
                local: local_opt,
            }
        }
    }
}

fn build_vision_analyzer(
    cfg: &PersistedVisionConfig,
    override_analyzer: Option<&Arc<dyn VisionAnalyzer>>,
) -> Arc<dyn VisionAnalyzer> {
    if let Some(custom) = override_analyzer {
        return Arc::clone(custom);
    }
    Arc::new(OpenAiVisionClient::new(
        vision_backend_config_from_persisted(cfg),
    ))
}

fn build_registry_with_mcp(
    cfg: &PersistedToolsConfig,
    backends: &ToolsBackends,
    mcp_handlers: &[Arc<dyn ToolHandler>],
) -> ToolRegistry {
    let mut registry = build_base_registry(cfg, backends);
    for handler in mcp_handlers {
        registry.register(Arc::clone(handler));
    }
    registry
}

fn build_base_registry(cfg: &PersistedToolsConfig, backends: &ToolsBackends) -> ToolRegistry {
    let mut registry = ToolRegistry::with_policy(cfg.to_tool_policy());

    if cfg.orca.enabled {
        let orca_cfg = OrcaBridgeConfig {
            enabled: true,
            binary: cfg.orca.binary.clone(),
            environment: cfg.orca.environment.clone(),
        };
        register_orca_tools(&mut registry, orca_cfg, Arc::clone(&backends.orca_runner));
    }

    register_clipboard_tools(&mut registry, Arc::clone(&backends.clipboard));

    let launcher_cfg = LauncherConfig {
        allowed_apps: cfg.allowed_apps.clone(),
        ..LauncherConfig::default()
    };
    register_launcher_tools(&mut registry, launcher_cfg, Arc::clone(&backends.launcher));

    let screen_cfg = ScreenCaptureConfig {
        screen_capture_enabled: cfg.screen_capture_enabled,
        tier: ToolTier::ConfirmRequired,
        max_dimension: cfg.vision.max_dimension,
        jpeg_quality: cfg.vision.jpeg_quality,
        ..ScreenCaptureConfig::default()
    };
    let analyzer = build_vision_analyzer(&cfg.vision, backends.vision_analyzer_override.as_ref());
    registry.register(Arc::new(CaptureScreenTool::new(
        screen_cfg,
        Arc::clone(&backends.screen_capturer),
        analyzer,
    )));

    register_shell_tool(
        &mut registry,
        ShellToolConfig {
            enabled: cfg.shell_enabled,
            timeout_secs: cfg.shell_timeout_secs,
        },
        Arc::clone(&backends.shell_runner),
    );

    for extra in &backends.extra_tools {
        registry.register(Arc::clone(extra));
    }

    registry
}

fn build_lazy_mcp_clients(cfg: &PersistedToolsConfig) -> Vec<Arc<McpClient>> {
    let mut clients = Vec::new();
    for server in &cfg.mcp_servers {
        if !server.enabled {
            continue;
        }
        match McpClient::from_config(server.clone()) {
            Ok(client) => clients.push(Arc::new(client)),
            Err(err) => {
                tracing::warn!(
                    server = %server.id,
                    error = %err,
                    "ignoring invalid MCP server configuration"
                );
            }
        }
    }
    clients
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc;

    use softwake_tools::{McpServerConfig, McpTransport, ToolError, ToolTier};
    use softwake_voice::CancelToken;

    use super::{ToolsBackends, ToolsRuntime};
    use crate::config::PersistedToolsConfig;

    #[test]
    fn mcp_servers_never_spawn_in_sleep_and_disabled_tools_refuse() {
        let (tx, _rx) = mpsc::sync_channel(32);
        let awake = Arc::new(AtomicBool::new(false));

        // Configure a bogus stdio command that would fail if ever spawned at boot or in Sleep.
        let cfg = PersistedToolsConfig {
            enabled: true,
            mcp_servers: vec![McpServerConfig {
                id: "never-in-sleep".to_owned(),
                enabled: true,
                transport: McpTransport::Stdio {
                    command: "/nonexistent/softwake-mcp-should-not-spawn".to_owned(),
                    args: vec![],
                    env: BTreeMap::new(),
                },
                default_tier: ToolTier::ConfirmRequired,
                tool_tiers: BTreeMap::new(),
            }],
            ..PersistedToolsConfig::default()
        };

        let rt = ToolsRuntime::new(
            cfg.clone(),
            Arc::clone(&awake),
            tx,
            ToolsBackends::default(),
        );
        assert!(!rt.is_awake());
        assert_eq!(rt.tool_specs(), Vec::new());

        // ensure_mcp_connected() MUST remain a strict no-op while Sleep.
        rt.ensure_mcp_connected();
        let cancel = CancelToken::new();
        assert_eq!(
            rt.execute_checked("c1", "clipboard_read", "{}", &cancel),
            Err(ToolError::NotAwake)
        );

        // Even while Awake, master tools.enabled = false refuses cleanly.
        awake.store(true, Ordering::Release);
        let mut disabled_cfg = cfg;
        disabled_cfg.enabled = false;
        rt.reconfigure(disabled_cfg);
        assert_eq!(rt.tool_specs(), Vec::new());
        assert!(matches!(
            rt.execute_checked("c2", "clipboard_read", "{}", &cancel),
            Err(ToolError::Disabled(_))
        ));

        rt.shutdown_mcp_servers();
    }

    #[test]
    fn update_policy_and_reconfigure_preserve_mcp_handlers_and_toggle_run_shell_spec() {
        use serde_json::json;
        use softwake_tools::{
            ExecutionContext, SHELL_TOOL_NAME, ToolHandler, ToolOutput, ToolPolicyOverride,
            ToolSpec,
        };

        struct FakeMcpTool;
        impl ToolHandler for FakeMcpTool {
            fn spec(&self) -> ToolSpec {
                ToolSpec {
                    name: "mcp__srv__ping".to_owned(),
                    description: "Fake discovered MCP tool".to_owned(),
                    parameters: json!({"type": "object"}),
                    tier: ToolTier::ConfirmRequired,
                }
            }

            fn validate_and_summarize(
                &self,
                _args: &serde_json::Value,
            ) -> Result<String, ToolError> {
                Ok("Ping MCP".to_owned())
            }

            fn execute(
                &self,
                _args: &serde_json::Value,
                _ctx: &ExecutionContext<'_>,
            ) -> Result<ToolOutput, ToolError> {
                Ok(ToolOutput::success("pong", "MCP pong"))
            }
        }

        let (tx, _rx) = mpsc::sync_channel(32);
        let awake = Arc::new(AtomicBool::new(true));
        let base_cfg = PersistedToolsConfig::default();
        let rt = ToolsRuntime::new(
            base_cfg.clone(),
            Arc::clone(&awake),
            tx,
            ToolsBackends::default(),
        );

        // Simulate a live discovered MCP handler already attached to the runtime.
        {
            let mut guard = rt.state.write().expect("write lock");
            guard.mcp_handlers.push(Arc::new(FakeMcpTool));
            guard.mcp_discovered = true;
            guard.registry = Arc::new(super::build_registry_with_mcp(
                &guard.config,
                &rt.backends,
                &guard.mcp_handlers,
            ));
        }

        // run_shell is omitted from specs by default, while discovered MCP tool is advertised.
        let specs_before = rt.tool_specs();
        assert!(!specs_before.iter().any(|s| s.name == SHELL_TOOL_NAME));
        assert!(specs_before.iter().any(|s| s.name == "mcp__srv__ping"));

        // update_policy enables run_shell and promotes mcp__srv__ping without wiping MCP discovery.
        let mut next_cfg = base_cfg.clone();
        next_cfg.shell_enabled = true;
        next_cfg
            .per_tool_overrides
            .insert("mcp__srv__ping".to_owned(), ToolPolicyOverride::ReadOnly);
        rt.update_policy(next_cfg.clone());

        {
            let guard = rt.state.read().expect("read lock");
            assert!(guard.mcp_discovered);
            assert_eq!(guard.mcp_handlers.len(), 1);
            assert_eq!(guard.generation, 1);
        }
        let specs_after = rt.tool_specs();
        assert!(specs_after.iter().any(|s| s.name == SHELL_TOOL_NAME));
        let mcp_spec = specs_after
            .iter()
            .find(|s| s.name == "mcp__srv__ping")
            .expect("mcp tool retained after update_policy");
        assert_eq!(mcp_spec.tier, ToolTier::ReadOnly);

        // reconfigure with identical mcp_servers ALSO preserves discovered MCP handlers in-place.
        next_cfg.confirm_timeout_secs = 40;
        rt.reconfigure(next_cfg);
        {
            let guard = rt.state.read().expect("read lock");
            assert!(guard.mcp_discovered);
            assert_eq!(guard.mcp_handlers.len(), 1);
            assert_eq!(guard.generation, 1);
        }
        assert!(rt.tool_specs().iter().any(|s| s.name == "mcp__srv__ping"));
    }

    #[test]
    fn vision_backend_config_wires_xai_gemini_local_and_auto() {
        use softwake_voice::VisionBackendConfig;

        use super::vision_backend_config_from_persisted;
        use crate::config::PersistedVisionConfig;

        let gemini_cfg = PersistedVisionConfig {
            provider: "gemini".to_owned(),
            gemini_model: "gemini-4-neon".to_owned(),
            ..PersistedVisionConfig::default()
        };
        match vision_backend_config_from_persisted(&gemini_cfg) {
            VisionBackendConfig::Gemini(g) => assert_eq!(g.model, "gemini-4-neon"),
            other => panic!("expected Gemini backend, got {other:?}"),
        }

        let xai_cfg = PersistedVisionConfig {
            provider: "xai".to_owned(),
            xai_model: "grok-2-vision-1212".to_owned(),
            ..PersistedVisionConfig::default()
        };
        match vision_backend_config_from_persisted(&xai_cfg) {
            VisionBackendConfig::Xai(x) => assert_eq!(x.model, "grok-2-vision-1212"),
            other => panic!("expected Xai backend, got {other:?}"),
        }

        let local_cfg = PersistedVisionConfig {
            provider: "local".to_owned(),
            local_endpoint: Some("http://127.0.0.1:8088".to_owned()),
            local_model: Some("qwen2.5-vl".to_owned()),
            ..PersistedVisionConfig::default()
        };
        match vision_backend_config_from_persisted(&local_cfg) {
            VisionBackendConfig::Local(l) => assert_eq!(l.model, "qwen2.5-vl"),
            other => panic!("expected Local backend, got {other:?}"),
        }

        let auto_cfg = PersistedVisionConfig {
            provider: "auto".to_owned(),
            xai_model: "grok-2-vision-1212".to_owned(),
            gemini_model: "gemini-2.5-flash".to_owned(),
            local_endpoint: Some("http://127.0.0.1:8088".to_owned()),
            local_model: Some("qwen2.5-vl".to_owned()),
            ..PersistedVisionConfig::default()
        };
        match vision_backend_config_from_persisted(&auto_cfg) {
            VisionBackendConfig::Auto { xai, gemini, local } => {
                assert_eq!(xai.model, "grok-2-vision-1212");
                assert_eq!(gemini.model, "gemini-2.5-flash");
                assert_eq!(local.expect("local").model, "qwen2.5-vl");
            }
            other => panic!("expected Auto backend, got {other:?}"),
        }
    }

    #[test]
    fn run_shell_emits_scrubbed_preview_args_output_exit_code_and_duration() {
        use std::sync::mpsc;
        use std::time::Duration;

        use softwake_tools::{ShellCommandOutput, ShellMode, ShellRunner};

        use crate::supervisor::SupervisorMsg;

        struct FakeShellRunner;
        impl ShellRunner for FakeShellRunner {
            fn run(
                &self,
                _command: &str,
                _cwd: Option<&std::path::Path>,
                _timeout: Duration,
                _is_awake: &dyn Fn() -> bool,
                _is_cancelled: &dyn Fn() -> bool,
            ) -> Result<ShellCommandOutput, ToolError> {
                Ok(ShellCommandOutput {
                    exit_code: 7,
                    stdout: "ok token=sk-live-secret-12345678\n".to_owned(),
                    stderr: "err Authorization: Bearer supersecrettoken\n".to_owned(),
                    stdout_truncated: false,
                    stderr_truncated: false,
                })
            }
        }

        let (tx, rx) = mpsc::sync_channel(16);
        let cfg = PersistedToolsConfig {
            enabled: true,
            shell_enabled: true,
            shell_mode: ShellMode::FullYolo,
            ..PersistedToolsConfig::default()
        };
        let backends = ToolsBackends {
            shell_runner: Arc::new(FakeShellRunner),
            ..ToolsBackends::default()
        };
        let is_awake = Arc::new(AtomicBool::new(true));
        let rt = ToolsRuntime::new(cfg, is_awake, tx, backends);

        let out = rt
            .execute_checked_with_taint(
                "call-sh-1",
                "run_shell",
                r#"{"command":"OPENAI_API_KEY=sk-proj-secret-99999999 echo test","cwd":"/tmp"}"#,
                &CancelToken::new(),
                None,
            )
            .expect("shell execution returns ToolOutput");
        assert!(!out.ok);
        assert_eq!(out.exit_code, Some(7));

        let msgs: Vec<_> = rx.try_iter().collect();
        let started = msgs
            .iter()
            .find(|m| matches!(m, SupervisorMsg::ToolExecutionStarted { .. }))
            .expect("ToolExecutionStarted");
        match started {
            SupervisorMsg::ToolExecutionStarted {
                call_id,
                tool_name,
                command_preview,
                args_detail,
                ..
            } => {
                assert_eq!(call_id, "call-sh-1");
                assert_eq!(tool_name, "run_shell");
                let prev = command_preview.as_deref().expect("preview");
                assert!(!prev.contains("sk-proj-secret-99999999"), "{prev}");
                assert!(prev.contains("[REDACTED]"), "{prev}");
                let detail = args_detail.as_deref().expect("args_detail");
                assert!(!detail.contains("sk-proj-secret-99999999"), "{detail}");
                assert!(detail.contains("(cwd: /tmp)"), "{detail}");
            }
            _ => unreachable!(),
        }

        let finished = msgs
            .iter()
            .find(|m| matches!(m, SupervisorMsg::ToolExecutionFinished { .. }))
            .expect("ToolExecutionFinished");
        match finished {
            SupervisorMsg::ToolExecutionFinished {
                call_id,
                tool_name,
                ok,
                output_detail,
                exit_code,
                duration_ms,
                ..
            } => {
                assert_eq!(call_id, "call-sh-1");
                assert_eq!(tool_name, "run_shell");
                assert!(!ok);
                assert_eq!(*exit_code, Some(7));
                assert!(duration_ms.is_some());
                let detail = output_detail.as_deref().expect("output_detail");
                assert!(!detail.contains("sk-live-secret-12345678"), "{detail}");
                assert!(!detail.contains("supersecrettoken"), "{detail}");
                assert!(detail.contains("[REDACTED]"), "{detail}");
            }
            _ => unreachable!(),
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn runtime_secrets_scrubbed_across_preview_args_output_and_summary_including_open_url() {
        use std::fs;
        use std::sync::mpsc;
        use std::time::Duration;

        use softwake_tools::{LauncherBackend, MediaAction, ShellMode, ShellRunner};
        use softwake_voice::{OAuthTokenSet, ProviderKeyId, save_xai_tokens, set_key};

        use crate::supervisor::SupervisorMsg;

        struct OkLauncher;
        impl LauncherBackend for OkLauncher {
            fn open_url(&self, _url: &str) -> Result<(), ToolError> {
                Ok(())
            }
            fn launch_app(&self, _binary: &str, _args: &[String]) -> Result<(), ToolError> {
                Ok(())
            }
            fn media_control(&self, _action: MediaAction) -> Result<String, ToolError> {
                Ok("ok".to_owned())
            }
        }
        struct EchoShell;
        impl ShellRunner for EchoShell {
            fn run(
                &self,
                command: &str,
                _cwd: Option<&std::path::Path>,
                _timeout: Duration,
                _is_awake: &dyn Fn() -> bool,
                _is_cancelled: &dyn Fn() -> bool,
            ) -> Result<softwake_tools::ShellCommandOutput, ToolError> {
                Ok(softwake_tools::ShellCommandOutput {
                    exit_code: 0,
                    stdout: format!("out={command}\n"),
                    stderr: String::new(),
                    stdout_truncated: false,
                    stderr_truncated: false,
                })
            }
        }

        // 1. collect_runtime_secrets_from gathers keys from provider-keys.json, xai-auth.json,
        //    env vars across ProviderKeyId::ALL, and extra, ignoring < 6 char values & deduplicating.
        let tmp_dir = std::env::temp_dir().join(format!(
            "softwake-tools-runtime-secrets-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&tmp_dir);
        fs::create_dir_all(&tmp_dir).expect("mkdir");
        let keys_file = tmp_dir.join("provider-keys.json");
        let xai_file = tmp_dir.join("xai-auth.json");

        let deepgram_hex = "0123456789abcdef0123456789abcdef01234567";
        let eleven_key = "sk_elevenlabs_secret_987654321";
        let xai_bearer = "xai_oauth_bearer_tok_555666777";
        let env_secret = "custom_env_key_abc123456";
        set_key(&keys_file, ProviderKeyId::Deepgram, deepgram_hex).expect("save deepgram");
        set_key(&keys_file, ProviderKeyId::ElevenLabs, eleven_key).expect("save eleven");
        save_xai_tokens(
            &xai_file,
            &OAuthTokenSet {
                access_token: xai_bearer.to_owned(),
                refresh_token: "xai_refresh_tok_888999000".to_owned(),
                expires_at_ms: 9_999_999_999_999,
                token_type: "Bearer".to_owned(),
            },
        )
        .expect("save xai");

        let collected = super::collect_runtime_secrets_from(
            Some(keys_file.as_path()),
            Some(xai_file.as_path()),
            &|var| {
                if var == "GROQ_API_KEY" {
                    Some(env_secret.to_owned())
                } else if var == "OPENAI_API_KEY" {
                    Some("short".to_owned())
                } else {
                    None
                }
            },
            &[deepgram_hex.to_owned(), "extra_custom_secret_42".to_owned()],
        );
        assert!(collected.contains(&deepgram_hex.to_owned()));
        assert!(collected.contains(&eleven_key.to_owned()));
        assert!(collected.contains(&xai_bearer.to_owned()));
        assert!(collected.contains(&"xai_refresh_tok_888999000".to_owned()));
        assert!(collected.contains(&env_secret.to_owned()));
        assert!(collected.contains(&"extra_custom_secret_42".to_owned()));
        assert!(!collected.contains(&"short".to_owned()));
        assert_eq!(
            collected
                .iter()
                .filter(|s| s.as_str() == deepgram_hex)
                .count(),
            1,
            "duplicates must be removed"
        );
        let _ = fs::remove_dir_all(&tmp_dir);

        // 2. Runtime extra_secrets are redacted across command_preview, args_detail,
        //    output_detail, AND Ok(out).summary (including open_url query-string URLs).
        let (tx, rx) = mpsc::sync_channel(32);
        let cfg = PersistedToolsConfig {
            enabled: true,
            allow_all_standard_tools: true,
            shell_enabled: true,
            shell_mode: ShellMode::FullYolo,
            ..PersistedToolsConfig::default()
        };
        let backends = ToolsBackends {
            launcher: Arc::new(OkLauncher),
            shell_runner: Arc::new(EchoShell),
            extra_secrets: vec![deepgram_hex.to_owned(), eleven_key.to_owned()],
            ..ToolsBackends::default()
        };
        assert!(!format!("{backends:?}").contains(deepgram_hex));
        let rt = ToolsRuntime::new(cfg, Arc::new(AtomicBool::new(true)), tx, backends);

        // Test open_url with Deepgram hex key in query string (must scrub preview, args, output, AND summary!).
        let url_args = format!(r#"{{"url":"https://api.example.com/hook?k={deepgram_hex}"}}"#);
        rt.execute_checked_with_taint(
            "call-url-1",
            "open_url",
            &url_args,
            &CancelToken::new(),
            None,
        )
        .expect("open_url ok");

        // Test run_shell echoing an ElevenLabs key (must scrub preview, args, output).
        let sh_args = format!(r#"{{"command":"echo {eleven_key}"}}"#);
        rt.execute_checked_with_taint(
            "call-sh-2",
            "run_shell",
            &sh_args,
            &CancelToken::new(),
            None,
        )
        .expect("run_shell ok");

        let msgs: Vec<_> = rx.try_iter().collect();
        for msg in &msgs {
            match msg {
                SupervisorMsg::ToolExecutionStarted {
                    command_preview,
                    args_detail,
                    ..
                } => {
                    for text in [command_preview.as_deref(), args_detail.as_deref()]
                        .into_iter()
                        .flatten()
                    {
                        assert!(!text.contains(deepgram_hex), "leaked deepgram: {text}");
                        assert!(!text.contains(eleven_key), "leaked eleven: {text}");
                        assert!(text.contains("[REDACTED]"), "expected redacted: {text}");
                    }
                }
                SupervisorMsg::ToolExecutionFinished {
                    summary,
                    output_detail,
                    ..
                } => {
                    assert!(!summary.contains(deepgram_hex), "summary leaked: {summary}");
                    assert!(!summary.contains(eleven_key), "summary leaked: {summary}");
                    if let Some(out) = output_detail.as_deref() {
                        assert!(!out.contains(deepgram_hex), "output leaked: {out}");
                        assert!(!out.contains(eleven_key), "output leaked: {out}");
                    }
                }
                _ => {}
            }
        }
    }
}
