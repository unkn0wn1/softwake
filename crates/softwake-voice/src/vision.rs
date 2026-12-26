//! OpenAI-compatible multimodal [`OpenAiVisionClient`] implementing
//! [`softwake_tools::VisionAnalyzer`] for on-demand `capture_screen` analysis.
//!
//! Supports three backend modes:
//! - [`VisionBackendConfig::Xai`]: `POST https://api.x.ai/v1/chat/completions`
//!   authenticated via [`crate::xai_oauth::resolve_valid_bearer`] (auto-refreshing
//!   `xai-auth.json` or falling back to `XAI_API_KEY`; tokens are never logged).
//! - [`VisionBackendConfig::Local`]: any local OpenAI-compatible multimodal
//!   endpoint (e.g. `llama-server` with an mmproj vision model).
//! - [`VisionBackendConfig::Auto`]: uses xAI Vision when xAI credentials are
//!   configured, else falls back to the configured local multimodal endpoint, or
//!   returns [`softwake_tools::ToolError::Disabled`] if neither is available.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use softwake_tools::{ToolError, VisionAnalyzer, sanitize_preview};

use crate::llm::normalize_chat_completions_url;
use crate::xai_oauth::{
    UreqXaiTransport, XAI_API_BASE, XaiTransport, now_unix_ms, resolve_valid_bearer,
};
use crate::xai_secrets::{env_xai_api_key, xai_auth_path, xai_auth_status};

/// Default xAI multimodal vision model identifier.
pub const DEFAULT_XAI_VISION_MODEL: &str = "grok-2-vision-latest";

/// Default maximum completion tokens for a concise screen-analysis reply.
pub const DEFAULT_VISION_MAX_TOKENS: u32 = 512;

/// Bounded TCP connect timeout for vision HTTP requests.
pub const VISION_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Bounded HTTP read timeout for vision inference responses.
pub const VISION_READ_TIMEOUT: Duration = Duration::from_secs(45);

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
    /// Execute an `application/json` POST request with an optional Bearer token.
    ///
    /// Non-`2xx` HTTP responses should be returned as `Ok(VisionHttpResponse { status, body })`
    /// so status-specific errors can be formatted cleanly without leaking credentials.
    ///
    /// # Errors
    ///
    /// Returns [`ToolError::ExecutionFailed`] on transport or TLS failure.
    fn post_json(
        &self,
        url: &str,
        bearer: Option<&str>,
        json_body: &str,
    ) -> Result<VisionHttpResponse, ToolError>;
}

/// Production HTTP JSON transport built on `ureq` 2.x with bounded connect/read timeouts.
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
        bearer: Option<&str>,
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
            .build();
        let mut request = agent
            .post(url)
            .set("Content-Type", "application/json")
            .set("Accept", "application/json");
        if let Some(token) = bearer.map(str::trim).filter(|t| !t.is_empty()) {
            request = request.set("Authorization", &format!("Bearer {token}"));
        }

        match request.send_string(json_body) {
            Ok(resp) => {
                let status = resp.status();
                let body = resp.into_string().unwrap_or_default();
                Ok(VisionHttpResponse { status, body })
            }
            Err(ureq::Error::Status(status, resp)) => {
                let body = resp.into_string().unwrap_or_default();
                Ok(VisionHttpResponse { status, body })
            }
            Err(ureq::Error::Transport(err)) => Err(ToolError::ExecutionFailed(format!(
                "vision HTTP request failed: {err}"
            ))),
        }
    }
}

/// Configuration for xAI Vision (`https://api.x.ai/v1/chat/completions`).
#[derive(Clone, PartialEq, Eq)]
pub struct XaiVisionConfig {
    /// xAI API base URL (default: `https://api.x.ai/v1`).
    pub api_base: String,
    /// Vision model identifier (default: `"grok-2-vision-latest"`).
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
    /// Always use a configured local OpenAI-compatible multimodal endpoint.
    Local(LocalVisionConfig),
    /// Prefer xAI Vision when xAI credentials are present, else fall back to `local`
    /// (or return [`ToolError::Disabled`] if neither is configured).
    Auto {
        /// xAI Vision settings used when credentials are available.
        xai: XaiVisionConfig,
        /// Optional local multimodal fallback when xAI is not signed in.
        local: Option<LocalVisionConfig>,
    },
}

impl Default for VisionBackendConfig {
    fn default() -> Self {
        Self::Auto {
            xai: XaiVisionConfig::default(),
            local: None,
        }
    }
}

