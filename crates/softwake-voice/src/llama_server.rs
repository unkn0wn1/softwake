//! Cross-platform lifecycle manager for an external `llama-server` (`llama.cpp`)
//! binary supporting Vulkan (Intel Arc / cross-vendor GPUs), Metal (macOS), and
//! CPU fallback, plus external OpenAI-compatible endpoints (Ollama, `OpenVINO`, etc.).
//!
//! Uses pure cross-platform Rust `std::process::Child` (`child.kill()` +
//! `child.wait()`) with zero platform-specific `kill -KILL` calls and zero `unsafe`.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::llm::{
    ChatMessage, LlmBackend, LlmStepOutput, LocalLlmClient, LocalLlmConfig, ToolDefinition,
    normalize_chat_completions_url,
};
use crate::traits::{CancelToken, VoiceError};

const STDERR_TAIL_LINES: usize = 20;

/// Hardware acceleration profile for a managed `llama-server` process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GpuBackend {
    /// Choose Metal on macOS and Vulkan on Linux/Windows (`-ngl <gpu_layers>`).
    Auto,
    /// Official `ggml-org/llama.cpp` Vulkan build (Intel Arc laptops, AMD, NVIDIA).
    Vulkan,
    /// Apple Silicon Metal acceleration.
    Metal,
    /// Pure CPU execution (`-ngl 0`).
    Cpu,
}

impl GpuBackend {
    /// Resolve [`Self::Auto`] to the platform default (`Metal` on macOS, `Vulkan` elsewhere).
    #[must_use]
    pub const fn resolved(self) -> Self {
        match self {
            Self::Auto => {
                if cfg!(target_os = "macos") {
                    Self::Metal
                } else {
                    Self::Vulkan
                }
            }
            other => other,
        }
    }

    /// Whether this backend offloads transformer layers onto a GPU.
    #[must_use]
    pub const fn uses_gpu(self) -> bool {
        !matches!(self.resolved(), Self::Cpu)
    }
}

/// Configuration for a Softwake-managed `llama-server` child process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LlamaServerConfig {
    /// Executable path or command name on `PATH` (default `"llama-server"`).
    pub binary_path: PathBuf,
    /// Path to the local `.gguf` weights file.
    pub model_path: PathBuf,
    /// Local loopback bind address (default `"127.0.0.1"`).
    pub host: String,
    /// Local loopback TCP port (default `8080`).
    pub port: u16,
    /// Context window length passed via `--ctx-size` (default `4096`).
    pub ctx_size: u32,
    /// Number of parallel server slots passed via `--parallel` (default `1` for
    /// single-user voice to minimize unified-memory KV cache allocation).
    pub parallel: u32,
    /// Flash attention mode passed via `--flash-attn` (default `Some("auto")`; `None` omits flag).
    pub flash_attn: Option<String>,
    /// Optional KV cache quantization type passed via `-ctk <type> -ctv <type>` (e.g. `"q8_0"`).
    pub kv_cache_type: Option<String>,
    /// Optional explicit backend device passed via `--device` (e.g. `"Vulkan0"`).
    /// Defaults to `None` so Vulkan auto-selects across naming differences (`Vulkan` vs `Vulkan0`).
    pub device: Option<String>,
    /// GPU acceleration mode (`Auto`, `Vulkan`, `Metal`, or `Cpu`).
    pub gpu_backend: GpuBackend,
    /// Number of GPU layers passed via `-ngl` when GPU-accelerated (default `99`).
    pub gpu_layers: u32,
    /// Optional CPU thread count passed via `-t`.
    pub threads: Option<u32>,
    /// Enable Jinja chat templates via `--jinja` (default `true`, required by modern
    /// `llama-server` for `OpenAI` `tools` / `delta.tool_calls` support).
    pub jinja: bool,
    /// Maximum time to wait for `/health` to return HTTP 200 (default `90 s` to
    /// accommodate cold Intel Arc Vulkan shader compilation and GGUF loading).
    pub startup_timeout: Duration,
    /// Poll interval while waiting for `/health` (default `100 ms`).
    pub health_poll_interval: Duration,
    /// Extra verbatim CLI flags appended after standard arguments.
    pub extra_args: Vec<String>,
}

