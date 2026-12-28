//! Multimodal [`OpenAiVisionClient`] implementing [`softwake_tools::VisionAnalyzer`]
//! for on-demand `capture_screen` analysis across xAI Vision, native Google Gemini
//! Vision, and local OpenAI-compatible multimodal endpoints.
//!
//! Supports four backend modes:
//! - [`VisionBackendConfig::Xai`]: `POST https://api.x.ai/v1/chat/completions`
//!   authenticated via [`crate::xai_oauth::resolve_valid_bearer`] (auto-refreshing
//!   `xai-auth.json` or falling back to `XAI_API_KEY`; tokens are never logged).
//! - [`VisionBackendConfig::Gemini`]: native Google Gemini
//!   `POST https://generativelanguage.googleapis.com/v1beta/models/{model}:generateContent`
//!   authenticated via the `x-goog-api-key` header (never `?key=` in URLs), with
//!   thinking-part filtering (`part.thought == true` skipped).
//! - [`VisionBackendConfig::Local`]: any local OpenAI-compatible multimodal
//!   endpoint (e.g. `llama-server` with an mmproj vision model).
//! - [`VisionBackendConfig::Auto`]: smart routing that recovers `gemini-*` models
//!   configured under `xai.model` by routing directly to Gemini (or failing fast
//!   without ever contacting `api.x.ai` if `GEMINI_API_KEY` is missing), and
//!   otherwise prefers xAI -> Gemini -> local -> [`softwake_tools::ToolError::Disabled`].

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Map, Value, json};
use softwake_tools::{ToolError, VisionAnalyzer, sanitize_preview};

use crate::llm::normalize_chat_completions_url;
use crate::llm_gemini::gemini_thinking_config;
use crate::provider_keys::{ProviderKeyId, load_saved_key, provider_keys_path};
use crate::xai_oauth::{
    UreqXaiTransport, XAI_API_BASE, XaiTransport, now_unix_ms, resolve_valid_bearer,
};
use crate::xai_secrets::{env_xai_api_key, xai_auth_path, xai_auth_status};

/// Default xAI multimodal vision model identifier.
pub const DEFAULT_XAI_VISION_MODEL: &str = "grok-2-vision-1212";

/// Default Google Gemini multimodal vision model identifier.
pub const DEFAULT_GEMINI_VISION_MODEL: &str = "gemini-4-neon";

/// Default Google Gemini Generative Language API base URL.
pub const GEMINI_API_BASE: &str = "https://generativelanguage.googleapis.com";

/// Environment variable storing the Google Gemini API key.
pub const GEMINI_API_KEY_ENV: &str = "GEMINI_API_KEY";

/// Default maximum completion tokens for a concise screen-analysis reply
/// on OpenAI-compatible / xAI / local endpoints.
pub const DEFAULT_VISION_MAX_TOKENS: u32 = 512;

/// Default maximum output tokens for native Google Gemini vision requests
/// (headroom so thinking models like `gemini-4-neon` do not exhaust the budget
/// before emitting visible answer text).
pub const DEFAULT_GEMINI_VISION_MAX_TOKENS: u32 = 4096;

/// Bounded TCP connect timeout for vision HTTP requests.
pub const VISION_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Bounded HTTP read timeout for vision inference responses.
pub const VISION_READ_TIMEOUT: Duration = Duration::from_secs(45);

/// Typed authentication header attached to a vision HTTP request.
///
/// Credentials are always sent in HTTP headers and never placed in URL query strings.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum VisionAuthHeader<'a> {
    /// No authentication header.
    None,
    /// `Authorization: Bearer <token>` (xAI / OpenAI-compatible endpoints).
    Bearer(&'a str),
    /// `x-goog-api-key: <key>` (native Google Gemini API).
    GoogApiKey(&'a str),
}

impl fmt::Debug for VisionAuthHeader<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::None => formatter.write_str("VisionAuthHeader::None"),
            Self::Bearer(_) => formatter.write_str("VisionAuthHeader::Bearer(<redacted>)"),
            Self::GoogApiKey(_) => formatter.write_str("VisionAuthHeader::GoogApiKey(<redacted>)"),
        }
    }
}

impl<'a> VisionAuthHeader<'a> {
    /// Return the non-empty secret value if present (used for transport and error redaction).
    #[must_use]
    pub fn secret_value(&self) -> Option<&'a str> {
        match self {
            Self::None => None,
            Self::Bearer(v) | Self::GoogApiKey(v) => {
                let trimmed = v.trim();
                (!trimmed.is_empty()).then_some(trimmed)
            }
        }
    }
}

/// HTTP response returned by [`VisionHttpTransport::post_json`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisionHttpResponse {
    /// HTTP status code (e.g. `200`, `401`, `500`).
    pub status: u16,
    /// UTF-8 response body.
    pub body: String,
}

/// Mockable HTTP JSON POST transport backing [`OpenAiVisionClient`].
pub trait VisionHttpTransport: Send + Sync {
    /// Execute an `application/json` POST request with a typed authentication header.
    ///
    /// Non-`2xx` HTTP responses should be returned as `Ok(VisionHttpResponse { status, body })`
    /// so status-specific errors can be formatted cleanly without leaking credentials,
    /// except `3xx` redirects which must be rejected before reading the body.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::ExecutionFailed`] on transport, TLS, or redirect rejection.
    fn post_json(
        &self,
        url: &str,
        auth: VisionAuthHeader<'_>,
        json_body: &str,
    ) -> Result<VisionHttpResponse, ToolError>;
}

/// Production HTTP JSON transport built on `ureq` 2.x with bounded connect/read timeouts
/// and redirects disabled (`.redirects(0)`) to protect credentials and screenshots.
#[derive(Debug, Clone)]
pub struct UreqVisionTransport {
    connect_timeout: Duration,
    read_timeout: Duration,
}

impl Default for UreqVisionTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl UreqVisionTransport {
    /// Construct a transport with default bounded timeouts (`10s` connect / `45s` read).
    #[must_use]
    pub const fn new() -> Self {
        Self {
            connect_timeout: VISION_CONNECT_TIMEOUT,
            read_timeout: VISION_READ_TIMEOUT,
        }
    }

    /// Override connect and read timeouts.
    #[must_use]
    pub const fn with_timeouts(
        mut self,
        connect_timeout: Duration,
        read_timeout: Duration,
    ) -> Self {
        self.connect_timeout = connect_timeout;
        self.read_timeout = read_timeout;
        self
    }
}

impl VisionHttpTransport for UreqVisionTransport {
    fn post_json(
        &self,
        url: &str,
        auth: VisionAuthHeader<'_>,
        json_body: &str,
    ) -> Result<VisionHttpResponse, ToolError> {
        #[cfg(not(feature = "https"))]
        if url.starts_with("https://") {
            return Err(ToolError::ExecutionFailed(
                "HTTPS vision requests require TLS support; rebuild with `--features https` (or `xai-s2s`/`local-full`)"
                    .to_owned(),
            ));
        }

        let agent = ureq::AgentBuilder::new()
            .timeout_connect(self.connect_timeout)
            .timeout_read(self.read_timeout)
            .redirects(0)
            .build();
        let mut request = agent
            .post(url)
            .set("Content-Type", "application/json")
            .set("Accept", "application/json");
        match auth {
            VisionAuthHeader::None => {}
            VisionAuthHeader::Bearer(token) => {
                let trimmed = token.trim();
                if !trimmed.is_empty() {
                    request = request.set("Authorization", &format!("Bearer {trimmed}"));
                }
            }
            VisionAuthHeader::GoogApiKey(key) => {
                let trimmed = key.trim();
                if !trimmed.is_empty() {
                    request = request.set("x-goog-api-key", trimmed);
                }
            }
        }

        match request.send_string(json_body) {
            Ok(resp) => {
                let status = resp.status();
                if (300..400).contains(&status) {
                    return Err(redirect_rejected_error(status));
                }
                let body = resp.into_string().unwrap_or_default();
                Ok(VisionHttpResponse { status, body })
            }
            Err(ureq::Error::Status(status, resp)) => {
                if (300..400).contains(&status) {
                    return Err(redirect_rejected_error(status));
                }
                let body = resp.into_string().unwrap_or_default();
                Ok(VisionHttpResponse { status, body })
            }
            Err(ureq::Error::Transport(err)) => {
                let safe_err = redact_secret(&err.to_string(), auth.secret_value());
                Err(ToolError::ExecutionFailed(format!(
                    "vision HTTP request failed: {safe_err}"
                )))
            }
        }
    }
}