/// Check whether xAI credentials (saved OAuth token file or `env_api_key`) are present
/// without making any network calls.
#[must_use]
pub fn has_xai_credentials(auth_path: &Path, env_api_key: Option<&str>) -> bool {
    xai_auth_status(auth_path, env_api_key, now_unix_ms()).is_signed_in()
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

/// OpenAI-compatible multimodal [`VisionAnalyzer`] supporting xAI Vision, local
/// multimodal endpoints, and automatic fallback.
pub struct OpenAiVisionClient {
    config: VisionBackendConfig,
    max_tokens: u32,
    http_transport: Arc<dyn VisionHttpTransport>,
    oauth_transport: Arc<dyn XaiTransport + Send + Sync>,
}

impl fmt::Debug for OpenAiVisionClient {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OpenAiVisionClient")
            .field("config", &self.config)
            .field("max_tokens", &self.max_tokens)
            .finish_non_exhaustive()
    }
}

impl OpenAiVisionClient {
    /// Construct a production [`OpenAiVisionClient`] using `ureq` transports.
    #[must_use]
    pub fn new(config: VisionBackendConfig) -> Self {
        Self {
            config,
            max_tokens: DEFAULT_VISION_MAX_TOKENS,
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
            max_tokens: DEFAULT_VISION_MAX_TOKENS,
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
            max_tokens: DEFAULT_VISION_MAX_TOKENS,
            http_transport,
            oauth_transport,
        }
    }

    /// Override `max_tokens` sent in vision completion requests (default `512`).
    #[must_use]
    pub const fn with_max_tokens(mut self, max_tokens: u32) -> Self {
        self.max_tokens = max_tokens;
        self
    }

    /// Active backend configuration.
    #[must_use]
    pub const fn config(&self) -> &VisionBackendConfig {
        &self.config
    }

    fn resolve_target(&self) -> Result<(String, String, Option<String>), ToolError> {
        match &self.config {
            VisionBackendConfig::Xai(xai) => self.resolve_xai_target(xai),
            VisionBackendConfig::Local(local) => Ok(Self::resolve_local_target(local)),
            VisionBackendConfig::Auto { xai, local } => {
                let auth_path = xai.resolved_auth_path();
                let env_key = xai.resolved_env_key();
                if has_xai_credentials(&auth_path, env_key.as_deref()) {
                    return self.resolve_xai_target(xai);
                }
                if let Some(local_cfg) = local {
                    return Ok(Self::resolve_local_target(local_cfg));
                }
                Err(ToolError::Disabled(
                    "no vision backend configured: sign in to xAI or configure a local multimodal endpoint"
                        .to_owned(),
                ))
            }
        }
    }

    fn resolve_xai_target(
        &self,
        xai: &XaiVisionConfig,
    ) -> Result<(String, String, Option<String>), ToolError> {
        let auth_path = xai.resolved_auth_path();
        let env_key = xai.resolved_env_key();
        let bearer = resolve_valid_bearer(
            self.oauth_transport.as_ref(),
            &auth_path,
            env_key.as_deref(),
            now_unix_ms(),
        )
        .map_err(|err| ToolError::ExecutionFailed(format!("xAI vision auth failed: {err}")))?;

        Ok((xai.endpoint_url(), xai.model.clone(), Some(bearer)))
    }

    fn resolve_local_target(local: &LocalVisionConfig) -> (String, String, Option<String>) {
        let key = local
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|k| !k.is_empty())
            .map(ToOwned::to_owned);
        (local.endpoint_url(), local.model.clone(), key)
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

        let (url, model, bearer) = self.resolve_target()?;
        let body = build_vision_request_json(&model, question, image_b64, mime, self.max_tokens);
        let resp = self
            .http_transport
            .post_json(&url, bearer.as_deref(), &body)?;

        if !(200..300).contains(&resp.status) {
            return Err(format_http_status_error(resp.status, &resp.body));
        }

        parse_vision_response_text(&resp.body)
    }
}

