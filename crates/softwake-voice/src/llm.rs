//! Local LLM streaming client (`LocalLlmClient`), chat message types,
//! `LlmBackend` trait, and CI-safe [`MockLlm`].
//!
//! Uses `ureq` 2.x over plain localhost HTTP (`http://127.0.0.1:<port>/v1/chat/completions`)
//! with zero TLS bloat by default. Enable the `https` crate feature when pointing
//! at a custom HTTPS endpoint.

use std::collections::{BTreeMap, VecDeque};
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
    /// Tool execution result returned to the model.
    Tool,
}

/// One tool invocation requested by an OpenAI-compatible chat model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCall {
    /// Provider-assigned tool call identifier.
    pub id: String,
    /// Name of the requested tool.
    pub name: String,
    /// Raw JSON-encoded arguments string.
    pub arguments: String,
}

/// Tool definition sent to OpenAI-compatible `/v1/chat/completions`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolDefinition {
    /// Unique tool name exposed to the model.
    pub name: String,
    /// Concise description of what the tool does.
    pub description: String,
    /// JSON Schema describing the tool's object parameters.
    pub parameters: serde_json::Value,
}

impl ToolDefinition {
    /// Construct a [`ToolDefinition`] from a [`softwake_tools::ToolSpec`].
    #[must_use]
    pub fn from_tool_spec(spec: &softwake_tools::ToolSpec) -> Self {
        Self {
            name: spec.name.clone(),
            description: spec.description.clone(),
            parameters: spec.parameters.clone(),
        }
    }
}

impl From<&softwake_tools::ToolSpec> for ToolDefinition {
    fn from(spec: &softwake_tools::ToolSpec) -> Self {
        Self::from_tool_spec(spec)
    }
}

/// Output of a single LLM chat completion step (content + optional tool calls).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LlmStepOutput {
    /// Assembled assistant text content emitted during this step.
    pub content: String,
    /// Tool calls requested by the model (empty on a final text-only turn).
    pub tool_calls: Vec<ToolCall>,
}

/// `OpenAI` wire representation of a function call inside an assistant message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenAiToolCall {
    /// Tool call identifier.
    pub id: String,
    /// Call type (`"function"`).
    #[serde(rename = "type")]
    pub kind: String,
    /// Function name and JSON arguments payload.
    pub function: OpenAiToolCallFunction,
}

/// Function payload inside [`OpenAiToolCall`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenAiToolCallFunction {
    /// Function/tool name.
    pub name: String,
    /// Raw JSON-encoded arguments string.
    pub arguments: String,
}

impl From<&ToolCall> for OpenAiToolCall {
    fn from(call: &ToolCall) -> Self {
        Self {
            id: call.id.clone(),
            kind: "function".to_owned(),
            function: OpenAiToolCallFunction {
                name: call.name.clone(),
                arguments: call.arguments.clone(),
            },
        }
    }
}

impl From<ToolCall> for OpenAiToolCall {
    fn from(call: ToolCall) -> Self {
        Self {
            id: call.id,
            kind: "function".to_owned(),
            function: OpenAiToolCallFunction {
                name: call.name,
                arguments: call.arguments,
            },
        }
    }
}

/// One message in the rolling conversation history sent to the local LLM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMessage {
    /// Speaker role.
    pub role: ChatRole,
    /// Plain-text message content.
    pub content: String,
    /// Tool calls requested by an assistant message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<OpenAiToolCall>>,
    /// Associated tool call identifier for a `role: "tool"` message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    /// Optional tool name for a `role: "tool"` message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