/// Configuration for xAI Vision (`https://api.x.ai/v1/chat/completions`).
#[derive(Clone, PartialEq, Eq)]
pub struct XaiVisionConfig {
    /// xAI API base URL (default: `https://api.x.ai/v1`).
    pub api_base: String,
    /// Vision model identifier (default: `"grok-2-vision-1212"`).
    pub model: String,
    /// Optional explicit path to `xai-auth.json` (defaults to [`xai_auth_path`]).
    pub auth_path: Option<PathBuf>,
    /// Optional explicit API key fallback used when no OAuth token file is present.
    pub env_api_key: Option<String>,
    /// Whether to inspect `XAI_API_KEY` from process environment when `env_api_key` is `None`.
    pub read_env_api_key: bool,
}

impl Default for XaiVisionConfig {
    fn default() -> Self {
        Self {
            api_base: XAI_API_BASE.to_owned(),
            model: DEFAULT_XAI_VISION_MODEL.to_owned(),
            auth_path: None,
            env_api_key: None,
            read_env_api_key: true,
        }
    }
}

impl fmt::Debug for XaiVisionConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("XaiVisionConfig")
            .field("api_base", &self.api_base)
            .field("model", &self.model)
            .field("auth_path", &self.auth_path)
            .field(
                "env_api_key",
                &self.env_api_key.as_ref().map(|_| "<redacted>"),
            )
            .field("read_env_api_key", &self.read_env_api_key)
            .finish()
    }
}

impl XaiVisionConfig {
    fn resolved_auth_path(&self) -> PathBuf {
        self.auth_path.clone().unwrap_or_else(xai_auth_path)
    }

    fn resolved_env_key(&self) -> Option<String> {
        if let Some(key) = self
            .env_api_key
            .as_deref()
            .map(str::trim)
            .filter(|k| !k.is_empty())
        {
            return Some(key.to_owned());
        }
        if self.read_env_api_key {
            return env_xai_api_key();
        }
        None
    }

    fn endpoint_url(&self) -> String {
        normalize_chat_completions_url(&self.api_base)
    }
}

/// Configuration for native Google Gemini Vision
/// (`https://generativelanguage.googleapis.com/v1beta/models/{model}:generateContent`).
#[derive(Clone, PartialEq, Eq)]
pub struct GeminiVisionConfig {
    /// Gemini API base URL (default: `https://generativelanguage.googleapis.com`).
    pub api_base: String,
    /// Vision model identifier (default: `"gemini-4-neon"`).
    pub model: String,
    /// Optional explicit path to `provider-keys.json` checked before `GEMINI_API_KEY`
    /// (defaults to [`crate::provider_keys::provider_keys_path`] when `read_env_api_key` is `true`).
    pub provider_keys_path: Option<PathBuf>,
    /// Optional explicit API key overriding `GEMINI_API_KEY`.
    pub env_api_key: Option<String>,
    /// Whether to inspect `provider-keys.json` and `GEMINI_API_KEY` from the host environment
    /// when `provider_keys_path` / `env_api_key` are `None`.
    pub read_env_api_key: bool,
    /// Default `maxOutputTokens` for Gemini vision requests (default: `4096`).
    pub max_output_tokens: u32,
}

impl Default for GeminiVisionConfig {
    fn default() -> Self {
        Self {
            api_base: GEMINI_API_BASE.to_owned(),
            model: DEFAULT_GEMINI_VISION_MODEL.to_owned(),
            provider_keys_path: None,
            env_api_key: None,
            read_env_api_key: true,
            max_output_tokens: DEFAULT_GEMINI_VISION_MAX_TOKENS,
        }
    }
}

impl fmt::Debug for GeminiVisionConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("GeminiVisionConfig")
            .field("api_base", &self.api_base)
            .field("model", &self.model)
            .field("provider_keys_path", &self.provider_keys_path)
            .field(
                "env_api_key",
                &self.env_api_key.as_ref().map(|_| "<redacted>"),
            )
            .field("read_env_api_key", &self.read_env_api_key)
            .field("max_output_tokens", &self.max_output_tokens)
            .finish()
    }
}

impl GeminiVisionConfig {
    fn resolved_api_key(&self) -> Option<String> {
        let keys_file = self
            .provider_keys_path
            .clone()
            .or_else(|| self.read_env_api_key.then(provider_keys_path));
        if let Some(path) = keys_file {
            if let Ok(Some(saved)) = load_saved_key(&path, ProviderKeyId::Gemini) {
                return Some(saved);
            }
        }
        if let Some(key) = self
            .env_api_key
            .as_deref()
            .map(str::trim)
            .filter(|k| !k.is_empty())
        {
            return Some(key.to_owned());
        }
        if self.read_env_api_key {
            return env_gemini_api_key();
        }
        None
    }

    /// Return whether this configuration currently resolves a non-empty Gemini API key
    /// without making any network calls.
    #[must_use]
    pub fn has_credentials(&self) -> bool {
        self.resolved_api_key().is_some()
    }

    fn endpoint_url_for_model(&self, model: &str) -> Result<String, ToolError> {
        validate_gemini_model_id(model).map_err(ToolError::ExecutionFailed)?;
        let base = self.api_base.trim().trim_end_matches('/');
        if base.is_empty() {
            return Err(ToolError::ExecutionFailed(
                "Gemini vision api_base cannot be empty".to_owned(),
            ));
        }
        let base = base.strip_suffix("/v1beta").unwrap_or(base);
        Ok(format!("{base}/v1beta/models/{model}:generateContent"))
    }
}

/// Configuration for a local OpenAI-compatible multimodal vision endpoint.
#[derive(Clone, PartialEq, Eq)]
pub struct LocalVisionConfig {
    /// Endpoint base URL or full `/v1/chat/completions` URL
    /// (e.g. `"http://127.0.0.1:8080/v1/chat/completions"`).
    pub endpoint: String,
    /// Model name passed in the completion request (default: `"local-model"`).
    pub model: String,
    /// Optional Bearer API key for the local/custom endpoint (redacted in `Debug`).
    pub api_key: Option<String>,
}

impl LocalVisionConfig {
    /// Construct a local vision configuration targeting `endpoint` and `model`.
    #[must_use]
    pub fn new(endpoint: impl AsRef<str>, model: impl Into<String>) -> Self {
        Self {
            endpoint: normalize_chat_completions_url(endpoint.as_ref()),
            model: model.into(),
            api_key: None,
        }
    }

    /// Attach an optional API key for custom OpenAI-compatible endpoints.
    #[must_use]
    pub fn with_api_key(mut self, api_key: impl Into<String>) -> Self {
        self.api_key = Some(api_key.into());
        self
    }

    fn endpoint_url(&self) -> String {
        normalize_chat_completions_url(&self.endpoint)
    }
}

impl Default for LocalVisionConfig {
    fn default() -> Self {
        Self::new("http://127.0.0.1:8080/v1/chat/completions", "local-model")
    }
}

impl fmt::Debug for LocalVisionConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LocalVisionConfig")
            .field("endpoint", &self.endpoint)
            .field("model", &self.model)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

/// Backend selection for [`OpenAiVisionClient`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VisionBackendConfig {
    /// Always use xAI Vision (`https://api.x.ai/v1/chat/completions`).
    Xai(XaiVisionConfig),
    /// Always use native Google Gemini Vision (`.../v1beta/models/{model}:generateContent`).
    Gemini(GeminiVisionConfig),
    /// Always use a configured local OpenAI-compatible multimodal endpoint.
    Local(LocalVisionConfig),
    /// Prefer xAI Vision when xAI credentials are present, else Google Gemini when
    /// `GEMINI_API_KEY` is configured, else `local` (or return [`ToolError::Disabled`]
    /// if none is configured). If `xai.model` is set to a `gemini-*` model, routes
    /// directly to Gemini (or fails fast without contacting `api.x.ai`).
    Auto {
        /// xAI Vision settings used when credentials are available.
        xai: XaiVisionConfig,
        /// Google Gemini Vision settings used when `GEMINI_API_KEY` is configured.
        gemini: GeminiVisionConfig,
        /// Optional local multimodal fallback when cloud backends are not configured.
        local: Option<LocalVisionConfig>,
    },
}

impl Default for VisionBackendConfig {
    fn default() -> Self {
        Self::Auto {
            xai: XaiVisionConfig::default(),
            gemini: GeminiVisionConfig::default(),
            local: None,
        }
    }
}

