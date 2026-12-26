//! Diagnostic checks for `softwaked doctor`.
//!
//! Verifies OS/arch, compiled features, audio input/output devices, pure-Rust
//! WebRTC AEC3 self-check, four-file soul pack, all Phase-1 ONNX & GGUF models,
//! `llama-server` presence on `PATH`, local LLM endpoint reachability, and
//! prints Intel Arc Vulkan launch guidance.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use softwake_audio::{
    AudioDeviceDirection, AudioDeviceInfo, EchoCanceller, FRAME_SAMPLES, list_audio_devices,
};
use softwake_ipc::SetupStatus;
use softwake_soul::SoulDir;
use softwake_tools::{ToolBackendsDiagnostic, probe_tool_backends};
use softwake_voice::{
    ORT_REQUIRED_VERSION, XaiAuthStatus, current_xai_auth_status, discover_ort_dylib,
    has_gemini_credentials, is_gemini_model_id, is_xai_model_id, managed_ort_dylib_path,
    xai_auth_path,
};

use crate::build_stamp;
use crate::config;
use crate::setup::{DEFAULT_LLM_URL, check_setup_status, detect_installed_gguf};

/// Options controlling `softwaked doctor`.
#[derive(Debug, Clone)]
pub struct DoctorOptions {
    /// Root local model data directory.
    pub data_dir: PathBuf,
    /// Four-file soul pack directory.
    pub soul_dir: SoulDir,
    /// Local LLM base URL to probe (default `http://127.0.0.1:8080`).
    pub llm_url: String,
}

impl DoctorOptions {
    /// Construct default doctor options for `soul_dir`.
    #[must_use]
    pub fn with_defaults(soul_dir: SoulDir) -> Self {
        Self {
            data_dir: softwake_wake::softwake_data_dir(),
            soul_dir,
            llm_url: DEFAULT_LLM_URL.to_owned(),
        }
    }
}

/// Concise Screen Vision readiness summary for `softwaked doctor` (never contains secrets).
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "VisionDoctorStatus is a flat diagnostic DTO with independent boolean readiness flags"
)]
pub struct VisionDoctorStatus {
    /// Whether `capture_screen` opt-in is enabled in `config.json`.
    pub screen_capture_enabled: bool,
    /// Active vision provider (`auto`, `xai`, `gemini`, or `local`).
    pub provider: String,
    /// Configured xAI vision model identifier.
    pub xai_model: String,
    /// Configured Google Gemini vision model identifier.
    pub gemini_model: String,
    /// Whether a local multimodal endpoint is configured.
    pub local_configured: bool,
    /// Configured local multimodal model identifier, if any.
    pub local_model: Option<String>,
    /// Whether `GEMINI_API_KEY` is configured in the environment.
    pub gemini_api_key_configured: bool,
    /// Whether xAI OAuth or `XAI_API_KEY` is configured.
    pub xai_auth_configured: bool,
}

/// Summary of `softwaked doctor` checks.
#[derive(Debug, Clone)]
pub struct DoctorReport {
    /// OS name (`linux`, `windows`, `macos`, ...).
    pub os: &'static str,
    /// CPU architecture (`x86_64`, `aarch64`, ...).
    pub arch: &'static str,
    /// Compile-time daemon build stamp.
    pub build: String,
    /// Compiled Phase-1 capability flags.
    pub compiled_features: Vec<&'static str>,
    /// Enumerated audio devices or reason unavailable.
    pub audio_devices: Result<Vec<AudioDeviceInfo>, String>,
    /// Whether the pure-Rust WebRTC AEC3 self-check passed.
    pub aec3_ok: bool,
    /// AEC3 self-check diagnostic detail.
    pub aec3_detail: String,
    /// Soul pack and Phase-1 model installation status.
    pub setup: SetupStatus,
    /// Discovered ONNX Runtime v1.22.x shared library path, if any.
    pub ort_dylib_path: Option<PathBuf>,
    /// Expected Softwake-managed ONNX Runtime path (`<data_dir>/lib/<filename>`).
    pub ort_expected_path: PathBuf,
    /// Resolved `llama-server` path on `PATH`, if found.
    pub llama_server_path: Option<PathBuf>,
    /// Whether the configured LLM endpoint answered `/health` or `/v1/models`.
    pub llm_reachable: bool,
    /// Short LLM endpoint reachability summary.
    pub llm_probe_detail: String,
    /// Detected GGUF path (or recommended target path for Intel Arc guidance).
    pub gguf_hint_path: PathBuf,
    /// Local xAI OAuth / API-key status (never contains raw tokens).
    pub xai_auth: XaiAuthStatus,
    /// Path where `xai-auth.json` is stored.
    pub xai_auth_path: PathBuf,
    /// Concise Screen Vision configuration and auth readiness (never contains secrets).
    pub vision: VisionDoctorStatus,
    /// Resolved tool backends for `media_control` and `capture_screen`.
    pub tool_backends: ToolBackendsDiagnostic,
}