impl LlamaServerConfig {
    /// Build a sensible consumer default for `model_path` on `127.0.0.1:8080`.
    #[must_use]
    pub fn new(model_path: impl Into<PathBuf>) -> Self {
        Self {
            binary_path: PathBuf::from("llama-server"),
            model_path: model_path.into(),
            host: "127.0.0.1".to_owned(),
            port: 8080,
            ctx_size: 4096,
            parallel: 1,
            flash_attn: Some("auto".to_owned()),
            kv_cache_type: None,
            device: None,
            gpu_backend: GpuBackend::Auto,
            gpu_layers: 99,
            threads: None,
            jinja: true,
            startup_timeout: Duration::from_secs(90),
            health_poll_interval: Duration::from_millis(100),
            extra_args: Vec::new(),
        }
    }

    /// Construct the deterministic CLI argument vector for `llama-server`.
    #[must_use]
    pub fn build_args(&self) -> Vec<String> {
        let ngl = if self.gpu_backend.uses_gpu() {
            self.gpu_layers
        } else {
            0
        };

        let mut args = vec![
            "--host".to_owned(),
            self.host.clone(),
            "--port".to_owned(),
            self.port.to_string(),
            "--model".to_owned(),
            self.model_path.to_string_lossy().into_owned(),
            "--ctx-size".to_owned(),
            self.ctx_size.to_string(),
            "--parallel".to_owned(),
            self.parallel.max(1).to_string(),
            "-ngl".to_owned(),
            ngl.to_string(),
        ];

        if let Some(ref fa) = self.flash_attn {
            let trimmed = fa.trim();
            if !trimmed.is_empty() {
                args.push("--flash-attn".to_owned());
                args.push(trimmed.to_owned());
            }
        }

        if let Some(ref kv) = self.kv_cache_type {
            let trimmed = kv.trim();
            if !trimmed.is_empty() {
                args.push("-ctk".to_owned());
                args.push(trimmed.to_owned());
                args.push("-ctv".to_owned());
                args.push(trimmed.to_owned());
            }
        }

        if let Some(ref dev) = self.device {
            let trimmed = dev.trim();
            if !trimmed.is_empty() {
                args.push("--device".to_owned());
                args.push(trimmed.to_owned());
            }
        }

        if let Some(threads) = self.threads {
            args.push("-t".to_owned());
            args.push(threads.max(1).to_string());
        }

        if self.jinja {
            args.push("--jinja".to_owned());
        }

        args.extend(self.extra_args.iter().cloned());
        args
    }

    /// Base loopback URL (`http://<host>:<port>`).
    #[must_use]
    pub fn base_url(&self) -> String {
        format!("http://{}:{}", self.host, self.port)
    }

    /// Health check URL (`http://<host>:<port>/health`).
    #[must_use]
    pub fn health_url(&self) -> String {
        format!("{}/health", self.base_url())
    }

    /// OpenAI-compatible chat completions URL (`http://<host>:<port>/v1/chat/completions`).
    #[must_use]
    pub fn chat_completions_url(&self) -> String {
        format!("{}/v1/chat/completions", self.base_url())
    }
}

/// Whether Softwake manages a local `llama-server` child or connects to an existing server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LlamaServerMode {
    /// Spawn and tear down a local `llama-server` process on demand.
    Managed(LlamaServerConfig),
    /// Use an already-running OpenAI-compatible endpoint (Ollama, `OpenVINO`, existing `llama-server`).
    ExternalEndpoint(String),
}

/// Manages a local `llama-server` child process (or delegates to an external endpoint).
///
/// Guarantees clean cross-platform termination on both [`Self::shutdown`] and [`Drop`].
#[derive(Debug)]
pub struct LlamaServerManager {
    mode: LlamaServerMode,
    child: Option<Child>,
    stderr_tail: Option<Arc<Mutex<VecDeque<String>>>>,
    stderr_thread: Option<JoinHandle<()>>,
}