/// Read `GEMINI_API_KEY` from the process environment if set and non-empty.
#[must_use]
pub fn env_gemini_api_key() -> Option<String> {
    std::env::var(GEMINI_API_KEY_ENV)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// Check whether Gemini credentials are configured in `provider-keys.json` or
/// `GEMINI_API_KEY` in the process environment without making any network calls.
#[must_use]
pub fn has_gemini_credentials() -> bool {
    load_saved_key(&provider_keys_path(), ProviderKeyId::Gemini)
        .ok()
        .flatten()
        .is_some()
        || env_gemini_api_key().is_some()
}

/// Check whether xAI credentials (saved OAuth token file or `env_api_key`) are present
/// without making any network calls.
#[must_use]
pub fn has_xai_credentials(auth_path: &Path, env_api_key: Option<&str>) -> bool {
    xai_auth_status(auth_path, env_api_key, now_unix_ms()).is_signed_in()
}

/// Return `true` if `model` looks like a Google Gemini model identifier (`gemini-*`).
#[must_use]
pub fn is_gemini_model_id(model: &str) -> bool {
    model.trim().to_ascii_lowercase().starts_with("gemini-")
}

/// Return `true` if `model` looks like an xAI Grok model identifier (`grok-*`).
#[must_use]
pub fn is_xai_model_id(model: &str) -> bool {
    model.trim().to_ascii_lowercase().starts_with("grok-")
}

/// Validate a Google Gemini model identifier strictly before interpolating it into
/// `/v1beta/models/{model}:generateContent`.
///
/// Rejects empty strings, `..` path-traversal sequences, and any byte outside ASCII
/// alphanumeric plus `.`, `_`, and `-` (blocking `/`, `?`, `#`, whitespace, and
/// control characters).
///
/// # Errors
///
/// Returns a descriptive error string when `model` is empty or contains unsafe bytes.
pub fn validate_gemini_model_id(model: &str) -> Result<(), String> {
    if model.is_empty() {
        return Err("Gemini vision model identifier cannot be empty".to_owned());
    }
    if model.contains("..") {
        return Err(format!(
            "Gemini vision model identifier `{model}` cannot contain `..`"
        ));
    }
    if !model
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(format!(
            "Gemini vision model identifier `{model}` contains invalid characters (allowed: ASCII alphanumeric, `.`, `_`, `-`)"
        ));
    }
    Ok(())
}

/// Build an OpenAI-compatible multimodal `/v1/chat/completions` JSON request body.
#[must_use]
pub fn build_vision_request_json(
    model: &str,
    question: &str,
    image_b64: &str,
    mime: &str,
    max_tokens: u32,
) -> String {
    let data_uri = format!("data:{mime};base64,{image_b64}");
    json!({
        "model": model,
        "max_tokens": max_tokens,
        "messages": [
            {
                "role": "user",
                "content": [
                    { "type": "text", "text": question },
                    {
                        "type": "image_url",
                        "image_url": {
                            "url": data_uri
                        }
                    }
                ]
            }
        ]
    })
    .to_string()
}

/// Build a native Google Gemini `generateContent` JSON request body.
#[must_use]
pub fn build_gemini_vision_request_json(
    model: &str,
    question: &str,
    image_b64: &str,
    mime: &str,
    max_tokens: u32,
) -> String {
    let mut gen_cfg = Map::new();
    gen_cfg.insert("maxOutputTokens".to_owned(), Value::from(max_tokens.max(1)));
    if let Some(thinking_cfg) = gemini_thinking_config(model) {
        gen_cfg.insert("thinkingConfig".to_owned(), thinking_cfg);
    }

    json!({
        "contents": [
            {
                "role": "user",
                "parts": [
                    { "text": question },
                    {
                        "inlineData": {
                            "mimeType": mime,
                            "data": image_b64
                        }
                    }
                ]
            }
        ],
        "generationConfig": Value::Object(gen_cfg)
    })
    .to_string()
}