impl ChatMessage {
    /// Construct a system message.
    #[must_use]
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: ChatRole::System,
            content: content.into(),
            tool_calls: None,
            tool_call_id: None,
            name: None,
        }
    }

    /// Construct a user message.
    #[must_use]
    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: ChatRole::User,
            content: content.into(),
            tool_calls: None,
            tool_call_id: None,
            name: None,
        }
    }

    /// Construct an assistant message.
    #[must_use]
    pub fn assistant(content: impl Into<String>) -> Self {
        Self {
            role: ChatRole::Assistant,
            content: content.into(),
            tool_calls: None,
            tool_call_id: None,
            name: None,
        }
    }

    /// Construct an assistant message carrying one or more `OpenAI` `tool_calls`.
    #[must_use]
    pub fn assistant_tool_calls(content: impl Into<String>, tool_calls: &[ToolCall]) -> Self {
        Self {
            role: ChatRole::Assistant,
            content: content.into(),
            tool_calls: Some(tool_calls.iter().map(OpenAiToolCall::from).collect()),
            tool_call_id: None,
            name: None,
        }
    }

    /// Construct a `role: "tool"` result message matching a prior [`ToolCall`].
    #[must_use]
    pub fn tool_result(
        call_id: impl Into<String>,
        name: impl Into<String>,
        content: impl Into<String>,
    ) -> Self {
        Self {
            role: ChatRole::Tool,
            content: content.into(),
            tool_calls: None,
            tool_call_id: Some(call_id.into()),
            name: Some(name.into()),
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

    /// Stream a chat completion with optional OpenAI-compatible `tools`,
    /// returning both assembled text content and any requested [`ToolCall`]s.
    ///
    /// The default implementation ignores `tools` and delegates to [`Self::stream_chat`].
    ///
    /// # Errors
    ///
    /// Returns [`VoiceError::Cancelled`] when cancelled mid-generation, or
    /// [`VoiceError::Llm`] on transport/server failure.
    fn stream_chat_with_tools(
        &mut self,
        messages: &[ChatMessage],
        tools: &[ToolDefinition],
        cancel: &CancelToken,
        on_delta: &mut dyn FnMut(&str),
    ) -> Result<LlmStepOutput, VoiceError> {
        let _ = tools;
        let content = self.stream_chat(messages, cancel, on_delta)?;
        Ok(LlmStepOutput {
            content,
            tool_calls: Vec::new(),
        })
    }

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
struct OpenAiToolSpec<'a> {
    #[serde(rename = "type")]
    kind: &'static str,
    function: OpenAiToolSpecFunction<'a>,
}

#[derive(Serialize)]
struct OpenAiToolSpecFunction<'a> {
    name: &'a str,
    description: &'a str,
    parameters: &'a serde_json::Value,
}

#[derive(Serialize)]
struct ChatCompletionRequest<'a> {
    model: &'a str,
    messages: &'a [ChatMessage],
    stream: bool,
    temperature: f32,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tools: Option<Vec<OpenAiToolSpec<'a>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<&'static str>,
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
    #[serde(default)]
    tool_calls: Option<Vec<SseToolCallDelta>>,
}

#[derive(Deserialize)]
struct SseToolCallDelta {
    #[serde(default)]
    index: Option<usize>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    function: Option<SseToolCallFunctionDelta>,
}

#[derive(Deserialize)]
struct SseToolCallFunctionDelta {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    arguments: Option<String>,
}

#[derive(Deserialize)]
struct SseErrorPayload {
    #[serde(default)]
    message: Option<String>,
}

fn accumulate_tool_call_deltas(
    accum: &mut BTreeMap<usize, ToolCall>,
    deltas: Vec<SseToolCallDelta>,
) {
    for (pos, tc) in deltas.into_iter().enumerate() {
        let index = tc.index.unwrap_or(pos);
        let entry = accum.entry(index).or_insert_with(|| ToolCall {
            id: String::new(),
            name: String::new(),
            arguments: String::new(),
        });
        if let Some(id) = tc.id {
            if !id.is_empty() {
                entry.id.push_str(&id);
            }
        }
        if let Some(func) = tc.function {
            if let Some(name) = func.name {
                if !name.is_empty() {
                    entry.name.push_str(&name);
                }
            }
            if let Some(args) = func.arguments {
                if !args.is_empty() {
                    entry.arguments.push_str(&args);
                }
            }
        }
    }
}

