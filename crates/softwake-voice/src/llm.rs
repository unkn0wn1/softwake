//! Local LLM streaming client (`LocalLlmClient`), chat message types,
//! `LlmBackend` trait, and CI-safe [`MockLlm`].
//!
//! Uses `ureq` 2.x over plain localhost HTTP (`http://127.0.0.1:<port>/v1/chat/completions`)
//! with zero TLS bloat by default. Enable the `https` crate feature when pointing
//! at a custom HTTPS endpoint.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::traits::{CancelToken, VoiceError};

/// Role of one message in an OpenAI-compatible chat request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChatRole {
    /// System prompt rendered from `softwake-soul`.
    System,
    /// User utterance transcribed by STT.
    User,
    /// Assistant reply from a previous turn.
    Assistant,
}

/// One message in the rolling conversation history sent to the local LLM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    /// Speaker role.
    pub role: ChatRole,
    /// Plain-text message content.
    pub content: String,
}

impl ChatMessage {
    /// Construct a system message.
    #[must_use]
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: ChatRole::System,
            content: content.into(),
        }
    }

    /// Construct a user message.
    #[must_use]
    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: ChatRole::User,
            content: content.into(),
        }
    }

    /// Construct an assistant message.
    #[must_use]
    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: ChatRole::Assistant,
            content: content.into(),
        }
    }
}

/// Streaming chat-completion backend boundary.
pub trait LlmBackend {
    /// Stream a chat completion for `messages`, invoking `on_delta` for each
    /// incremental text chunk and returning the full assembled assistant reply.
    ///
    /// Implementations must check `cancel` continuously so barge-in or `Sleep`
    /// aborts generation immediately.
    ///
    /// # Errors
    ///
    /// Returns [`VoiceError::Cancelled`] when cancelled mid-generation, or
    /// [`VoiceError::Llm`] on transport/server failure.
    fn stream_chat(
        &mut self,
        messages: &[ChatMessage],
        cancel: &CancelToken,
        on_delta: &mut dyn FnMut(&str),
    ) -> Result<String, VoiceError>;

    /// Synchronous teardown hook (e.g. stopping a managed `llama-server` on `Sleep`).
    fn shutdown(&mut self) {}
}

/// Configuration for [`LocalLlmClient`].
#[derive(Debug, Clone, PartialEq)]
pub struct LocalLlmConfig {
    /// Full OpenAI-compatible chat completions URL
    /// (default: `"http://127.0.0.1:8080/v1/chat/completions"`).
    pub endpoint: String,
    /// Model identifier sent in the JSON payload (default: `"local-model"`).
    pub model: String,
    /// Sampling temperature (default: `0.7`).
    pub temperature: f32,
    /// Optional response token cap (default: `Some(512)`).
    pub max_tokens: Option<u32>,
    /// Optional bearer token for custom endpoints.
    pub api_key: Option<String>,
    /// TCP connect timeout (default: `5 s`).
    pub connect_timeout: Duration,
    /// Per-read socket timeout while streaming SSE (default: `60 s`).
    pub read_timeout: Duration,
}

impl Default for LocalLlmConfig {
    fn default() -> Self {
        Self {
            endpoint: "http://127.0.0.1:8080/v1/chat/completions".to_owned(),
            model: "local-model".to_owned(),
            temperature: 0.7,
            max_tokens: Some(512),
            api_key: None,
            connect_timeout: Duration::from_secs(5),
            read_timeout: Duration::from_secs(60),
        }
    }
}

impl LocalLlmConfig {
    /// Create a config pointing at `endpoint` (accepts either a base URL like
    /// `http://127.0.0.1:8080` or a full `/v1/chat/completions` URL).
    #[must_use]
    pub fn for_endpoint(endpoint: impl AsRef<str>) -> Self {
        Self {
            endpoint: normalize_chat_completions_url(endpoint.as_ref()),
            ..Self::default()
        }
    }
}