/// Extract assistant text content from an `OpenAI` `/v1/chat/completions` JSON response.
///
/// Supports both plain string `choices[0].message.content` and array-of-parts content.
///
/// # Errors
///
/// Returns [`ToolError::ExecutionFailed`] if the JSON is malformed or contains no text reply.
pub fn parse_vision_response_text(body: &str) -> Result<String, ToolError> {
    let value: Value = serde_json::from_str(body).map_err(|err| {
        ToolError::ExecutionFailed(format!("vision endpoint returned invalid JSON: {err}"))
    })?;

    let content = value
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first())
        .and_then(|choice| choice.get("message"))
        .and_then(|msg| msg.get("content"));

    let text = match content {
        Some(Value::String(s)) => s.trim().to_owned(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| {
                if part.get("type").and_then(Value::as_str) == Some("text") {
                    part.get("text").and_then(Value::as_str)
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
            .trim()
            .to_owned(),
        _ => String::new(),
    };

    if text.is_empty() {
        return Err(ToolError::ExecutionFailed(
            "vision endpoint returned an empty response".to_owned(),
        ));
    }
    Ok(text)
}

/// Extract assistant text content from a native Google Gemini `generateContent` JSON
/// response (`candidates[0].content.parts`).
///
/// Explicitly skips any part where `part.thought == true` so Gemini thinking models
/// (e.g. `gemini-4-neon`) never leak internal thought traces into spoken answers.
///
/// # Errors
///
/// Returns [`ToolError::ExecutionFailed`] if the JSON is malformed, contains a top-level
/// API `error` object, or contains no non-thought text parts (including diagnostic details
/// for `finishReason`, `blockReason`, and `thought_parts_skipped`).
pub fn parse_gemini_vision_response_text(body: &str) -> Result<String, ToolError> {
    parse_gemini_vision_response_text_with_secret(body, None)
}

fn parse_gemini_vision_response_text_with_secret(
    body: &str,
    secret: Option<&str>,
) -> Result<String, ToolError> {
    let value: Value = serde_json::from_str(body).map_err(|err| {
        ToolError::ExecutionFailed(format!(
            "Gemini vision endpoint returned invalid JSON: {err}"
        ))
    })?;

    if let Some(err_val) = value.get("error") {
        let raw_msg = err_val
            .get("message")
            .and_then(Value::as_str)
            .or_else(|| err_val.as_str())
            .unwrap_or("unknown Gemini vision error");
        let safe_msg = sanitize_preview(&redact_secret(raw_msg, secret), 200);
        return Err(ToolError::ExecutionFailed(format!(
            "Gemini vision endpoint returned error: {safe_msg}"
        )));
    }

    let block_reason = value
        .get("promptFeedback")
        .and_then(|pf| pf.get("blockReason"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let first_candidate = value
        .get("candidates")
        .and_then(Value::as_array)
        .and_then(|candidates| candidates.first());

    let finish_reason = first_candidate
        .and_then(|candidate| candidate.get("finishReason"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let parts = first_candidate
        .and_then(|candidate| candidate.get("content"))
        .and_then(|content| content.get("parts"))
        .and_then(Value::as_array);

    let mut thought_parts_skipped = 0usize;
    let mut segments = Vec::new();
    if let Some(items) = parts {
        for part in items {
            if part.get("thought").and_then(Value::as_bool) == Some(true) {
                thought_parts_skipped += 1;
                continue;
            }
            if let Some(text) = part.get("text").and_then(Value::as_str) {
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    segments.push(trimmed);
                }
            }
        }
    }
    let text = segments.join("\n");

    if text.is_empty() {
        let mut diag = Vec::new();
        if let Some(reason) = finish_reason {
            diag.push(format!("finishReason={reason}"));
        }
        if let Some(block) = block_reason {
            diag.push(format!("blockReason={block}"));
        }
        diag.push(format!("thought_parts_skipped={thought_parts_skipped}"));
        let safe_diag = redact_secret(&diag.join(", "), secret);
        return Err(ToolError::ExecutionFailed(format!(
            "Gemini vision endpoint returned an empty response ({safe_diag})"
        )));
    }
    Ok(text)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum VisionWireProtocol {
    OpenAi,
    Gemini,
}

enum OwnedVisionAuth {
    None,
    Bearer(String),
    GoogApiKey(String),
}

impl OwnedVisionAuth {
    fn as_header(&self) -> VisionAuthHeader<'_> {
        match self {
            Self::None => VisionAuthHeader::None,
            Self::Bearer(token) => VisionAuthHeader::Bearer(token.as_str()),
            Self::GoogApiKey(key) => VisionAuthHeader::GoogApiKey(key.as_str()),
        }
    }
}

struct ResolvedVisionTarget {
    protocol: VisionWireProtocol,
    url: String,
    model: String,
    default_max_tokens: u32,
    auth: OwnedVisionAuth,
}

/// Multimodal [`VisionAnalyzer`] supporting xAI Vision, native Google Gemini Vision,
/// local OpenAI-compatible multimodal endpoints, and smart automatic routing.
pub struct OpenAiVisionClient {
    config: VisionBackendConfig,
    max_tokens_override: Option<u32>,
    http_transport: Arc<dyn VisionHttpTransport>,
    oauth_transport: Arc<dyn XaiTransport + Send + Sync>,
}

impl fmt::Debug for OpenAiVisionClient {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OpenAiVisionClient")
            .field("config", &self.config)
            .field("max_tokens_override", &self.max_tokens_override)
            .finish_non_exhaustive()
    }
}

impl OpenAiVisionClient {
    /// Construct a production [`OpenAiVisionClient`] using `ureq` transports.
    #[must_use]
    pub fn new(config: VisionBackendConfig) -> Self {
        Self {
            config,
            max_tokens_override: None,
            http_transport: Arc::new(UreqVisionTransport::new()),
            oauth_transport: Arc::new(UreqXaiTransport::new()),
        }
    }

    /// Construct an [`OpenAiVisionClient`] with a custom [`VisionHttpTransport`]
    /// (for offline unit tests).
    #[must_use]
    pub fn with_http_transport(
        config: VisionBackendConfig,
        http_transport: Arc<dyn VisionHttpTransport>,
    ) -> Self {
        Self {
            config,
            max_tokens_override: None,
            http_transport,
            oauth_transport: Arc::new(UreqXaiTransport::new()),
        }
    }

    /// Construct an [`OpenAiVisionClient`] with custom HTTP and OAuth transports.
    #[must_use]
    pub fn with_transports(
        config: VisionBackendConfig,
        http_transport: Arc<dyn VisionHttpTransport>,
        oauth_transport: Arc<dyn XaiTransport + Send + Sync>,
    ) -> Self {
        Self {
            config,
            max_tokens_override: None,
            http_transport,
            oauth_transport,
        }
    }

    /// Override `max_tokens` sent in vision completion requests
    /// (defaults to `512` for OpenAI/xAI/local and `4096` for Gemini).
    #[must_use]
    pub const fn with_max_tokens(mut self, max_tokens: u32) -> Self {
        self.max_tokens_override = Some(max_tokens);
        self
    }

    /// Active backend configuration.
    #[must_use]
    pub const fn config(&self) -> &VisionBackendConfig {
        &self.config
    }

    fn resolve_target(&self) -> Result<ResolvedVisionTarget, ToolError> {
        match &self.config {
            VisionBackendConfig::Xai(xai) => self.resolve_xai_target(xai),
            VisionBackendConfig::Gemini(gemini) => Self::resolve_gemini_target(gemini, None),
            VisionBackendConfig::Local(local) => Ok(Self::resolve_local_target(local)),
            VisionBackendConfig::Auto { xai, gemini, local } => {
                let xai_model = xai.model.trim();
                // Recover existing configs where a gemini-* model was saved in xai.model:
                if is_gemini_model_id(xai_model) {
                    if gemini.has_credentials() {
                        return Self::resolve_gemini_target(gemini, Some(xai_model));
                    }
                    return Err(ToolError::ExecutionFailed(format!(
                        "vision model `{xai_model}` is a Google Gemini model and cannot be sent to api.x.ai; set {GEMINI_API_KEY_ENV} to route it to Google Gemini, or switch the xAI vision model to `{DEFAULT_XAI_VISION_MODEL}`"
                    )));
                }

                let auth_path = xai.resolved_auth_path();
                let env_key = xai.resolved_env_key();
                if has_xai_credentials(&auth_path, env_key.as_deref()) {
                    return self.resolve_xai_target(xai);
                }
                if gemini.has_credentials() {
                    return Self::resolve_gemini_target(gemini, None);
                }
                if let Some(local_cfg) = local {
                    return Ok(Self::resolve_local_target(local_cfg));
                }
                Err(ToolError::Disabled(
                    "no vision backend configured: sign in to xAI, set GEMINI_API_KEY, or configure a local multimodal endpoint"
                        .to_owned(),
                ))
            }
        }
    }

    fn resolve_xai_target(&self, xai: &XaiVisionConfig) -> Result<ResolvedVisionTarget, ToolError> {
        let model = xai.model.trim();
        if is_gemini_model_id(model) {
            return Err(ToolError::ExecutionFailed(format!(
                "vision model `{model}` is a Google Gemini model and cannot be sent to api.x.ai; switch Vision provider to `gemini` (with {GEMINI_API_KEY_ENV}) or pick an xAI model such as `{DEFAULT_XAI_VISION_MODEL}`"
            )));
        }

        let auth_path = xai.resolved_auth_path();
        let env_key = xai.resolved_env_key();
        let bearer = resolve_valid_bearer(
            self.oauth_transport.as_ref(),
            &auth_path,
            env_key.as_deref(),
            now_unix_ms(),
        )
        .map_err(|err| ToolError::ExecutionFailed(format!("xAI vision auth failed: {err}")))?;

        Ok(ResolvedVisionTarget {
            protocol: VisionWireProtocol::OpenAi,
            url: xai.endpoint_url(),
            model: model.to_owned(),
            default_max_tokens: DEFAULT_VISION_MAX_TOKENS,
            auth: OwnedVisionAuth::Bearer(bearer),
        })
    }

    fn resolve_gemini_target(
        gemini: &GeminiVisionConfig,
        model_override: Option<&str>,
    ) -> Result<ResolvedVisionTarget, ToolError> {
        let model = model_override.unwrap_or(&gemini.model);
        if is_xai_model_id(model) {
            return Err(ToolError::ExecutionFailed(format!(
                "vision model `{}` is an xAI Grok model and cannot be sent to Google Gemini; switch Vision provider to `xai` or pick a Gemini model such as `{DEFAULT_GEMINI_VISION_MODEL}`",
                model.trim()
            )));
        }
        let url = gemini.endpoint_url_for_model(model)?;
        let api_key = gemini.resolved_api_key().ok_or_else(|| {
            ToolError::ExecutionFailed(format!(
                "Gemini vision requires {GEMINI_API_KEY_ENV} to be set in the environment"
            ))
        })?;

        Ok(ResolvedVisionTarget {
            protocol: VisionWireProtocol::Gemini,
            url,
            model: model.to_owned(),
            default_max_tokens: gemini.max_output_tokens.max(1),
            auth: OwnedVisionAuth::GoogApiKey(api_key),
        })
    }

    fn resolve_local_target(local: &LocalVisionConfig) -> ResolvedVisionTarget {
        let auth = local
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|k| !k.is_empty())
            .map_or(OwnedVisionAuth::None, |k| {
                OwnedVisionAuth::Bearer(k.to_owned())
            });
        ResolvedVisionTarget {
            protocol: VisionWireProtocol::OpenAi,
            url: local.endpoint_url(),
            model: local.model.clone(),
            default_max_tokens: DEFAULT_VISION_MAX_TOKENS,
            auth,
        }
    }
}

impl VisionAnalyzer for OpenAiVisionClient {
    fn analyze(&self, question: &str, jpeg_b64: &str, mime: &str) -> Result<String, ToolError> {
        let question = question.trim();
        if question.is_empty() {
            return Err(ToolError::InvalidArguments(
                "vision question cannot be empty".to_owned(),
            ));
        }
        let image_b64 = jpeg_b64.trim();
        if image_b64.is_empty() {
            return Err(ToolError::InvalidArguments(
                "vision image payload cannot be empty".to_owned(),
            ));
        }
        let mime = mime.trim();
        if mime.is_empty() {
            return Err(ToolError::InvalidArguments(
                "vision image MIME type cannot be empty".to_owned(),
            ));
        }

        let target = self.resolve_target()?;
        let effective_max_tokens = self
            .max_tokens_override
            .unwrap_or(target.default_max_tokens);
        let body = match target.protocol {
            VisionWireProtocol::OpenAi => build_vision_request_json(
                &target.model,
                question,
                image_b64,
                mime,
                effective_max_tokens,
            ),
            VisionWireProtocol::Gemini => build_gemini_vision_request_json(
                &target.model,
                question,
                image_b64,
                mime,
                effective_max_tokens,
            ),
        };
        let auth_header = target.auth.as_header();
        let resp = self
            .http_transport
            .post_json(&target.url, auth_header, &body)?;

        if (300..400).contains(&resp.status) {
            return Err(redirect_rejected_error(resp.status));
        }
        if !(200..300).contains(&resp.status) {
            return Err(format_http_status_error(
                resp.status,
                &resp.body,
                auth_header.secret_value(),
            ));
        }

        match target.protocol {
            VisionWireProtocol::OpenAi => parse_vision_response_text(&resp.body),
            VisionWireProtocol::Gemini => parse_gemini_vision_response_text_with_secret(
                &resp.body,
                auth_header.secret_value(),
            ),
        }
    }
}

fn redirect_rejected_error(status: u16) -> ToolError {
    ToolError::ExecutionFailed(format!(
        "vision endpoint returned unexpected HTTP {status} redirect; redirects are disabled to protect credentials and screenshots"
    ))
}

fn redact_secret(text: &str, secret: Option<&str>) -> String {
    let Some(secret) = secret.map(str::trim).filter(|s| !s.is_empty()) else {
        return text.to_owned();
    };
    text.replace(secret, "<redacted>")
}

fn format_http_status_error(status: u16, body: &str, secret: Option<&str>) -> ToolError {
    if status == 401 || status == 403 {
        return ToolError::ExecutionFailed(format!(
            "vision endpoint rejected credentials (HTTP {status})"
        ));
    }

    let raw_detail = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|val| {
            val.get("error")
                .and_then(|err| {
                    err.get("message")
                        .and_then(Value::as_str)
                        .or_else(|| err.as_str())
                })
                .or_else(|| val.get("message").and_then(Value::as_str))
                .map(ToOwned::to_owned)
        })
        .unwrap_or_else(|| body.to_owned());

    let redacted = redact_secret(&raw_detail, secret);
    let preview = sanitize_preview(&redacted, 160);

    if preview.is_empty() {
        ToolError::ExecutionFailed(format!("vision endpoint returned HTTP {status}"))
    } else {
        ToolError::ExecutionFailed(format!("vision endpoint returned HTTP {status}: {preview}"))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::fs;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;

    use serde_json::{Value, json};
    use softwake_tools::{ToolError, VisionAnalyzer};

    use super::{
        DEFAULT_GEMINI_VISION_MODEL, DEFAULT_VISION_MAX_TOKENS, DEFAULT_XAI_VISION_MODEL,
        GEMINI_API_BASE, GeminiVisionConfig, LocalVisionConfig, OpenAiVisionClient,
        UreqVisionTransport, VisionAuthHeader, VisionBackendConfig, VisionHttpResponse,
        VisionHttpTransport, XaiVisionConfig, is_gemini_model_id, is_xai_model_id,
        parse_gemini_vision_response_text, parse_vision_response_text, validate_gemini_model_id,
    };
    use crate::VoiceError;
    use crate::xai_oauth::{XaiHttpResponse, XaiTransport, now_unix_ms};
    use crate::xai_secrets::{OAuthTokenSet, save_xai_tokens};

    #[derive(Clone, Debug, PartialEq, Eq)]
    enum RecordedAuth {
        None,
        Bearer(String),
        GoogApiKey(String),
    }

    #[derive(Clone)]
    struct RecordedVisionRequest {
        url: String,
        auth: RecordedAuth,
        body: String,
    }

    struct MockVisionTransport {
        responses: Mutex<VecDeque<Result<VisionHttpResponse, ToolError>>>,
        requests: Mutex<Vec<RecordedVisionRequest>>,
    }

    impl MockVisionTransport {
        fn with_responses(responses: impl IntoIterator<Item = VisionHttpResponse>) -> Self {
            Self {
                responses: Mutex::new(responses.into_iter().map(Ok).collect()),
                requests: Mutex::new(Vec::new()),
            }
        }
    }

    impl VisionHttpTransport for MockVisionTransport {
        fn post_json(
            &self,
            url: &str,
            auth: VisionAuthHeader<'_>,
            json_body: &str,
        ) -> Result<VisionHttpResponse, ToolError> {
            let recorded_auth = match auth {
                VisionAuthHeader::None => RecordedAuth::None,
                VisionAuthHeader::Bearer(t) => RecordedAuth::Bearer(t.to_owned()),
                VisionAuthHeader::GoogApiKey(k) => RecordedAuth::GoogApiKey(k.to_owned()),
            };
            self.requests
                .lock()
                .expect("lock")
                .push(RecordedVisionRequest {
                    url: url.to_owned(),
                    auth: recorded_auth,
                    body: json_body.to_owned(),
                });
            self.responses
                .lock()
                .expect("lock")
                .pop_front()
                .unwrap_or_else(|| {
                    Err(ToolError::ExecutionFailed(
                        "no mock vision response queued".to_owned(),
                    ))
                })
        }
    }

    struct MockOAuthTransport {
        responses: Mutex<VecDeque<XaiHttpResponse>>,
    }

    impl XaiTransport for MockOAuthTransport {
        fn post_form(&self, _url: &str, _form_body: &str) -> Result<XaiHttpResponse, VoiceError> {
            self.responses
                .lock()
                .expect("lock")
                .pop_front()
                .ok_or_else(|| VoiceError::Auth("no mock oauth response".to_owned()))
        }
    }

    fn temp_auth_path(tag: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("softwake-vision-{tag}-{}-{n}", std::process::id()));
        let path = dir.join("xai-auth.json");
        (dir, path)
    }

    #[test]
    fn xai_vision_defaults_to_grok_2_vision_1212_sends_bearer_and_redacts_secrets() {
        assert_eq!(DEFAULT_XAI_VISION_MODEL, "grok-2-vision-1212");
        assert_eq!(DEFAULT_GEMINI_VISION_MODEL, "gemini-4-neon");
        assert_eq!(GEMINI_API_BASE, "https://generativelanguage.googleapis.com");

        let (dir, auth_path) = temp_auth_path("xai-ok");
        let secret_token = "xai-super-secret-oauth-token-98765";
        save_xai_tokens(
            &auth_path,
            &OAuthTokenSet {
                access_token: secret_token.to_owned(),
                refresh_token: "xai-refresh-secret".to_owned(),
                expires_at_ms: now_unix_ms().saturating_add(3_600_000),
                token_type: "Bearer".to_owned(),
            },
        )
        .expect("save tokens");

        let transport = Arc::new(MockVisionTransport::with_responses([VisionHttpResponse {
            status: 200,
            body: json!({
                "choices": [{
                    "message": {
                        "role": "assistant",
                        "content": "You have a Rust borrow-checker error on line 42."
                    }
                }]
            })
            .to_string(),
        }]));

        let xai_cfg = XaiVisionConfig {
            auth_path: Some(auth_path),
            env_api_key: Some("fallback-secret-key".to_owned()),
            read_env_api_key: false,
            ..XaiVisionConfig::default()
        };
        let client = OpenAiVisionClient::with_http_transport(
            VisionBackendConfig::Xai(xai_cfg),
            Arc::clone(&transport) as Arc<dyn VisionHttpTransport>,
        );

        // Debug output must never leak API keys.
        let debug_repr = format!("{client:?}");
        assert!(!debug_repr.contains("fallback-secret-key"));
        assert!(!debug_repr.contains(secret_token));
        assert!(!format!("{:?}", VisionAuthHeader::Bearer(secret_token)).contains(secret_token));

        let answer = client
            .analyze("What is this error?", "AQID", "image/jpeg")
            .expect("vision analyze succeeds");
        assert_eq!(answer, "You have a Rust borrow-checker error on line 42.");

        let reqs = transport.requests.lock().expect("lock");
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].url, "https://api.x.ai/v1/chat/completions");
        assert_eq!(reqs[0].auth, RecordedAuth::Bearer(secret_token.to_owned()));

        let payload: Value = serde_json::from_str(&reqs[0].body).expect("request json");
        assert_eq!(payload["model"], "grok-2-vision-1212");
        assert_eq!(payload["max_tokens"], DEFAULT_VISION_MAX_TOKENS);
        assert_eq!(payload["messages"][0]["role"], "user");
        assert_eq!(payload["messages"][0]["content"][0]["type"], "text");
        assert_eq!(
            payload["messages"][0]["content"][0]["text"],
            "What is this error?"
        );
        assert_eq!(payload["messages"][0]["content"][1]["type"], "image_url");
        assert_eq!(
            payload["messages"][0]["content"][1]["image_url"]["url"],
            "data:image/jpeg;base64,AQID"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn gemini_vision_sends_header_key_filters_thought_parts_and_redacts_secrets() {
        let gemini_secret = "AIzaSy-super-secret-gemini-key-12345";
        let transport = Arc::new(MockVisionTransport::with_responses([VisionHttpResponse {
            status: 200,
            body: json!({
                "candidates": [{
                    "content": {
                        "role": "model",
                        "parts": [
                            {
                                "thought": true,
                                "text": "Internal hidden chain of thought that must never be spoken."
                            },
                            {
                                "text": "Cargo failed because `foo` does not implement `Clone`."
                            }
                        ]
                    }
                }]
            })
            .to_string(),
        }]));

        let gemini_cfg = GeminiVisionConfig {
            env_api_key: Some(gemini_secret.to_owned()),
            read_env_api_key: false,
            ..GeminiVisionConfig::default()
        };
        let debug_cfg = format!("{gemini_cfg:?}");
        assert!(!debug_cfg.contains(gemini_secret));
        assert!(debug_cfg.contains("<redacted>"));
        assert!(
            !format!("{:?}", VisionAuthHeader::GoogApiKey(gemini_secret)).contains(gemini_secret)
        );

        let client = OpenAiVisionClient::with_http_transport(
            VisionBackendConfig::Gemini(gemini_cfg),
            Arc::clone(&transport) as Arc<dyn VisionHttpTransport>,
        );

        let answer = client
            .analyze("Explain the compiler error", "AQID", "image/jpeg")
            .expect("gemini vision succeeds");
        assert_eq!(
            answer,
            "Cargo failed because `foo` does not implement `Clone`."
        );
        assert!(!answer.contains("chain of thought"));

        let reqs = transport.requests.lock().expect("lock");
        assert_eq!(reqs.len(), 1);
        assert_eq!(
            reqs[0].url,
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-4-neon:generateContent"
        );
        assert!(!reqs[0].url.contains("?key="));
        assert!(!reqs[0].url.contains(gemini_secret));
        assert_eq!(
            reqs[0].auth,
            RecordedAuth::GoogApiKey(gemini_secret.to_owned())
        );

        let payload: Value = serde_json::from_str(&reqs[0].body).expect("gemini request json");
        assert_eq!(payload["contents"][0]["role"], "user");
        assert_eq!(
            payload["contents"][0]["parts"][0]["text"],
            "Explain the compiler error"
        );
        assert_eq!(
            payload["contents"][0]["parts"][1]["inlineData"]["mimeType"],
            "image/jpeg"
        );
        assert_eq!(
            payload["contents"][0]["parts"][1]["inlineData"]["data"],
            "AQID"
        );
        assert_eq!(
            payload["generationConfig"]["maxOutputTokens"],
            super::DEFAULT_GEMINI_VISION_MAX_TOKENS
        );
        assert_eq!(
            payload["generationConfig"]["thinkingConfig"],
            json!({ "thinkingLevel": "low" })
        );
    }

    #[test]
    fn gemini_response_parser_skips_thought_only_responses() {
        let thought_only = json!({
            "candidates": [{
                "content": {
                    "parts": [
                        { "thought": true, "text": "Only thinking, no answer." }
                    ]
                }
            }]
        })
        .to_string();
        let err = parse_gemini_vision_response_text(&thought_only)
            .expect_err("thought-only response must fail as empty");
        assert!(matches!(err, ToolError::ExecutionFailed(_)));
    }

    #[test]
    fn gemini_model_validation_rejects_path_traversal_and_unsafe_chars() {
        for valid in [
            "gemini-4-neon",
            "gemini-2.5-flash",
            "gemini_2.0_pro-exp",
            "models123",
        ] {
            validate_gemini_model_id(valid).expect("valid model id");
        }

        let transport = Arc::new(MockVisionTransport::with_responses([]));
        for bad in [
            "",
            "   ",
            "gemini-4-neon/../../evil",
            "gemini-4-neon?key=leak",
            "gemini-4-neon#frag",
            "gemini..4",
            "gemini 4 neon",
            "gemini-4\nneon",
        ] {
            assert!(
                validate_gemini_model_id(bad).is_err(),
                "must reject invalid model id `{bad}`"
            );
            let client = OpenAiVisionClient::with_http_transport(
                VisionBackendConfig::Gemini(GeminiVisionConfig {
                    model: bad.to_owned(),
                    env_api_key: Some("AIzaSy-test".to_owned()),
                    read_env_api_key: false,
                    ..GeminiVisionConfig::default()
                }),
                Arc::clone(&transport) as Arc<dyn VisionHttpTransport>,
            );
            let err = client
                .analyze("Check screen", "AQID", "image/jpeg")
                .expect_err("bad model must fail pre-flight");
            assert!(matches!(err, ToolError::ExecutionFailed(_)));
        }
        assert_eq!(transport.requests.lock().expect("lock").len(), 0);
    }

    #[test]
    fn explicit_cross_provider_mismatch_rejected_before_any_http_call() {
        assert!(is_gemini_model_id("gemini-4-neon"));
        assert!(is_gemini_model_id("  GEMINI-2.5-PRO "));
        assert!(!is_gemini_model_id("grok-2-vision-1212"));
        assert!(is_xai_model_id("grok-2-vision-1212"));
        assert!(is_xai_model_id(" GROK-4 "));
        assert!(!is_xai_model_id("gemini-4-neon"));

        let (dir, missing_auth) = temp_auth_path("mismatch");
        let transport = Arc::new(MockVisionTransport::with_responses([]));

        // 1. gemini-* sent to explicit Xai -> rejected before auth/HTTP.
        let xai_client = OpenAiVisionClient::with_http_transport(
            VisionBackendConfig::Xai(XaiVisionConfig {
                model: "gemini-4-neon".to_owned(),
                auth_path: Some(missing_auth),
                env_api_key: Some("xai-key".to_owned()),
                read_env_api_key: false,
                ..XaiVisionConfig::default()
            }),
            Arc::clone(&transport) as Arc<dyn VisionHttpTransport>,
        );
        let xai_err = xai_client
            .analyze("What is on screen?", "AQID", "image/jpeg")
            .expect_err("gemini model on xai must fail");
        let xai_msg = xai_err.to_string();
        assert!(xai_msg.contains("api.x.ai"), "unexpected error: {xai_msg}");
        assert!(
            xai_msg.contains("GEMINI_API_KEY") && xai_msg.contains("grok-2-vision-1212"),
            "expected actionable guidance, got: {xai_msg}"
        );

        // 2. grok-* sent to explicit Gemini -> rejected before HTTP.
        let gemini_client = OpenAiVisionClient::with_http_transport(
            VisionBackendConfig::Gemini(GeminiVisionConfig {
                model: "grok-2-vision-1212".to_owned(),
                env_api_key: Some("AIzaSy-key".to_owned()),
                read_env_api_key: false,
                ..GeminiVisionConfig::default()
            }),
            Arc::clone(&transport) as Arc<dyn VisionHttpTransport>,
        );
        let gemini_err = gemini_client
            .analyze("What is on screen?", "AQID", "image/jpeg")
            .expect_err("grok model on gemini must fail");
        let gemini_msg = gemini_err.to_string();
        assert!(
            gemini_msg.contains("Google Gemini"),
            "unexpected error: {gemini_msg}"
        );

        assert_eq!(transport.requests.lock().expect("lock").len(), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn xai_vision_auto_refreshes_expiring_oauth_token_before_request() {
        let (dir, auth_path) = temp_auth_path("xai-refresh");
        save_xai_tokens(
            &auth_path,
            &OAuthTokenSet {
                access_token: "stale-access-token".to_owned(),
                refresh_token: "valid-refresh-token".to_owned(),
                expires_at_ms: 1, // already expired
                token_type: "Bearer".to_owned(),
            },
        )
        .expect("save expired tokens");

        let http = Arc::new(MockVisionTransport::with_responses([VisionHttpResponse {
            status: 200,
            body: json!({
                "choices": [{
                    "message": {
                        "content": [{ "type": "text", "text": "Terminal showing passing tests." }]
                    }
                }]
            })
            .to_string(),
        }]));
        let oauth = Arc::new(MockOAuthTransport {
            responses: Mutex::new(VecDeque::from([XaiHttpResponse {
                status: 200,
                body: json!({
                    "access_token": "fresh-refreshed-token",
                    "expires_in": 3600
                })
                .to_string(),
            }])),
        });

        let client = OpenAiVisionClient::with_transports(
            VisionBackendConfig::Xai(XaiVisionConfig {
                auth_path: Some(auth_path),
                read_env_api_key: false,
                ..XaiVisionConfig::default()
            }),
            Arc::clone(&http) as Arc<dyn VisionHttpTransport>,
            oauth,
        );

        let answer = client
            .analyze("Describe screen", "Zm9v", "image/jpeg")
            .expect("refreshed vision call succeeds");
        assert_eq!(answer, "Terminal showing passing tests.");

        let reqs = http.requests.lock().expect("lock");
        assert_eq!(
            reqs[0].auth,
            RecordedAuth::Bearer("fresh-refreshed-token".to_owned())
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_mode_recovers_gemini_model_or_fails_fast_without_key() {
        let (dir, missing_auth) = temp_auth_path("auto-smart-gemini");

        // 1. Legacy/misconfigured xai.model = "gemini-4-neon" + GEMINI_API_KEY present
        //    -> routes directly to Gemini (even when xAI key is also set!).
        let gemini_transport =
            Arc::new(MockVisionTransport::with_responses([VisionHttpResponse {
                status: 200,
                body: json!({
                    "candidates": [{
                        "content": {
                            "parts": [{ "text": "Gemini sees your IDE." }]
                        }
                    }]
                })
                .to_string(),
            }]));
        let auto_recover = OpenAiVisionClient::with_http_transport(
            VisionBackendConfig::Auto {
                xai: XaiVisionConfig {
                    model: "gemini-4-neon".to_owned(),
                    auth_path: Some(missing_auth.clone()),
                    env_api_key: Some("xai-should-not-be-used".to_owned()),
                    read_env_api_key: false,
                    ..XaiVisionConfig::default()
                },
                gemini: GeminiVisionConfig {
                    env_api_key: Some("AIzaSy-auto-recover".to_owned()),
                    read_env_api_key: false,
                    ..GeminiVisionConfig::default()
                },
                local: None,
            },
            Arc::clone(&gemini_transport) as Arc<dyn VisionHttpTransport>,
        );
        let recovered = auto_recover
            .analyze("What is open?", "AQID", "image/jpeg")
            .expect("auto recovers gemini model via Gemini");
        assert_eq!(recovered, "Gemini sees your IDE.");
        {
            let reqs = gemini_transport.requests.lock().expect("lock");
            assert_eq!(reqs.len(), 1);
            assert_eq!(
                reqs[0].url,
                "https://generativelanguage.googleapis.com/v1beta/models/gemini-4-neon:generateContent"
            );
            assert_eq!(
                reqs[0].auth,
                RecordedAuth::GoogApiKey("AIzaSy-auto-recover".to_owned())
            );
        }

        // 2. xai.model = "gemini-4-neon" WITHOUT GEMINI_API_KEY -> fails fast (0 HTTP calls,
        //    NEVER sends gemini-* to api.x.ai!).
        let no_call_transport = Arc::new(MockVisionTransport::with_responses([]));
        let auto_fail_fast = OpenAiVisionClient::with_http_transport(
            VisionBackendConfig::Auto {
                xai: XaiVisionConfig {
                    model: "gemini-4-neon".to_owned(),
                    auth_path: Some(missing_auth),
                    env_api_key: Some("xai-present-but-mismatched".to_owned()),
                    read_env_api_key: false,
                    ..XaiVisionConfig::default()
                },
                gemini: GeminiVisionConfig {
                    env_api_key: None,
                    read_env_api_key: false,
                    ..GeminiVisionConfig::default()
                },
                local: Some(LocalVisionConfig::default()),
            },
            Arc::clone(&no_call_transport) as Arc<dyn VisionHttpTransport>,
        );
        let err = auto_fail_fast
            .analyze("What is open?", "AQID", "image/jpeg")
            .expect_err("must fail fast without GEMINI_API_KEY");
        let msg = err.to_string();
        assert!(msg.contains("GEMINI_API_KEY"), "unexpected error: {msg}");
        assert!(msg.contains("api.x.ai"), "unexpected error: {msg}");
        assert_eq!(no_call_transport.requests.lock().expect("lock").len(), 0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_mode_routes_gemini_fallback_local_and_disabled() {
        let (dir, missing_auth) = temp_auth_path("auto-fallback");

        // 1. No xAI creds + Gemini creds -> uses Gemini default model.
        let gemini_fallback_transport =
            Arc::new(MockVisionTransport::with_responses([VisionHttpResponse {
                status: 200,
                body: json!({
                    "candidates": [{
                        "content": { "parts": [{ "text": "Gemini fallback answer." }] }
                    }]
                })
                .to_string(),
            }]));
        let auto_gemini_fallback = OpenAiVisionClient::with_http_transport(
            VisionBackendConfig::Auto {
                xai: XaiVisionConfig {
                    auth_path: Some(missing_auth.clone()),
                    env_api_key: None,
                    read_env_api_key: false,
                    ..XaiVisionConfig::default()
                },
                gemini: GeminiVisionConfig {
                    env_api_key: Some("AIzaSy-fallback".to_owned()),
                    read_env_api_key: false,
                    ..GeminiVisionConfig::default()
                },
                local: Some(LocalVisionConfig::default()),
            },
            Arc::clone(&gemini_fallback_transport) as Arc<dyn VisionHttpTransport>,
        );
        assert_eq!(
            auto_gemini_fallback
                .analyze("Describe", "AQID", "image/jpeg")
                .expect("auto falls back to gemini"),
            "Gemini fallback answer."
        );

        // 2. No xAI, no Gemini, no local -> ToolError::Disabled.
        let no_call_transport = Arc::new(MockVisionTransport::with_responses([]));
        let disabled_client = OpenAiVisionClient::with_http_transport(
            VisionBackendConfig::Auto {
                xai: XaiVisionConfig {
                    auth_path: Some(missing_auth.clone()),
                    env_api_key: None,
                    read_env_api_key: false,
                    ..XaiVisionConfig::default()
                },
                gemini: GeminiVisionConfig {
                    env_api_key: None,
                    read_env_api_key: false,
                    ..GeminiVisionConfig::default()
                },
                local: None,
            },
            Arc::clone(&no_call_transport) as Arc<dyn VisionHttpTransport>,
        );
        let disabled_err = disabled_client
            .analyze("What is on screen?", "AQID", "image/jpeg")
            .expect_err("unconfigured auto must return Disabled");
        assert!(matches!(disabled_err, ToolError::Disabled(_)));
        assert_eq!(no_call_transport.requests.lock().expect("lock").len(), 0);

        // 3. No xAI, no Gemini + local config -> falls back to local multimodal endpoint.
        let local_transport = Arc::new(MockVisionTransport::with_responses([VisionHttpResponse {
            status: 200,
            body: json!({
                "choices": [{
                    "message": { "content": "Local VLM sees a code editor." }
                }]
            })
            .to_string(),
        }]));
        let local_cfg = LocalVisionConfig::new("http://127.0.0.1:8088", "qwen2.5-vl")
            .with_api_key("local-secret-key");
        assert!(!format!("{local_cfg:?}").contains("local-secret-key"));

        let fallback_client = OpenAiVisionClient::with_http_transport(
            VisionBackendConfig::Auto {
                xai: XaiVisionConfig {
                    auth_path: Some(missing_auth),
                    env_api_key: None,
                    read_env_api_key: false,
                    ..XaiVisionConfig::default()
                },
                gemini: GeminiVisionConfig {
                    env_api_key: None,
                    read_env_api_key: false,
                    ..GeminiVisionConfig::default()
                },
                local: Some(local_cfg),
            },
            Arc::clone(&local_transport) as Arc<dyn VisionHttpTransport>,
        );
        let out = fallback_client
            .analyze("What app is open?", "AQID", "image/jpeg")
            .expect("local fallback succeeds");
        assert_eq!(out, "Local VLM sees a code editor.");

        let reqs = local_transport.requests.lock().expect("lock");
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].url, "http://127.0.0.1:8088/v1/chat/completions");
        assert_eq!(
            reqs[0].auth,
            RecordedAuth::Bearer("local-secret-key".to_owned())
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn vision_client_handles_http_401_500_echoed_secret_and_3xx_redirect_rejection() {
        let secret_key = "AIzaSy-secret-must-never-appear-in-errors";

        let transport = Arc::new(MockVisionTransport::with_responses([
            VisionHttpResponse {
                status: 401,
                body: format!(r#"{{"error":{{"message":"Invalid API key {secret_key}"}}}}"#),
            },
            VisionHttpResponse {
                status: 500,
                body: format!(
                    r#"{{"error":{{"message":"upstream failure for key {secret_key} overloaded"}}}}"#
                ),
            },
            VisionHttpResponse {
                status: 302,
                body: "redirecting to evil host".to_owned(),
            },
        ]));

        let client = OpenAiVisionClient::with_http_transport(
            VisionBackendConfig::Gemini(GeminiVisionConfig {
                env_api_key: Some(secret_key.to_owned()),
                read_env_api_key: false,
                ..GeminiVisionConfig::default()
            }),
            Arc::clone(&transport) as Arc<dyn VisionHttpTransport>,
        );

        let err_401 = client
            .analyze("Check screen", "AQID", "image/jpeg")
            .expect_err("401 must fail");
        let msg_401 = err_401.to_string();
        assert!(msg_401.contains("401"), "expected 401 in error: {msg_401}");
        assert!(!msg_401.contains(secret_key));

        let err_500 = client
            .analyze("Check screen", "AQID", "image/jpeg")
            .expect_err("500 must fail");
        let msg_500 = err_500.to_string();
        assert!(msg_500.contains("500"), "expected 500 in error: {msg_500}");
        assert!(
            msg_500.contains("<redacted>"),
            "expected echoed secret to be redacted: {msg_500}"
        );
        assert!(!msg_500.contains(secret_key));

        let err_302 = client
            .analyze("Check screen", "AQID", "image/jpeg")
            .expect_err("302 redirect must be rejected");
        let msg_302 = err_302.to_string();
        assert!(
            msg_302.contains("302") && msg_302.to_ascii_lowercase().contains("redirect"),
            "expected redirect error, got: {msg_302}"
        );
        assert!(!msg_302.contains(secret_key));
    }

    #[test]
    fn ureq_vision_transport_blocks_3xx_redirects_and_sends_goog_api_key_header() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let captured_req = Arc::new(Mutex::new(String::new()));
        let captured_clone = Arc::clone(&captured_req);

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut buf = [0_u8; 4096];
            let n = stream.read(&mut buf).unwrap_or(0);
            *captured_clone.lock().expect("lock") = String::from_utf8_lossy(&buf[..n]).into_owned();
            let _ = stream.write_all(
                b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        });

        let transport = UreqVisionTransport::new();
        let url = format!("http://{addr}/v1beta/models/gemini-4-neon:generateContent");
        let err = transport
            .post_json(&url, VisionAuthHeader::GoogApiKey("test-gemini-key"), "{}")
            .expect_err("ureq transport must reject 302 redirect without following it");
        let msg = err.to_string();
        assert!(
            msg.contains("302") && msg.to_ascii_lowercase().contains("redirect"),
            "unexpected redirect error: {msg}"
        );
        assert!(!msg.contains("test-gemini-key"));

        server.join().expect("server thread");
        let raw_request = captured_req.lock().expect("lock").to_ascii_lowercase();
        assert!(
            raw_request.contains("x-goog-api-key: test-gemini-key"),
            "expected x-goog-api-key header, got: {raw_request}"
        );
        assert!(
            !raw_request.contains("?key="),
            "must never pass key in query string: {raw_request}"
        );
    }

    #[test]
    fn gemini_vision_resolves_provider_keys_json_before_env_fallback() {
        let (dir, _) = temp_auth_path("gemini-provider-keys");
        let keys_path = dir.join("provider-keys.json");

        // 1. No provider-keys.json yet -> falls back to env_api_key.
        let transport_env = Arc::new(MockVisionTransport::with_responses([VisionHttpResponse {
            status: 200,
            body: json!({
                "candidates": [{
                    "content": { "parts": [{ "text": "From env fallback" }] }
                }]
            })
            .to_string(),
        }]));
        let cfg = GeminiVisionConfig {
            provider_keys_path: Some(keys_path.clone()),
            env_api_key: Some("AIzaSy-env-fallback-key".to_owned()),
            read_env_api_key: false,
            ..GeminiVisionConfig::default()
        };
        assert!(cfg.has_credentials());
        let client_env = OpenAiVisionClient::with_http_transport(
            VisionBackendConfig::Gemini(cfg.clone()),
            Arc::clone(&transport_env) as Arc<dyn VisionHttpTransport>,
        );
        assert_eq!(
            client_env
                .analyze("Check screen", "AQID", "image/jpeg")
                .expect("env fallback succeeds"),
            "From env fallback"
        );
        assert_eq!(
            transport_env.requests.lock().expect("lock")[0].auth,
            RecordedAuth::GoogApiKey("AIzaSy-env-fallback-key".to_owned())
        );

        // 2. Save Gemini key in provider-keys.json -> overrides env fallback.
        crate::provider_keys::set_key(
            &keys_path,
            crate::provider_keys::ProviderKeyId::Gemini,
            "AIzaSy-saved-store-key",
        )
        .expect("save gemini key");
        let transport_file = Arc::new(MockVisionTransport::with_responses([VisionHttpResponse {
            status: 200,
            body: json!({
                "candidates": [{
                    "content": { "parts": [{ "text": "From provider-keys.json" }] }
                }]
            })
            .to_string(),
        }]));
        let client_file = OpenAiVisionClient::with_http_transport(
            VisionBackendConfig::Gemini(cfg),
            Arc::clone(&transport_file) as Arc<dyn VisionHttpTransport>,
        );
        assert_eq!(
            client_file
                .analyze("Check screen", "AQID", "image/jpeg")
                .expect("provider-keys.json key succeeds"),
            "From provider-keys.json"
        );
        assert_eq!(
            transport_file.requests.lock().expect("lock")[0].auth,
            RecordedAuth::GoogApiKey("AIzaSy-saved-store-key".to_owned())
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_vision_response_rejects_empty_content() {
        let err = parse_vision_response_text(r#"{"choices":[{"message":{"content":"   "}}]}"#)
            .expect_err("empty content must error");
        assert!(matches!(err, ToolError::ExecutionFailed(_)));
    }

    #[test]
    fn gemini_vision_thinking_config_and_diagnostic_empty_and_error_parsing() {
        use super::{
            DEFAULT_GEMINI_VISION_MAX_TOKENS, build_gemini_vision_request_json,
            parse_gemini_vision_response_text_with_secret,
        };

        assert_eq!(DEFAULT_GEMINI_VISION_MAX_TOKENS, 4096);
        assert_eq!(
            GeminiVisionConfig::default().max_output_tokens,
            DEFAULT_GEMINI_VISION_MAX_TOKENS
        );

        let req_v4: Value = serde_json::from_str(&build_gemini_vision_request_json(
            "gemini-4-neon",
            "What is shown?",
            "AQID",
            "image/jpeg",
            4096,
        ))
        .expect("v4 json");
        assert_eq!(req_v4["generationConfig"]["maxOutputTokens"], 4096);
        assert_eq!(
            req_v4["generationConfig"]["thinkingConfig"],
            json!({ "thinkingLevel": "low" })
        );

        let req_v25_flash: Value = serde_json::from_str(&build_gemini_vision_request_json(
            "gemini-2.5-flash",
            "What is shown?",
            "AQID",
            "image/jpeg",
            4096,
        ))
        .expect("v25 flash json");
        assert_eq!(
            req_v25_flash["generationConfig"]["thinkingConfig"],
            json!({ "thinkingBudget": 0 })
        );

        let req_v20: Value = serde_json::from_str(&build_gemini_vision_request_json(
            "gemini-2.0-flash",
            "What is shown?",
            "AQID",
            "image/jpeg",
            4096,
        ))
        .expect("v20 json");
        assert!(req_v20["generationConfig"].get("thinkingConfig").is_none());

        // Top-level error object checked first and secret-redacted.
        let err_top = parse_gemini_vision_response_text_with_secret(
            r#"{"error":{"message":"Quota exceeded for key AIza-vision-secret-99"}}"#,
            Some("AIza-vision-secret-99"),
        )
        .expect_err("top-level error");
        let msg_top = err_top.to_string();
        assert!(msg_top.contains("Quota exceeded"), "{msg_top}");
        assert!(!msg_top.contains("AIza-vision-secret-99"), "{msg_top}");
        assert!(msg_top.contains("<redacted>"), "{msg_top}");

        // Diagnostic empty response includes finishReason, blockReason, and thought_parts_skipped.
        let err_diag = parse_gemini_vision_response_text(
            &json!({
                "promptFeedback": { "blockReason": "SAFETY" },
                "candidates": [{
                    "finishReason": "MAX_TOKENS",
                    "content": {
                        "parts": [
                            { "thought": true, "text": "thinking 1" },
                            { "thought": true, "text": "thinking 2" }
                        ]
                    }
                }]
            })
            .to_string(),
        )
        .expect_err("thought-only empty must return diagnostics");
        let msg_diag = err_diag.to_string();
        assert!(msg_diag.contains("finishReason=MAX_TOKENS"), "{msg_diag}");
        assert!(msg_diag.contains("blockReason=SAFETY"), "{msg_diag}");
        assert!(msg_diag.contains("thought_parts_skipped=2"), "{msg_diag}");
    }

    #[cfg(not(feature = "https"))]
    #[test]
    fn ureq_vision_transport_rejects_https_cleanly_without_https_feature() {
        let transport = UreqVisionTransport::new();
        let err = transport
            .post_json(
                "https://api.x.ai/v1/chat/completions",
                VisionAuthHeader::Bearer("xai-token-not-leaked"),
                "{}",
            )
            .expect_err("https without feature must error cleanly");
        let msg = err.to_string();
        assert!(
            msg.contains("TLS") || msg.contains("https"),
            "expected TLS feature guidance, got: {msg}"
        );
        assert!(!msg.contains("xai-token-not-leaked"));
    }
}