/// Execute all `softwaked doctor` diagnostics.
#[must_use]
pub fn run_doctor(options: &DoctorOptions) -> DoctorReport {
    let mut compiled_features = Vec::new();
    if cfg!(any(
        feature = "cpal-native",
        target_os = "windows",
        target_os = "macos"
    )) {
        compiled_features.push("cpal-native");
    }
    if cfg!(feature = "sherpa-local") {
        compiled_features.push("sherpa-local");
    }
    if cfg!(feature = "smart-turn") {
        compiled_features.push("smart-turn");
    }
    if cfg!(feature = "setup-download") {
        compiled_features.push("setup-download");
    }
    if cfg!(feature = "xai-s2s") {
        compiled_features.push("xai-s2s");
    }

    let audio_devices = list_audio_devices().map_err(|err| err.to_string());
    let (aec3_ok, aec3_detail) = run_aec3_self_check();
    let setup = check_setup_status(&options.soul_dir, &options.data_dir, &options.llm_url);
    let ort_dylib_path = discover_ort_dylib(&options.data_dir);
    let ort_expected_path = managed_ort_dylib_path(&options.data_dir);
    let llama_server_path = find_on_path(llama_server_binary_name());
    let (llm_reachable, llm_probe_detail) = probe_llm_endpoint(&options.llm_url);
    let gguf_hint_path = detect_installed_gguf(&options.data_dir).unwrap_or_else(|| {
        options
            .data_dir
            .join("llm")
            .join("Qwen2.5-3B-Instruct-Q4_K_M.gguf")
    });

    let xai_auth = current_xai_auth_status();
    let user_cfg = config::load().unwrap_or_default();
    let vision = VisionDoctorStatus {
        screen_capture_enabled: user_cfg.tools.screen_capture_enabled,
        provider: user_cfg.tools.vision.provider.clone(),
        xai_model: user_cfg.tools.vision.xai_model.clone(),
        gemini_model: user_cfg.tools.vision.gemini_model.clone(),
        local_configured: user_cfg
            .tools
            .vision
            .local_endpoint
            .as_deref()
            .is_some_and(|ep| !ep.trim().is_empty()),
        local_model: user_cfg.tools.vision.local_model.clone(),
        gemini_api_key_configured: has_gemini_credentials(),
        xai_auth_configured: xai_auth.is_signed_in(),
    };

    DoctorReport {
        os: std::env::consts::OS,
        arch: std::env::consts::ARCH,
        build: build_stamp(),
        compiled_features,
        audio_devices,
        aec3_ok,
        aec3_detail,
        setup,
        ort_dylib_path,
        ort_expected_path,
        llama_server_path,
        llm_reachable,
        llm_probe_detail,
        gguf_hint_path,
        xai_auth,
        xai_auth_path: xai_auth_path(),
        vision,
        tool_backends: probe_tool_backends(),
    }
}