impl LlamaServerManager {
    /// Create a manager in either managed or external-endpoint mode.
    #[must_use]
    pub const fn new(mode: LlamaServerMode) -> Self {
        Self {
            mode,
            child: None,
            stderr_tail: None,
            stderr_thread: None,
        }
    }

    /// Create a manager that owns a local `llama-server` child process.
    #[must_use]
    pub const fn managed(config: LlamaServerConfig) -> Self {
        Self::new(LlamaServerMode::Managed(config))
    }

    /// Create a manager targeting an existing OpenAI-compatible URL without spawning a child.
    #[must_use]
    pub fn external(url: impl Into<String>) -> Self {
        Self::new(LlamaServerMode::ExternalEndpoint(url.into()))
    }

    /// Current operating mode.
    #[must_use]
    pub const fn mode(&self) -> &LlamaServerMode {
        &self.mode
    }

    /// Target `/v1/chat/completions` URL for this manager.
    #[must_use]
    pub fn chat_completions_url(&self) -> String {
        match &self.mode {
            LlamaServerMode::Managed(cfg) => cfg.chat_completions_url(),
            LlamaServerMode::ExternalEndpoint(url) => normalize_chat_completions_url(url),
        }
    }

    /// Return `true` when a managed child process is currently alive.
    pub fn is_running(&mut self) -> bool {
        let Some(child) = self.child.as_mut() else {
            return false;
        };
        if let Ok(None) = child.try_wait() {
            true
        } else {
            self.child = None;
            false
        }
    }

    /// Ensure the LLM endpoint is ready and return its `/v1/chat/completions` URL.
    ///
    /// In [`LlamaServerMode::ExternalEndpoint`], this returns immediately with
    /// zero child-process management. In [`LlamaServerMode::Managed`], it spawns
    /// `llama-server` if not already running and polls `/health` until HTTP 200
    /// or `startup_timeout`.
    ///
    /// # Errors
    ///
    /// Returns [`VoiceError::ModelMissing`] if the GGUF file is missing, or
    /// [`VoiceError::Server`] if spawning fails, the child exits early, or
    /// `/health` times out.
    pub fn ensure_started(&mut self) -> Result<String, VoiceError> {
        let cfg = match &self.mode {
            LlamaServerMode::ExternalEndpoint(url) => {
                return Ok(normalize_chat_completions_url(url));
            }
            LlamaServerMode::Managed(cfg) => cfg.clone(),
        };

        if self.is_running() {
            return Ok(cfg.chat_completions_url());
        }

        if !cfg.model_path.is_file() {
            return Err(VoiceError::ModelMissing {
                path: cfg.model_path,
                detail: "GGUF model file for llama-server not found".to_owned(),
            });
        }

        let args = cfg.build_args();
        let start = Instant::now();
        tracing::info!(
            binary = %cfg.binary_path.display(),
            model = %cfg.model_path.display(),
            backend = ?cfg.gpu_backend.resolved(),
            device = cfg.device.as_deref().unwrap_or("auto"),
            ctx_size = cfg.ctx_size,
            parallel = cfg.parallel.max(1),
            port = cfg.port,
            "starting managed llama-server"
        );

        let mut child = Command::new(&cfg.binary_path)
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|err| {
                VoiceError::Server(format!(
                    "failed to spawn {}: {err}",
                    cfg.binary_path.display()
                ))
            })?;

        let tail = Arc::new(Mutex::new(VecDeque::with_capacity(STDERR_TAIL_LINES)));
        let stderr_thread = child.stderr.take().and_then(|stderr| {
            let tail_ref = Arc::clone(&tail);
            thread::Builder::new()
                .name("softwaked-llama-stderr".to_owned())
                .spawn(move || {
                    let reader = BufReader::new(stderr);
                    for line in reader.lines().map_while(Result::ok) {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        tracing::debug!(target: "llama_server", "{trimmed}");
                        let mut guard = tail_ref.lock().unwrap_or_else(PoisonError::into_inner);
                        if guard.len() >= STDERR_TAIL_LINES {
                            guard.pop_front();
                        }
                        guard.push_back(trimmed.to_owned());
                    }
                })
                .ok()
        });