fn format_http_status_error(status: u16, body: &str) -> ToolError {
    if status == 401 || status == 403 {
        return ToolError::ExecutionFailed(format!(
            "vision endpoint rejected credentials (HTTP {status})"
        ));
    }

    let detail = serde_json::from_str::<Value>(body)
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
        .unwrap_or_else(|| sanitize_preview(body, 160));

    if detail.is_empty() {
        ToolError::ExecutionFailed(format!("vision endpoint returned HTTP {status}"))
    } else {
        ToolError::ExecutionFailed(format!(
            "vision endpoint returned HTTP {status}: {}",
            sanitize_preview(&detail, 160)
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    use serde_json::{Value, json};
    use softwake_tools::{ToolError, VisionAnalyzer};

    use super::{
        DEFAULT_VISION_MAX_TOKENS, DEFAULT_XAI_VISION_MODEL, LocalVisionConfig, OpenAiVisionClient,
        VisionBackendConfig, VisionHttpResponse, VisionHttpTransport, XaiVisionConfig,
        parse_vision_response_text,
    };
    use crate::VoiceError;
    use crate::xai_oauth::{XaiHttpResponse, XaiTransport, now_unix_ms};
    use crate::xai_secrets::{OAuthTokenSet, save_xai_tokens};

    #[derive(Clone)]
    struct RecordedVisionRequest {
        url: String,
        bearer: Option<String>,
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
            bearer: Option<&str>,
            json_body: &str,
        ) -> Result<VisionHttpResponse, ToolError> {
            self.requests
                .lock()
                .expect("lock")
                .push(RecordedVisionRequest {
                    url: url.to_owned(),
                    bearer: bearer.map(ToOwned::to_owned),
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
    fn xai_vision_formats_multimodal_request_sends_bearer_and_redacts_secrets() {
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

        let answer = client
            .analyze("What is this error?", "AQID", "image/jpeg")
            .expect("vision analyze succeeds");
        assert_eq!(answer, "You have a Rust borrow-checker error on line 42.");

        let reqs = transport.requests.lock().expect("lock");
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].url, "https://api.x.ai/v1/chat/completions");
        assert_eq!(reqs[0].bearer.as_deref(), Some(secret_token));

        let payload: Value = serde_json::from_str(&reqs[0].body).expect("request json");
        assert_eq!(payload["model"], DEFAULT_XAI_VISION_MODEL);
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
        assert_eq!(reqs[0].bearer.as_deref(), Some("fresh-refreshed-token"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_mode_prefers_xai_falls_back_to_local_and_disables_when_unconfigured() {
        let (dir, missing_auth) = temp_auth_path("auto-fallback");

        // 1. No xAI creds + no local config -> ToolError::Disabled.
        let transport = Arc::new(MockVisionTransport::with_responses([]));
        let disabled_client = OpenAiVisionClient::with_http_transport(
            VisionBackendConfig::Auto {
                xai: XaiVisionConfig {
                    auth_path: Some(missing_auth.clone()),
                    env_api_key: None,
                    read_env_api_key: false,
                    ..XaiVisionConfig::default()
                },
                local: None,
            },
            Arc::clone(&transport) as Arc<dyn VisionHttpTransport>,
        );
        let err = disabled_client
            .analyze("What is on screen?", "AQID", "image/jpeg")
            .expect_err("unconfigured auto must return Disabled");
        assert!(matches!(err, ToolError::Disabled(_)));
        assert_eq!(transport.requests.lock().expect("lock").len(), 0);

        // 2. No xAI creds + local config -> falls back to local multimodal endpoint.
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
        assert_eq!(reqs[0].bearer.as_deref(), Some("local-secret-key"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn vision_client_handles_http_401_and_500_without_leaking_token() {
        let secret_key = "xai-secret-must-never-appear-in-errors";
        let (dir, missing_auth) = temp_auth_path("http-errors");

        let transport = Arc::new(MockVisionTransport::with_responses([
            VisionHttpResponse {
                status: 401,
                body: r#"{"error":{"message":"Invalid API key"}}"#.to_owned(),
            },
            VisionHttpResponse {
                status: 500,
                body: r#"{"error":{"message":"upstream vision backend overloaded"}}"#.to_owned(),
            },
        ]));

        let client = OpenAiVisionClient::with_http_transport(
            VisionBackendConfig::Xai(XaiVisionConfig {
                auth_path: Some(missing_auth),
                env_api_key: Some(secret_key.to_owned()),
                read_env_api_key: false,
                ..XaiVisionConfig::default()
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
            msg_500.contains("upstream vision backend overloaded"),
            "expected server detail in error: {msg_500}"
        );
        assert!(!msg_500.contains(secret_key));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_vision_response_rejects_empty_content() {
        let err = parse_vision_response_text(r#"{"choices":[{"message":{"content":"   "}}]}"#)
            .expect_err("empty content must error");
        assert!(matches!(err, ToolError::ExecutionFailed(_)));
    }

    #[cfg(not(feature = "https"))]
    #[test]
    fn ureq_vision_transport_rejects_https_cleanly_without_https_feature() {
        let transport = super::UreqVisionTransport::new();
        let err = transport
            .post_json(
                "https://api.x.ai/v1/chat/completions",
                Some("xai-token-not-leaked"),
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