fn parse_sse_stream<R: BufRead>(
    mut reader: R,
    cancel: &CancelToken,
    on_delta: &mut dyn FnMut(&str),
) -> Result<LlmStepOutput, VoiceError> {
    let mut line = String::new();
    let mut full_reply = String::new();
    let mut tool_calls_by_index: BTreeMap<usize, ToolCall> = BTreeMap::new();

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

        let chunk: SseChunk = serde_json::from_str(data)
            .map_err(|err| VoiceError::Llm(format!("malformed SSE JSON chunk ({err}): {data}")))?;
        if let Some(err_payload) = chunk.error {
            let msg = err_payload
                .message
                .unwrap_or_else(|| "unknown server error".to_owned());
            return Err(VoiceError::Llm(format!("LLM stream error: {msg}")));
        }

        if let Some(choice) = chunk.choices.into_iter().next() {
            let delta = choice.delta.or(choice.message);
            if let Some(delta) = delta {
                if let Some(content) = delta.content {
                    if !content.is_empty() {
                        full_reply.push_str(&content);
                        on_delta(&content);
                        cancel.check()?;
                    }
                }
                if let Some(tc_deltas) = delta.tool_calls {
                    accumulate_tool_call_deltas(&mut tool_calls_by_index, tc_deltas);
                }
            }
        }
    }

    cancel.check()?;
    let tool_calls = tool_calls_by_index
        .into_iter()
        .filter_map(|(idx, mut call)| {
            call.id = call.id.trim().to_owned();
            call.name = call.name.trim().to_owned();
            if call.name.is_empty() {
                return None;
            }
            if call.id.is_empty() {
                call.id = format!("call_{idx}");
            }
            Some(call)
        })
        .collect();

    Ok(LlmStepOutput {
        content: full_reply,
        tool_calls,
    })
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
        let out = self.stream_chat_with_tools(messages, &[], cancel, on_delta)?;
        Ok(out.content)
    }

    fn stream_chat_with_tools(
        &mut self,
        messages: &[ChatMessage],
        tools: &[ToolDefinition],
        cancel: &CancelToken,
        on_delta: &mut dyn FnMut(&str),
    ) -> Result<LlmStepOutput, VoiceError> {
        cancel.check()?;

        let (wire_tools, tool_choice) = if tools.is_empty() {
            (None, None)
        } else {
            let specs = tools
                .iter()
                .map(|tool| OpenAiToolSpec {
                    kind: "function",
                    function: OpenAiToolSpecFunction {
                        name: &tool.name,
                        description: &tool.description,
                        parameters: &tool.parameters,
                    },
                })
                .collect();
            (Some(specs), Some("auto"))
        };

        let payload = ChatCompletionRequest {
            model: &self.config.model,
            messages,
            stream: true,
            temperature: self.config.temperature,
            max_tokens: self.config.max_tokens,
            tools: wire_tools,
            tool_choice,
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

        let reader = BufReader::new(response.into_reader());
        parse_sse_stream(reader, cancel, on_delta)
    }
}

/// Scripted single step returned by [`MockLlm`] (text deltas + optional tool calls).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct MockLlmStep {
    /// Incremental text deltas yielded during this step.
    pub deltas: Vec<String>,
    /// Tool calls returned at the end of this step.
    pub tool_calls: Vec<ToolCall>,
}

impl MockLlmStep {
    /// Construct a text-only scripted step.
    #[must_use]
    pub fn text<I, S>(deltas: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            deltas: deltas.into_iter().map(Into::into).collect(),
            tool_calls: Vec::new(),
        }
    }

    /// Construct a tool-calling scripted step with optional preamble text deltas.
    #[must_use]
    pub fn tool_calls<I, S>(deltas: I, tool_calls: Vec<ToolCall>) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            deltas: deltas.into_iter().map(Into::into).collect(),
            tool_calls,
        }
    }
}