/// Normalize a base URL or full endpoint into `/v1/chat/completions`.
#[must_use]
pub fn normalize_chat_completions_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.ends_with("/v1/chat/completions") || trimmed.ends_with("/chat/completions") {
        trimmed.to_owned()
    } else if trimmed.ends_with("/v1") {
        format!("{trimmed}/chat/completions")
    } else {
        format!("{trimmed}/v1/chat/completions")
    }
}

#[derive(Serialize)]
struct ChatCompletionRequest<'a> {
    model: &'a str,
    messages: &'a [ChatMessage],
    stream: bool,
    temperature: f32,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
}

#[derive(Deserialize)]
struct SseChunk {
    #[serde(default)]
    choices: Vec<SseChoice>,
    #[serde(default)]
    error: Option<SseErrorPayload>,
}

#[derive(Deserialize)]
struct SseChoice {
    #[serde(default)]
    delta: Option<SseDelta>,
    #[serde(default)]
    message: Option<SseDelta>,
}

#[derive(Deserialize)]
struct SseDelta {
    #[serde(default)]
    content: Option<String>,
}

#[derive(Deserialize)]
struct SseErrorPayload {
    #[serde(default)]
    message: Option<String>,
}

/// OpenAI-compatible HTTP SSE streaming LLM client built on `ureq` 2.x.
#[derive(Debug, Clone)]
pub struct LocalLlmClient {
    config: LocalLlmConfig,
    agent: ureq::Agent,
}

impl LocalLlmClient {
    /// Construct a new client with the provided [`LocalLlmConfig`].
    #[must_use]
    pub fn new(config: LocalLlmConfig) -> Self {
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(config.connect_timeout)
            .timeout_read(config.read_timeout)
            .build();
        Self { config, agent }
    }

    /// Active client configuration.
    #[must_use]
    pub const fn config(&self) -> &LocalLlmConfig {
        &self.config
    }

    /// Update the target endpoint URL (used by [`crate::ManagedLlmBackend`]).
    pub fn set_endpoint(&mut self, endpoint: impl AsRef<str>) {
        self.config.endpoint = normalize_chat_completions_url(endpoint.as_ref());
    }
}

impl LlmBackend for LocalLlmClient {
    fn stream_chat(
        &mut self,
        messages: &[ChatMessage],
        cancel: &CancelToken,
        on_delta: &mut dyn FnMut(&str),
    ) -> Result<String, VoiceError> {
        cancel.check()?;

        let payload = ChatCompletionRequest {
            model: &self.config.model,
            messages,
            stream: true,
            temperature: self.config.temperature,
            max_tokens: self.config.max_tokens,
        };
        let body = serde_json::to_string(&payload)?;

        let mut request = self
            .agent
            .post(&self.config.endpoint)
            .set("Content-Type", "application/json")
            .set("Accept", "text/event-stream");
        if let Some(key) = &self.config.api_key {
            request = request.set("Authorization", &format!("Bearer {key}"));
        }

        let response = match request.send_string(&body) {
            Ok(resp) => resp,
            Err(ureq::Error::Status(status, resp)) => {
                let snippet = resp
                    .into_string()
                    .unwrap_or_default()
                    .chars()
                    .take(256)
                    .collect::<String>();
                return Err(VoiceError::Llm(format!(
                    "LLM endpoint {} returned HTTP {status}: {}",
                    self.config.endpoint,
                    snippet.trim()
                )));
            }
            Err(ureq::Error::Transport(err)) => {
                return Err(VoiceError::Llm(format!(
                    "failed to reach LLM endpoint {}: {err}",
                    self.config.endpoint
                )));
            }
        };

        cancel.check()?;

        let mut reader = BufReader::new(response.into_reader());
        let mut line = String::new();
        let mut full_reply = String::new();

        loop {
            cancel.check()?;
            line.clear();
            let bytes_read = reader
                .read_line(&mut line)
                .map_err(|err| VoiceError::Llm(format!("SSE read error: {err}")))?;
            if bytes_read == 0 {
                break;
            }
            cancel.check()?;

            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with(':') {
                continue;
            }

            let Some(data) = trimmed.strip_prefix("data:") else {
                continue;
            };
            let data = data.trim();
            if data == "[DONE]" {
                break;
            }

            let chunk: SseChunk = serde_json::from_str(data).map_err(|err| {
                VoiceError::Llm(format!("malformed SSE JSON chunk ({err}): {data}"))
            })?;
            if let Some(err_payload) = chunk.error {
                let msg = err_payload
                    .message
                    .unwrap_or_else(|| "unknown server error".to_owned());
                return Err(VoiceError::Llm(format!("LLM stream error: {msg}")));
            }

            if let Some(choice) = chunk.choices.into_iter().next() {
                let content = choice
                    .delta
                    .and_then(|d| d.content)
                    .or_else(|| choice.message.and_then(|m| m.content));
                if let Some(delta) = content {
                    if !delta.is_empty() {
                        full_reply.push_str(&delta);
                        on_delta(&delta);
                        cancel.check()?;
                    }
                }
            }
        }

        cancel.check()?;
        Ok(full_reply)
    }
}