/// Format [`DoctorReport`] as a crisp terminal report.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn format_doctor_report(report: &DoctorReport) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "Softwake Doctor");
    let _ = writeln!(out, "===============");
    let _ = writeln!(out, "Platform : {} / {}", report.os, report.arch);
    let _ = writeln!(out, "Build    : {}", report.build);
    let features = if report.compiled_features.is_empty() {
        "none (mock-only build; rebuild with `--features local-full`)".to_owned()
    } else {
        report.compiled_features.join(", ")
    };
    let _ = writeln!(out, "Features : {features}");

    let _ = writeln!(out, "\n[Audio Devices]");
    match &report.audio_devices {
        Ok(devices) if devices.is_empty() => {
            let _ = writeln!(out, "  WARN  No audio devices detected by host.");
        }
        Ok(devices) => {
            let inputs: Vec<&AudioDeviceInfo> = devices
                .iter()
                .filter(|d| {
                    matches!(
                        d.direction,
                        AudioDeviceDirection::Input | AudioDeviceDirection::Duplex
                    )
                })
                .collect();
            let outputs: Vec<&AudioDeviceInfo> = devices
                .iter()
                .filter(|d| {
                    matches!(
                        d.direction,
                        AudioDeviceDirection::Output | AudioDeviceDirection::Duplex
                    )
                })
                .collect();
            let _ = writeln!(
                out,
                "  OK    Detected {} input(s), {} output(s):",
                inputs.len(),
                outputs.len()
            );
            for dev in devices {
                let mut tags = Vec::new();
                if dev.is_default_input {
                    tags.push("default-in");
                }
                if dev.is_default_output {
                    tags.push("default-out");
                }
                let tag_str = if tags.is_empty() {
                    String::new()
                } else {
                    format!(" [{}]", tags.join(", "))
                };
                let rate = dev
                    .default_sample_rate_hz
                    .map_or_else(|| "?".to_owned(), |r| format!("{r} Hz"));
                let _ = writeln!(
                    out,
                    "        - {:?}: {} ({rate}){tag_str}",
                    dev.direction, dev.name
                );
            }
        }
        Err(reason) => {
            let _ = writeln!(out, "  WARN  Audio enumeration unavailable: {reason}");
        }
    }

    let _ = writeln!(out, "\n[WebRTC AEC3]");
    let aec_mark = if report.aec3_ok { "OK  " } else { "FAIL" };
    let _ = writeln!(out, "  {aec_mark}  {}", report.aec3_detail);

    let _ = writeln!(out, "\n[Soul Pack]");
    if report.setup.soul_ready {
        let _ = writeln!(out, "  OK    {}", report.setup.soul_dir);
    } else {
        let _ = writeln!(
            out,
            "  MISS  {} ({})",
            report.setup.soul_dir,
            report
                .setup
                .soul_reason
                .as_deref()
                .unwrap_or("run `softwaked setup`")
        );
    }

    let _ = writeln!(out, "\n[Phase-1 Local Models]");
    for model in &report.setup.models {
        let mark = if model.installed { "OK  " } else { "MISS" };
        let _ = writeln!(
            out,
            "  {mark}  [{:<4}] {} -> {}",
            model.stage, model.name, model.path
        );
        if !model.missing_files.is_empty() {
            let _ = writeln!(
                out,
                "               missing: {}",
                model.missing_files.join(", ")
            );
        }
    }

    let _ = writeln!(out, "\n[ONNX Runtime (Smart Turn)]");
    match &report.ort_dylib_path {
        Some(path) => {
            let _ = writeln!(out, "  OK    {}", path.display());
        }
        None => {
            let _ = writeln!(
                out,
                "  MISS  {} (run `softwaked setup` to install v{ORT_REQUIRED_VERSION})",
                report.ort_expected_path.display()
            );
        }
    }

    let _ = writeln!(out, "\n[Local LLM / llama-server]");
    match &report.llama_server_path {
        Some(path) => {
            let _ = writeln!(out, "  OK    llama-server found: {}", path.display());
        }
        None => {
            let _ = writeln!(
                out,
                "  MISS  `llama-server` not found on PATH (download official Vulkan release from https://github.com/ggml-org/llama.cpp/releases)"
            );
        }
    }
    let llm_mark = if report.llm_reachable { "OK  " } else { "INFO" };
    let _ = writeln!(
        out,
        "  {llm_mark}  Endpoint {} -> {}",
        report.setup.llm_endpoint, report.llm_probe_detail
    );

    let _ = writeln!(out, "\n[xAI OAuth / S2S]");
    match &report.xai_auth {
        XaiAuthStatus::SignedInOAuth {
            needs_refresh,
            has_refresh_token,
            ..
        } => {
            let note = if *needs_refresh && *has_refresh_token {
                " (token refresh pending on wake)"
            } else if *needs_refresh {
                " (expired; run `softwaked login xai`)"
            } else {
                ""
            };
            let _ = writeln!(
                out,
                "  OK    Signed in (OAuth){note} -> {}",
                report.xai_auth_path.display()
            );
        }
        XaiAuthStatus::ApiKeyEnv => {
            let _ = writeln!(out, "  OK    API key env (XAI_API_KEY)");
        }
        XaiAuthStatus::NotSignedIn => {
            let _ = writeln!(
                out,
                "  INFO  Not signed in (run `softwaked login xai` or set XAI_API_KEY)"
            );
        }
    }

    let _ = writeln!(out, "\n[Screen Vision]");
    let v = &report.vision;
    let provider_norm = v.provider.trim().to_ascii_lowercase();
    let active_model = match provider_norm.as_str() {
        "xai" => v.xai_model.clone(),
        "gemini" => v.gemini_model.clone(),
        "local" => v
            .local_model
            .clone()
            .unwrap_or_else(|| "local-model".to_owned()),
        _ => format!("xai={}, gemini={}", v.xai_model, v.gemini_model),
    };
    let capture_state = if v.screen_capture_enabled {
        "enabled"
    } else {
        "disabled (opt-in)"
    };
    let _ = writeln!(
        out,
        "  INFO  capture_screen: {capture_state} | provider: {} | model: {active_model}",
        v.provider
    );
    let _ = writeln!(
        out,
        "  {}  xAI auth: {} | GEMINI_API_KEY: {} | local endpoint: {}",
        if v.xai_auth_configured || v.gemini_api_key_configured || v.local_configured {
            "OK  "
        } else {
            "INFO"
        },
        if v.xai_auth_configured {
            "configured"
        } else {
            "not configured"
        },
        if v.gemini_api_key_configured {
            "detected"
        } else {
            "not set"
        },
        if v.local_configured {
            "configured"
        } else {
            "not set"
        },
    );
    if (provider_norm == "xai" && is_gemini_model_id(&v.xai_model))
        || (provider_norm == "gemini" && is_xai_model_id(&v.gemini_model))
    {
        let _ = writeln!(
            out,
            "  WARN  Vision provider `{}` mismatches configured model; update Controls -> Screen vision.",
            v.provider
        );
    } else if provider_norm == "auto"
        && is_gemini_model_id(&v.xai_model)
        && !v.gemini_api_key_configured
    {
        let _ = writeln!(
            out,
            "  WARN  xai_model `{}` is a Gemini model but GEMINI_API_KEY is not set.",
            v.xai_model
        );
    }

    let _ = writeln!(out, "\n[Tool Backends (media_control & capture_screen)]");
    let tb = &report.tool_backends;
    if report.os == "linux" {
        let _ = writeln!(
            out,
            "  INFO  Session: wayland={} x11={} desktop={} dbus={}",
            tb.wayland_display.as_deref().unwrap_or("none"),
            tb.x11_display.as_deref().unwrap_or("none"),
            tb.desktop.as_deref().unwrap_or("unknown"),
            if tb.dbus_available {
                "available"
            } else {
                "unavailable"
            }
        );
    }
    for probe in &tb.media_backends {
        match &probe.path {
            Some(path) => {
                let _ = writeln!(
                    out,
                    "  OK    [media]   {} -> {}",
                    probe.label,
                    path.display()
                );
            }
            None => {
                let _ = writeln!(out, "  MISS  [media]   {} (not found)", probe.label);
            }
        }
    }
    for probe in &tb.capture_backends {
        if let Some(path) = &probe.path {
            let _ = writeln!(
                out,
                "  OK    [screen]  {} -> {}",
                probe.label,
                path.display()
            );
        } else {
            let reason = if probe.binary == "xdg-desktop-portal" {
                "session D-Bus unavailable"
            } else {
                "not found"
            };
            let _ = writeln!(out, "  MISS  [screen]  {} ({reason})", probe.label);
        }
    }
    for warning in &tb.warnings {
        let _ = writeln!(out, "  WARN  {warning}");
    }

    let _ = writeln!(out, "\n[Intel Arc / Consumer Vulkan Quickstart]");
    let _ = writeln!(
        out,
        "  llama-server -ngl 99 --parallel 1 --flash-attn auto --model \"{}\" --host 127.0.0.1 --port 8080 --ctx-size 4096",
        report.gguf_hint_path.display()
    );
    let _ = writeln!(
        out,
        "  (Run `llama-server --list-devices` to inspect GPUs, then pass `--device Vulkan0` or `softwaked serve --llama-device Vulkan0` if needed.)"
    );
    let _ = writeln!(
        out,
        "  (Or point Softwake at Ollama / OpenVINO: `softwaked serve --llm-url http://127.0.0.1:11434/v1/chat/completions`)"
    );

    out
}