/// CI-safe mock [`LlmBackend`] streaming scripted token deltas, tool calls, and recording request histories.
#[derive(Debug, Default, Clone)]
pub struct MockLlm {
    queued_steps: VecDeque<MockLlmStep>,
    fallback_deltas: Vec<String>,
    recorded_requests: Vec<Vec<ChatMessage>>,
    recorded_tools: Vec<Vec<ToolDefinition>>,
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
            queued_steps: VecDeque::new(),
            fallback_deltas: deltas.into_iter().map(Into::into).collect(),
            recorded_requests: Vec::new(),
            recorded_tools: Vec::new(),
            shutdown_calls: 0,
        }
    }

    /// Create a mock yielding a scripted sequence of text-only turns (each a list of deltas).
    #[must_use]
    pub fn from_turns(turns: Vec<Vec<String>>) -> Self {
        let queued_steps = turns
            .into_iter()
            .map(|deltas| MockLlmStep {
                deltas,
                tool_calls: Vec::new(),
            })
            .collect();
        Self {
            queued_steps,
            fallback_deltas: Vec::new(),
            recorded_requests: Vec::new(),
            recorded_tools: Vec::new(),
            shutdown_calls: 0,
        }
    }

    /// Create a mock yielding a scripted sequence of [`MockLlmStep`]s (text and/or tool calls).
    #[must_use]
    pub fn from_steps(steps: Vec<MockLlmStep>) -> Self {
        Self {
            queued_steps: steps.into(),
            fallback_deltas: Vec::new(),
            recorded_requests: Vec::new(),
            recorded_tools: Vec::new(),
            shutdown_calls: 0,
        }
    }

    /// Enqueue one more scripted text-only turn of token deltas.
    pub fn push_turn<I, S>(&mut self, deltas: I)
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.queued_steps.push_back(MockLlmStep::text(deltas));
    }

    /// Enqueue one scripted step returning text deltas and/or [`ToolCall`]s.
    pub fn push_step(&mut self, step: MockLlmStep) {
        self.queued_steps.push_back(step);
    }

    /// All message lists passed to [`LlmBackend::stream_chat`] / [`LlmBackend::stream_chat_with_tools`], in call order.
    #[must_use]
    pub fn recorded_requests(&self) -> &[Vec<ChatMessage>] {
        &self.recorded_requests
    }

    /// All tool definition lists passed to each LLM step, in call order.
    #[must_use]
    pub fn recorded_tools(&self) -> &[Vec<ToolDefinition>] {
        &self.recorded_tools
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
        let out = self.stream_chat_with_tools(messages, &[], cancel, on_delta)?;
        Ok(out.content)
    }

    fn stream_chat_with_tools(
        &mut self,
        messages: &[ChatMessage],
        tools: &[ToolDefinition],
        cancel: &CancelToken,
        on_delta: &mut dyn FnMut(&str),
    ) -> Result<LlmStepOutput, VoiceError> {
        cancel.check()?;
        self.recorded_requests.push(messages.to_vec());
        self.recorded_tools.push(tools.to_vec());

        let step = self
            .queued_steps
            .pop_front()
            .unwrap_or_else(|| MockLlmStep {
                deltas: self.fallback_deltas.clone(),
                tool_calls: Vec::new(),
            });

        let mut full = String::new();
        for delta in step.deltas {
            cancel.check()?;
            if !delta.is_empty() {
                full.push_str(&delta);
                on_delta(&delta);
                cancel.check()?;
            }
        }
        Ok(LlmStepOutput {
            content: full,
            tool_calls: step.tool_calls,
        })
    }

    fn shutdown(&mut self) {
        self.shutdown_calls += 1;
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::Duration;

    use serde_json::{Value, json};
    use softwake_tools::{ToolSpec, ToolTier};

    use super::{
        ChatMessage, ChatRole, LlmBackend, LocalLlmClient, LocalLlmConfig, ToolCall,
        ToolDefinition, normalize_chat_completions_url, parse_sse_stream,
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

    #[test]
    fn sse_parser_accumulates_multi_chunk_streamed_tool_calls() {
        let stream = concat!(
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_\",\"function\":{\"name\":\"orca_\",\"arguments\":\"\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"123\",\"function\":{\"name\":\"status\",\"arguments\":\"{\\\"ver\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"bose\\\":true}\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":1,\"id\":\"call_456\",\"function\":{\"name\":\"clipboard_read\",\"arguments\":\"{}\"}}]}}]}\n\n",
            "data: [DONE]\n\n"
        );
        let cancel = CancelToken::new();
        let mut deltas = Vec::new();
        let out = parse_sse_stream(stream.as_bytes(), &cancel, &mut |d| {
            deltas.push(d.to_owned());
        })
        .expect("parse sse tool calls");

        assert_eq!(deltas, Vec::<String>::new());
        assert_eq!(out.content, "");
        assert_eq!(
            out.tool_calls,
            vec![
                ToolCall {
                    id: "call_123".to_owned(),
                    name: "orca_status".to_owned(),
                    arguments: r#"{"verbose":true}"#.to_owned(),
                },
                ToolCall {
                    id: "call_456".to_owned(),
                    name: "clipboard_read".to_owned(),
                    arguments: "{}".to_owned(),
                },
            ]
        );
    }

    fn read_http_request(stream: &mut std::net::TcpStream) -> String {
        let mut raw = Vec::new();
        let mut chunk = [0u8; 2048];
        let mut expected_total: Option<usize> = None;
        loop {
            let n = stream.read(&mut chunk).unwrap_or(0);
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&chunk[..n]);
            if expected_total.is_none() {
                if let Some(header_end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&raw[..header_end]);
                    let content_len = headers
                        .lines()
                        .find_map(|line| {
                            let (k, v) = line.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse::<usize>().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                    expected_total = Some(header_end + 4 + content_len);
                }
            }
            if expected_total.is_some_and(|total| raw.len() >= total) {
                break;
            }
        }
        String::from_utf8_lossy(&raw).into_owned()
    }

    #[test]
    fn local_llm_client_sends_openai_tools_and_parses_tool_calls() {
        let captured_req = Arc::new(Mutex::new(String::new()));
        let captured_clone = Arc::clone(&captured_req);

        let body = concat!(
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"tc_1\",\"function\":{\"name\":\"capture_screen\",\"arguments\":\"{\\\"question\\\":\"}}]}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"what error?\\\"}\"}}]}}]}\n\n",
            "data: [DONE]\n\n"
        );
        let http = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("addr");
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            *captured_clone.lock().expect("lock") = read_http_request(&mut stream);
            let _ = stream.write_all(http.as_bytes());
            let _ = stream.flush();
        });

        let spec = ToolSpec {
            name: "capture_screen".to_owned(),
            description: "Inspect screen".to_owned(),
            parameters: json!({
                "type": "object",
                "required": ["question"],
                "properties": { "question": { "type": "string" } }
            }),
            tier: ToolTier::ConfirmRequired,
        };
        let defs = vec![ToolDefinition::from(&spec)];

        let mut client =
            LocalLlmClient::new(LocalLlmConfig::for_endpoint(format!("http://{addr}")));
        let cancel = CancelToken::new();
        let step = client
            .stream_chat_with_tools(
                &[ChatMessage::user("What error is on my screen?")],
                &defs,
                &cancel,
                &mut |_| {},
            )
            .expect("stream with tools");
        handle.join().expect("join");

        assert_eq!(step.tool_calls.len(), 1);
        assert_eq!(step.tool_calls[0].id, "tc_1");
        assert_eq!(step.tool_calls[0].name, "capture_screen");
        assert_eq!(
            step.tool_calls[0].arguments,
            r#"{"question":"what error?"}"#
        );

        let raw_http = captured_req.lock().expect("lock").clone();
        let req_body = raw_http.split_once("\r\n\r\n").map_or("", |(_, b)| b);
        let parsed: Value = serde_json::from_str(req_body).expect("request json");
        assert_eq!(parsed["tool_choice"], "auto");
        assert_eq!(parsed["tools"][0]["type"], "function");
        assert_eq!(parsed["tools"][0]["function"]["name"], "capture_screen");
        assert_eq!(
            parsed["tools"][0]["function"]["description"],
            "Inspect screen"
        );

        // Verify ChatMessage tool serialization format.
        let asst_msg = ChatMessage::assistant_tool_calls("", &step.tool_calls);
        let asst_val = serde_json::to_value(&asst_msg).expect("serialize assistant tool_calls");
        assert_eq!(asst_val["role"], "assistant");
        assert_eq!(asst_val["tool_calls"][0]["id"], "tc_1");
        assert_eq!(asst_val["tool_calls"][0]["type"], "function");
        assert_eq!(
            asst_val["tool_calls"][0]["function"]["name"],
            "capture_screen"
        );
        assert!(asst_val.get("tool_call_id").is_none());

        let tool_msg = ChatMessage::tool_result("tc_1", "capture_screen", "Syntax error on line 4");
        assert_eq!(tool_msg.role, ChatRole::Tool);
        let tool_val = serde_json::to_value(&tool_msg).expect("serialize tool result");
        assert_eq!(tool_val["role"], "tool");
        assert_eq!(tool_val["tool_call_id"], "tc_1");
        assert_eq!(tool_val["name"], "capture_screen");
        assert_eq!(tool_val["content"], "Syntax error on line 4");
        assert!(tool_val.get("tool_calls").is_none());
    }
}