/// CI-safe mock [`LlmBackend`] streaming scripted token deltas and recording request histories.
#[derive(Debug, Default, Clone)]
pub struct MockLlm {
    queued_turns: VecDeque<Vec<String>>,
    fallback_deltas: Vec<String>,
    recorded_requests: Vec<Vec<ChatMessage>>,
    shutdown_calls: usize,
}

impl MockLlm {
    /// Create a mock returning a fixed sequence of token deltas on every turn.
    #[must_use]
    pub fn with_fixed_deltas<I, S>(deltas: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            queued_turns: VecDeque::new(),
            fallback_deltas: deltas.into_iter().map(Into::into).collect(),
            recorded_requests: Vec::new(),
            shutdown_calls: 0,
        }
    }

    /// Create a mock yielding a scripted sequence of turns (each a list of deltas).
    #[must_use]
    pub fn from_turns(turns: Vec<Vec<String>>) -> Self {
        Self {
            queued_turns: turns.into(),
            fallback_deltas: Vec::new(),
            recorded_requests: Vec::new(),
            shutdown_calls: 0,
        }
    }

    /// Enqueue one more scripted turn of token deltas.
    pub fn push_turn<I, S>(&mut self, deltas: I)
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.queued_turns
            .push_back(deltas.into_iter().map(Into::into).collect());
    }

    /// All message lists passed to [`LlmBackend::stream_chat`], in call order.
    #[must_use]
    pub fn recorded_requests(&self) -> &[Vec<ChatMessage>] {
        &self.recorded_requests
    }

    /// Number of times [`LlmBackend::shutdown`] was invoked.
    #[must_use]
    pub const fn shutdown_calls(&self) -> usize {
        self.shutdown_calls
    }
}

impl LlmBackend for MockLlm {
    fn stream_chat(
        &mut self,
        messages: &[ChatMessage],
        cancel: &CancelToken,
        on_delta: &mut dyn FnMut(&str),
    ) -> Result<String, VoiceError> {
        cancel.check()?;
        self.recorded_requests.push(messages.to_vec());

        let deltas = self
            .queued_turns
            .pop_front()
            .unwrap_or_else(|| self.fallback_deltas.clone());

        let mut full = String::new();
        for delta in deltas {
            cancel.check()?;
            if !delta.is_empty() {
                full.push_str(&delta);
                on_delta(&delta);
                cancel.check()?;
            }
        }
        Ok(full)
    }