        self.child = Some(child);
        self.stderr_tail = Some(tail);
        self.stderr_thread = stderr_thread;

        if let Err(err) = self.wait_until_healthy(&cfg) {
            self.stop();
            return Err(err);
        }

        tracing::info!(
            startup_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX),
            port = cfg.port,
            "managed llama-server ready"
        );

        Ok(cfg.chat_completions_url())
    }

    /// Stop the managed `llama-server` child cleanly (`child.kill()` + `child.wait()`).
    ///
    /// Safe to call multiple times or in external-endpoint mode.
    pub fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            tracing::info!(pid = child.id(), "stopping managed llama-server");
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(thread) = self.stderr_thread.take() {
            let _ = thread.join();
        }
        self.stderr_tail = None;
    }

    /// Alias for [`Self::stop`] called during synchronous `Sleep` teardown.
    pub fn shutdown(&mut self) {
        self.stop();
    }

    fn format_stderr_tail(&self) -> String {
        let Some(ref tail) = self.stderr_tail else {
            return String::new();
        };
        let guard = tail.lock().unwrap_or_else(PoisonError::into_inner);
        if guard.is_empty() {
            return String::new();
        }
        let joined: Vec<&str> = guard.iter().map(String::as_str).collect();
        format!("; stderr tail:\n{}", joined.join("\n"))
    }

    fn wait_until_healthy(&mut self, cfg: &LlamaServerConfig) -> Result<(), VoiceError> {
        let health_url = cfg.health_url();
        let deadline = Instant::now() + cfg.startup_timeout;
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_millis(500))
            .timeout_read(Duration::from_millis(500))
            .build();

        loop {
            if let Some(child) = self.child.as_mut() {
                if let Ok(Some(status)) = child.try_wait() {
                    self.child = None;
                    if let Some(thread) = self.stderr_thread.take() {
                        let _ = thread.join();
                    }
                    let tail = self.format_stderr_tail();
                    return Err(VoiceError::Server(format!(
                        "llama-server exited prematurely during startup with status {status}{tail}"
                    )));
                }
            }

            if probe_health_once(&agent, &health_url) {
                return Ok(());
            }

            if Instant::now() >= deadline {
                let tail = self.format_stderr_tail();
                return Err(VoiceError::Server(format!(
                    "timed out after {:?} waiting for llama-server health at {health_url}{tail}",
                    cfg.startup_timeout
                )));
            }

            std::thread::sleep(cfg.health_poll_interval);
        }
    }
}

impl Drop for LlamaServerManager {
    fn drop(&mut self) {
        self.stop();
    }
}

fn probe_health_once(agent: &ureq::Agent, health_url: &str) -> bool {
    match agent.get(health_url).call() {
        Ok(resp) => resp.status() == 200,
        Err(_) => false,
    }
}

/// [`LlmBackend`] combining [`LlamaServerManager`] and [`LocalLlmClient`].
///
/// Lazily ensures the managed `llama-server` is started on the first awake turn,
/// streams completions over loopback HTTP SSE, and optionally stops the child
/// on [`LlmBackend::shutdown`] for zero idle VRAM/RAM during `Sleep`.
#[derive(Debug)]
pub struct ManagedLlmBackend {
    manager: LlamaServerManager,
    client: LocalLlmClient,
    stop_on_shutdown: bool,
}

impl ManagedLlmBackend {
    /// Create a backend pairing `manager` with `client_config`.
    ///
    /// Set `stop_on_shutdown = true` to tear down managed `llama-server` on
    /// `Sleep` / `ReleaseActingResources` for zero idle VRAM/RAM.
    #[must_use]
    pub fn new(
        manager: LlamaServerManager,
        mut client_config: LocalLlmConfig,
        stop_on_shutdown: bool,
    ) -> Self {
        client_config.endpoint = manager.chat_completions_url();
        let client = LocalLlmClient::new(client_config);
        Self {
            manager,
            client,
            stop_on_shutdown,
        }
    }