fn run_aec3_self_check() -> (bool, String) {
    let mut aec = EchoCanceller::new();
    let far = [0.15_f32; FRAME_SAMPLES];
    let near = [0.075_f32; FRAME_SAMPLES];
    let mut clean = [0.0_f32; FRAME_SAMPLES];
    let mut last_metrics = None;

    for _ in 0..5 {
        aec.feed_render_frame(&far);
        last_metrics = Some(aec.process_capture_frame(&near, &mut clean));
    }

    let all_finite = clean.iter().all(|s| s.is_finite());
    if all_finite {
        let delay = last_metrics.map_or(0, |m| m.delay_ms);
        (
            true,
            format!("pure-Rust WebRTC AEC3 active (16 kHz / 10 ms frames, delay_est={delay} ms)"),
        )
    } else {
        (false, "AEC3 produced non-finite output".to_owned())
    }
}

/// Platform filename for the `llama-server` binary.
#[must_use]
pub const fn llama_server_binary_name() -> &'static str {
    if cfg!(windows) {
        "llama-server.exe"
    } else {
        "llama-server"
    }
}

/// Search `PATH` for an executable file named `binary`.
#[must_use]
pub fn find_on_path(binary: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(binary);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn probe_llm_endpoint(base_url: &str) -> (bool, String) {
    let trimmed = base_url.trim_end_matches('/');
    let root = trimmed
        .strip_suffix("/v1/chat/completions")
        .or_else(|| trimmed.strip_suffix("/v1"))
        .unwrap_or(trimmed);

    if !root.starts_with("http://") {
        return (
            false,
            "not probed (HTTPS endpoints require `--features setup-download` / `https`)".to_owned(),
        );
    }

    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_millis(500))
        .timeout_read(Duration::from_millis(800))
        .build();

    let health_url = format!("{root}/health");
    if let Ok(resp) = agent.get(&health_url).call() {
        if resp.status() == 200 {
            return (true, format!("reachable ({health_url} -> 200 OK)"));
        }
    }

    let models_url = format!("{root}/v1/models");
    match agent.get(&models_url).call() {
        Ok(resp) if resp.status() == 200 => (true, format!("reachable ({models_url} -> 200 OK)")),
        Ok(resp) => (
            false,
            format!("responded HTTP {} on {models_url}", resp.status()),
        ),
        Err(_) => (
            false,
            "not currently running (starts on demand when managed, or launch llama-server)"
                .to_owned(),
        ),
    }
}