    fn shutdown(&mut self) {
        self.shutdown_calls += 1;
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;
    use std::time::Duration;

    use super::{
        ChatMessage, LlmBackend, LocalLlmClient, LocalLlmConfig, normalize_chat_completions_url,
    };
    use crate::traits::{CancelToken, VoiceError};

    fn spawn_single_response_server(raw_http_response: String) -> (String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut req_buf = [0u8; 4096];
            let _ = stream.read(&mut req_buf);
            let _ = stream.write_all(raw_http_response.as_bytes());
            let _ = stream.flush();
        });
        (format!("http://{addr}"), handle)
    }

    #[test]
    fn normalize_url_handles_base_and_full_endpoints() {
        assert_eq!(
            normalize_chat_completions_url("http://127.0.0.1:8080"),
            "http://127.0.0.1:8080/v1/chat/completions"
        );
        assert_eq!(
            normalize_chat_completions_url("http://127.0.0.1:11434/v1/"),
            "http://127.0.0.1:11434/v1/chat/completions"
        );
        assert_eq!(
            normalize_chat_completions_url("http://127.0.0.1:8080/v1/chat/completions"),
            "http://127.0.0.1:8080/v1/chat/completions"
        );
    }

    #[test]
    fn local_llm_client_streams_sse_deltas_cleanly() {
        let body = concat!(
            ": keep-alive comment\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"Hello\"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\", \"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"world!\"}}]}\n\n",
            "data: [DONE]\n\n"
        );
        let http = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let (base_url, handle) = spawn_single_response_server(http);

        let mut client = LocalLlmClient::new(LocalLlmConfig::for_endpoint(base_url));
        let cancel = CancelToken::new();
        let mut deltas = Vec::new();
        let reply = client
            .stream_chat(
                &[
                    ChatMessage::system("You are Softwake."),
                    ChatMessage::user("Say hi"),
                ],
                &cancel,
                &mut |d| deltas.push(d.to_owned()),
            )
            .expect("stream succeeds");

        handle.join().expect("server thread");
        assert_eq!(deltas, vec!["Hello", ", ", "world!"]);
        assert_eq!(reply, "Hello, world!");
    }

    #[test]
    fn local_llm_client_aborts_immediately_on_mid_stream_cancellation() {
        let body = concat!(
            "data: {\"choices\":[{\"delta\":{\"content\":\"First \"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"Second \"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"Third\"}}]}\n\n",
            "data: [DONE]\n\n"
        );
        let http = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let (base_url, handle) = spawn_single_response_server(http);

        let mut client = LocalLlmClient::new(LocalLlmConfig::for_endpoint(base_url));
        let cancel = CancelToken::new();
        let cancel_in_cb = cancel.clone();
        let mut deltas = Vec::new();

        let err = client
            .stream_chat(&[ChatMessage::user("Stream")], &cancel, &mut |d| {
                deltas.push(d.to_owned());
                cancel_in_cb.cancel();
            })
            .expect_err("must abort on cancel");

        handle.join().expect("server thread");
        assert!(matches!(err, VoiceError::Cancelled));
        assert_eq!(deltas, vec!["First "]);
    }

    #[test]
    fn local_llm_client_surfaces_http_status_errors() {
        let body = r#"{"error":{"message":"model not loaded"}}"#;
        let http = format!(
            "HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let (base_url, handle) = spawn_single_response_server(http);

        let mut client = LocalLlmClient::new(LocalLlmConfig::for_endpoint(base_url));
        let cancel = CancelToken::new();
        let err = client
            .stream_chat(&[ChatMessage::user("hi")], &cancel, &mut |_| {})
            .expect_err("503 should error");

        handle.join().expect("server thread");
        match err {
            VoiceError::Llm(msg) => {
                assert!(msg.contains("503"), "expected 503 in error: {msg}");
                assert!(
                    msg.contains("model not loaded"),
                    "expected error body snippet in: {msg}"
                );
            }
            other => panic!("unexpected error variant: {other:?}"),
        }
    }
}