    /// Borrow the underlying server manager.
    #[must_use]
    pub const fn manager(&self) -> &LlamaServerManager {
        &self.manager
    }

    /// Mutably borrow the underlying server manager.
    pub const fn manager_mut(&mut self) -> &mut LlamaServerManager {
        &mut self.manager
    }
}

impl LlmBackend for ManagedLlmBackend {
    fn stream_chat(
        &mut self,
        messages: &[ChatMessage],
        cancel: &CancelToken,
        on_delta: &mut dyn FnMut(&str),
    ) -> Result<String, VoiceError> {
        cancel.check()?;
        let endpoint = self.manager.ensure_started()?;
        self.client.set_endpoint(endpoint);
        self.client.stream_chat(messages, cancel, on_delta)
    }

    fn stream_chat_with_tools(
        &mut self,
        messages: &[ChatMessage],
        tools: &[ToolDefinition],
        cancel: &CancelToken,
        on_delta: &mut dyn FnMut(&str),
    ) -> Result<LlmStepOutput, VoiceError> {
        cancel.check()?;
        let endpoint = self.manager.ensure_started()?;
        self.client.set_endpoint(endpoint);
        self.client
            .stream_chat_with_tools(messages, tools, cancel, on_delta)
    }

    fn stream_chat_with_tool_choice(
        &mut self,
        messages: &[ChatMessage],
        tools: &[ToolDefinition],
        tool_choice: crate::llm::ToolChoice,
        cancel: &CancelToken,
        on_delta: &mut dyn FnMut(&str),
    ) -> Result<LlmStepOutput, VoiceError> {
        cancel.check()?;
        let endpoint = self.manager.ensure_started()?;
        self.client.set_endpoint(endpoint);
        self.client
            .stream_chat_with_tool_choice(messages, tools, tool_choice, cancel, on_delta)
    }