/// Check whether `path` exists as a regular file.
#[must_use]
pub fn path_is_file(path: &Path) -> bool {
    path.is_file()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use softwake_soul::SoulDir;

    use super::{DoctorOptions, format_doctor_report, run_doctor};

    #[test]
    fn doctor_runs_aec3_self_check_and_formats_intel_arc_guidance() {
        let opts = DoctorOptions {
            data_dir: PathBuf::from("/nonexistent/softwake-doctor-test"),
            soul_dir: SoulDir::new(PathBuf::from("/nonexistent/softwake-doctor-soul")),
            llm_url: "http://127.0.0.1:1".to_owned(),
        };
        let report = run_doctor(&opts);
        assert!(report.aec3_ok);
        assert!(!report.setup.ready);
        let text = format_doctor_report(&report);
        assert!(text.contains("WebRTC AEC3"));
        assert!(text.contains("[ONNX Runtime (Smart Turn)]"));
        assert!(text.contains("[xAI OAuth / S2S]"));
        assert!(text.contains("[Screen Vision]"));
        assert!(text.contains("GEMINI_API_KEY:"));
        assert!(text.contains("[Tool Backends (media_control & capture_screen)]"));
        assert!(text.contains("--parallel 1 --flash-attn auto"));
        assert!(text.contains("llama-server --list-devices"));
        assert!(text.contains("--device Vulkan0"));
        assert!(text.contains("silero-vad") || text.contains("Silero VAD v5"));
    }
}