    fn shutdown(&mut self) {
        if self.stop_on_shutdown {
            self.manager.shutdown();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::path::PathBuf;
    use std::thread;
    use std::time::Duration;

    use super::{GpuBackend, LlamaServerConfig, LlamaServerManager, probe_health_once};

    #[test]
    fn cli_args_match_vulkan_metal_and_cpu_modes() {
        let model = PathBuf::from("/models/Qwen2.5-3B-Instruct-Q4_K_M.gguf");

        let mut vulkan_cfg = LlamaServerConfig::new(&model);
        assert_eq!(vulkan_cfg.startup_timeout, Duration::from_secs(90));
        vulkan_cfg.port = 8091;
        vulkan_cfg.gpu_backend = GpuBackend::Vulkan;
        let vulkan_args = vulkan_cfg.build_args();
        assert_eq!(
            vulkan_args,
            vec![
                "--host",
                "127.0.0.1",
                "--port",
                "8091",
                "--model",
                "/models/Qwen2.5-3B-Instruct-Q4_K_M.gguf",
                "--ctx-size",
                "4096",
                "--parallel",
                "1",
                "-ngl",
                "99",
                "--flash-attn",
                "auto",
                "--jinja",
            ]
        );

        let mut tuned_cfg = LlamaServerConfig::new(&model);
        tuned_cfg.gpu_backend = GpuBackend::Vulkan;
        tuned_cfg.kv_cache_type = Some("q8_0".to_owned());
        tuned_cfg.device = Some("Vulkan0".to_owned());
        let tuned_args = tuned_cfg.build_args();
        assert!(tuned_args.windows(2).any(|w| w == ["--parallel", "1"]));
        assert!(tuned_args.windows(2).any(|w| w == ["--flash-attn", "auto"]));
        assert!(tuned_args.windows(2).any(|w| w == ["-ctk", "q8_0"]));
        assert!(tuned_args.windows(2).any(|w| w == ["-ctv", "q8_0"]));
        assert!(tuned_args.windows(2).any(|w| w == ["--device", "Vulkan0"]));

        let mut metal_cfg = LlamaServerConfig::new(&model);
        metal_cfg.gpu_backend = GpuBackend::Metal;
        metal_cfg.gpu_layers = 64;
        metal_cfg.flash_attn = None;
        let metal_args = metal_cfg.build_args();
        assert!(metal_args.windows(2).any(|w| w == ["-ngl", "64"]));
        assert!(metal_args.windows(2).any(|w| w == ["--ctx-size", "4096"]));
        assert!(!metal_args.iter().any(|a| a == "--flash-attn"));

        let mut cpu_cfg = LlamaServerConfig::new(&model);
        cpu_cfg.gpu_backend = GpuBackend::Cpu;
        cpu_cfg.threads = Some(6);
        let cpu_args = cpu_cfg.build_args();
        assert!(cpu_args.windows(2).any(|w| w == ["-ngl", "0"]));
        assert!(cpu_args.windows(2).any(|w| w == ["-t", "6"]));
        assert!(cpu_args.iter().any(|a| a == "--jinja"));
    }

    #[test]
    fn jinja_flag_included_by_default_and_omitted_when_disabled() {
        let model = PathBuf::from("/models/Qwen3-4B-Q4_K_M.gguf");
        let default_cfg = LlamaServerConfig::new(&model);
        assert!(default_cfg.jinja);
        assert!(default_cfg.build_args().iter().any(|arg| arg == "--jinja"));

        let mut no_jinja_cfg = LlamaServerConfig::new(&model);
        no_jinja_cfg.jinja = false;
        assert!(!no_jinja_cfg.build_args().iter().any(|arg| arg == "--jinja"));
    }

    #[test]
    fn external_endpoint_mode_does_not_spawn_and_normalizes_url() {
        let mut manager = LlamaServerManager::external("http://127.0.0.1:11434");
        assert!(!manager.is_running());
        let url = manager
            .ensure_started()
            .expect("external endpoint always succeeds");
        assert_eq!(url, "http://127.0.0.1:11434/v1/chat/completions");
        manager.shutdown();
        assert!(!manager.is_running());
    }

    #[test]
    fn health_probe_recognizes_200_and_rejects_503() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("addr");
        let handle = thread::spawn(move || {
            for response in [
                "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
            ] {
                let (mut stream, _) = listener.accept().expect("accept");
                let mut buf = [0u8; 512];
                let _ = stream.read(&mut buf);
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });

        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(2))
            .timeout_read(Duration::from_secs(2))
            .build();
        let health_url = format!("http://{addr}/health");
        assert!(!probe_health_once(&agent, &health_url));
        assert!(probe_health_once(&agent, &health_url));
        handle.join().expect("server thread");
    }

    #[cfg(unix)]
    #[test]
    fn premature_exit_surfaces_captured_stderr_tail_in_error() {
        let tmp =
            std::env::temp_dir().join(format!("softwake-llama-stderr-{}.gguf", std::process::id()));
        std::fs::write(&tmp, b"stub").expect("write dummy model");

        let script =
            std::env::temp_dir().join(format!("softwake-fake-llama-{}.sh", std::process::id()));
        std::fs::write(
            &script,
            "#!/bin/sh\necho 'ggml_vulkan: device init error' >&2\nexit 1\n",
        )
        .expect("write script");
        let _ = std::process::Command::new("chmod")
            .args(["+x", script.to_str().expect("utf8")])
            .status();

        let mut cfg = LlamaServerConfig::new(&tmp);
        cfg.binary_path = script.clone();
        cfg.startup_timeout = Duration::from_secs(5);

        let mut manager = LlamaServerManager::managed(cfg);
        let err = manager
            .ensure_started()
            .expect_err("failing server must return error");
        let msg = err.to_string();
        assert!(
            msg.contains("ggml_vulkan: device init error"),
            "expected stderr tail in error, got: {msg}"
        );

        let _ = std::fs::remove_file(&tmp);
        let _ = std::fs::remove_file(&script);
    }
}
