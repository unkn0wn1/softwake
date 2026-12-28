//! Native Anthropic Messages API streaming LLM client (`AnthropicLlmClient`).
//!
//! Targets `POST <base>/v1/messages` with `x-api-key` and `anthropic-version`
//! headers, SSE streaming (`text_delta`, `input_json_delta`, `tool_use`),
//! strict filtering of extended-thinking blocks (`thinking` / `thinking_delta`),
//! `.redirects(0)` + `3xx` rejection, and sub-second [`CancelToken`] polling.

use std::collections::BTreeMap;
use std::fmt;
use std::io::{BufRead, BufReader};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};

use crate::llm::{
    BearerResolver, ChatMessage, ChatRole, LlmBackend, LlmStepOutput, ToolCall, ToolChoice,
    ToolDefinition,
};
use crate::llm_http::{
    collect_secrets, debug_redacted_headers, post_sse_cancellable, read_line_cancellable,
    redact_secrets, resolve_credential,
};
use crate::traits::{CancelToken, VoiceError};

/// Default Anthropic Messages API base URL.
pub const ANTHROPIC_API_BASE: &str = "https://api.anthropic.com";

/// Default `anthropic-version` header sent to Anthropic Messages API.
pub const ANTHROPIC_API_VERSION: &str = "2023-06-01";

/// Default Anthropic model identifier.
pub const DEFAULT_ANTHROPIC_MODEL: &str = "claude-sonnet-4-5";

/// Default `max_tokens` (required by Anthropic Messages API).
pub const DEFAULT_ANTHROPIC_MAX_TOKENS: u32 = 2048;

/// Normalize a base URL or full endpoint into `<base>/v1/messages`.
#[must_use]
pub fn normalize_anthropic_messages_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.ends_with("/v1/messages") || trimmed.ends_with("/messages") {
        trimmed.to_owned()
    } else if trimmed.ends_with("/v1") {
        format!("{trimmed}/messages")
    } else {
        format!("{trimmed}/v1/messages")
    }
}

/// Configuration for [`AnthropicLlmClient`].
#[derive(Clone)]
pub struct AnthropicLlmConfig {
    /// Full Anthropic Messages endpoint URL
    /// (default: `"https://api.anthropic.com/v1/messages"`).
    pub endpoint: String,
    /// Model identifier sent in the JSON payload (default: `"claude-sonnet-4-5"`).
    pub model: String,
    /// Optional sampling temperature (omitted when `None`).
    pub temperature: Option<f32>,
    /// Required maximum output token cap (default: `2048`, clamped to `>= 1`).
    pub max_tokens: u32,
    /// Optional static Anthropic API key (`x-api-key`, redacted in `Debug`).
    pub api_key: Option<String>,
    /// Optional dynamic per-request credential resolver (takes precedence over `api_key`).
    pub bearer_resolver: Option<BearerResolver>,
    /// Value of the `anthropic-version` header (default: `"2023-06-01"`).
    pub anthropic_version: String,
    /// Extra HTTP headers attached to every request. Sensitive headers are redacted in `Debug`.
    pub extra_headers: Vec<(String, String)>,
    /// TCP connect timeout (default: `10 s`).
    pub connect_timeout: Duration,
    /// Overall idle read timeout while streaming SSE (default: `60 s`).
    pub read_timeout: Duration,
}

impl Default for AnthropicLlmConfig {
    fn default() -> Self {
        Self {
            endpoint: normalize_anthropic_messages_url(ANTHROPIC_API_BASE),
            model: DEFAULT_ANTHROPIC_MODEL.to_owned(),
            temperature: None,
            max_tokens: DEFAULT_ANTHROPIC_MAX_TOKENS,
            api_key: None,
            bearer_resolver: None,
            anthropic_version: ANTHROPIC_API_VERSION.to_owned(),
            extra_headers: Vec::new(),
            connect_timeout: Duration::from_secs(10),
            read_timeout: Duration::from_secs(60),
        }
    }
}

impl fmt::Debug for AnthropicLlmConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AnthropicLlmConfig")
            .field("endpoint", &self.endpoint)
            .field("model", &self.model)
            .field("temperature", &self.temperature)
            .field("max_tokens", &self.max_tokens)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field(
                "bearer_resolver",
                &self.bearer_resolver.as_ref().map(|_| "<resolver>"),
            )
            .field("anthropic_version", &self.anthropic_version)
            .field(
                "extra_headers",
                &debug_redacted_headers(&self.extra_headers),
            )
            .field("connect_timeout", &self.connect_timeout)
            .field("read_timeout", &self.read_timeout)
            .finish()
    }
}

impl AnthropicLlmConfig {
    /// Construct a configuration targeting `endpoint` (accepts a base URL like
    /// `https://api.anthropic.com`, `.../v1`, or full `.../v1/messages`).
    #[must_use]
    pub fn for_endpoint(endpoint: impl AsRef<str>) -> Self {
        Self {
            endpoint: normalize_anthropic_messages_url(endpoint.as_ref()),
            ..Self::default()
        }
    }

    /// Attach a static Anthropic API key.
    #[must_use]
    pub fn with_api_key(mut self, api_key: impl Into<String>) -> Self {
        self.api_key = Some(api_key.into());
        self
    }

    /// Attach a dynamic per-request [`BearerResolver`].
    #[must_use]
    pub fn with_bearer_resolver(mut self, resolver: BearerResolver) -> Self {
        self.bearer_resolver = Some(resolver);
        self
    }

    /// Override the model identifier.
    #[must_use]
    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = model.into();
        self
    }

    /// Append an extra HTTP header.
    #[must_use]
    pub fn with_extra_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.extra_headers.push((name.into(), value.into()));
        self
    }
}

fn push_anthropic_message(
    wire_messages: &mut Vec<Value>,
    role: &'static str,
    mut blocks: Vec<Value>,
) {
    if blocks.is_empty() {
        return;
    }
    if let Some(last) = wire_messages.last_mut() {
        if last.get("role").and_then(Value::as_str) == Some(role) {
            if let Some(arr) = last.get_mut("content").and_then(Value::as_array_mut) {
                arr.append(&mut blocks);
                return;
            }
        }
    }
    wire_messages.push(json!({
        "role": role,
        "content": blocks,
    }));
}

fn parse_tool_input_object(raw_arguments: &str) -> Value {
    match serde_json::from_str::<Value>(raw_arguments) {
        Ok(Value::Object(map)) => Value::Object(map),
        _ => Value::Object(Map::new()),
    }
}

/// Build an Anthropic `/v1/messages` JSON request payload from Softwake
/// [`ChatMessage`] history and [`ToolDefinition`] specs.
#[must_use]
pub fn build_anthropic_request_json(
    config: &AnthropicLlmConfig,
    messages: &[ChatMessage],
    tools: &[ToolDefinition],
) -> Value {
    build_anthropic_request_json_with_tool_choice(config, messages, tools, ToolChoice::Auto)
}

/// Build an Anthropic `/v1/messages` JSON request payload with explicit
/// [`ToolChoice`] control.
#[must_use]
pub fn build_anthropic_request_json_with_tool_choice(
    config: &AnthropicLlmConfig,
    messages: &[ChatMessage],
    tools: &[ToolDefinition],
    tool_choice: ToolChoice,
) -> Value {
    let mut system_parts = Vec::new();
    let mut wire_messages: Vec<Value> = Vec::new();

    for msg in messages {
        match msg.role {
            ChatRole::System => {
                let trimmed = msg.content.trim();
                if !trimmed.is_empty() {
                    system_parts.push(trimmed);
                }
            }
            ChatRole::User => {
                push_anthropic_message(
                    &mut wire_messages,
                    "user",
                    vec![json!({ "type": "text", "text": msg.content })],
                );
            }
            ChatRole::Assistant => {
                let mut blocks = Vec::new();
                if !msg.content.is_empty() {
                    blocks.push(json!({ "type": "text", "text": msg.content }));
                }
                if let Some(calls) = &msg.tool_calls {
                    for call in calls {
                        blocks.push(json!({
                            "type": "tool_use",
                            "id": call.id,
                            "name": call.function.name,
                            "input": parse_tool_input_object(&call.function.arguments),
                        }));
                    }
                }
                if blocks.is_empty() {
                    blocks.push(json!({ "type": "text", "text": "" }));
                }
                push_anthropic_message(&mut wire_messages, "assistant", blocks);
            }
            ChatRole::Tool => {
                let tool_use_id = msg.tool_call_id.as_deref().unwrap_or_default();
                push_anthropic_message(
                    &mut wire_messages,
                    "user",
                    vec![json!({
                        "type": "tool_result",
                        "tool_use_id": tool_use_id,
                        "content": msg.content,
                    })],
                );
            }
        }
    }

    let mut payload = Map::new();
    payload.insert("model".to_owned(), Value::String(config.model.clone()));
    payload.insert(
        "max_tokens".to_owned(),
        Value::from(config.max_tokens.max(1)),
    );
    payload.insert("stream".to_owned(), Value::Bool(true));
    if let Some(temp) = config.temperature {
        payload.insert("temperature".to_owned(), json!(temp));
    }
    if !system_parts.is_empty() {
        payload.insert(
            "system".to_owned(),
            Value::String(system_parts.join("\n\n")),
        );
    }
    payload.insert("messages".to_owned(), Value::Array(wire_messages));

    if !tools.is_empty() {
        let wire_tools: Vec<Value> = tools
            .iter()
            .map(|tool| {
                json!({
                    "name": tool.name,
                    "description": tool.description,
                    "input_schema": tool.parameters,
                })
            })
            .collect();
        payload.insert("tools".to_owned(), Value::Array(wire_tools));
        if matches!(tool_choice, ToolChoice::None) {
            payload.insert("tool_choice".to_owned(), json!({ "type": "none" }));
        }
    }

    Value::Object(payload)
}

enum AnthropicBlockState {
    Text,
    Thinking,
    ToolUse {
        id: String,
        name: String,
        input_json: String,
        initial_input: Option<Value>,
    },
    Other,
}

#[allow(clippy::too_many_lines)]
fn parse_anthropic_sse_stream_with_timeout<R: BufRead>(
    mut reader: R,
    cancel: &CancelToken,
    idle_timeout: Duration,
    secrets: &[&str],
    on_delta: &mut dyn FnMut(&str),
) -> Result<LlmStepOutput, VoiceError> {
    let mut line = String::new();
    let mut current_event: Option<String> = None;
    let mut full_reply = String::new();
    let mut blocks: BTreeMap<usize, AnthropicBlockState> = BTreeMap::new();
    let mut last_activity = Instant::now();

    loop {
        cancel.check()?;
        let got_line = read_line_cancellable(
            &mut reader,
            &mut line,
            cancel,
            &mut last_activity,
            idle_timeout,
            secrets,
        )?;
        if !got_line {
            break;
        }
        cancel.check()?;

        let trimmed = line.trim();
        if trimmed.is_empty() {
            current_event = None;
            continue;
        }
        if trimmed.starts_with(':') {
            continue;
        }
        if let Some(ev) = trimmed.strip_prefix("event:") {
            current_event = Some(ev.trim().to_owned());
            continue;
        }

        let Some(data) = trimmed.strip_prefix("data:") else {
            continue;
        };
        let data = data.trim();
        if data.is_empty() || data == "[DONE]" {
            continue;
        }

        let value: Value = serde_json::from_str(data).map_err(|err| {
            let safe_data = redact_secrets(data, secrets);
            VoiceError::Llm(format!(
                "malformed Anthropic SSE JSON chunk ({err}): {safe_data}"
            ))
        })?;

        let event_kind = value
            .get("type")
            .and_then(Value::as_str)
            .or(current_event.as_deref())
            .unwrap_or_default();

        match event_kind {
            "content_block_start" => {
                let index = value
                    .get("index")
                    .and_then(Value::as_u64)
                    .and_then(|v| usize::try_from(v).ok())
                    .unwrap_or(blocks.len());
                if let Some(block) = value.get("content_block") {
                    let block_type = block
                        .get("type")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    match block_type {
                        "text" => {
                            blocks.insert(index, AnthropicBlockState::Text);
                            if let Some(text) = block.get("text").and_then(Value::as_str) {
                                if !text.is_empty() {
                                    full_reply.push_str(text);
                                    on_delta(text);
                                    cancel.check()?;
                                }
                            }
                        }
                        "tool_use" => {
                            let id = block
                                .get("id")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .trim()
                                .to_owned();
                            let name = block
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .trim()
                                .to_owned();
                            let initial_input = block
                                .get("input")
                                .filter(|v| v.as_object().is_some_and(|m| !m.is_empty()))
                                .cloned();
                            blocks.insert(
                                index,
                                AnthropicBlockState::ToolUse {
                                    id,
                                    name,
                                    input_json: String::new(),
                                    initial_input,
                                },
                            );
                        }
                        "thinking" | "redacted_thinking" => {
                            blocks.insert(index, AnthropicBlockState::Thinking);
                        }
                        _ => {
                            blocks.insert(index, AnthropicBlockState::Other);
                        }
                    }
                }
            }
            "content_block_delta" => {
                let index = value
                    .get("index")
                    .and_then(Value::as_u64)
                    .and_then(|v| usize::try_from(v).ok())
                    .unwrap_or(0);
                if let Some(delta) = value.get("delta") {
                    let delta_type = delta
                        .get("type")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    match delta_type {
                        "text_delta" => {
                            let is_thinking =
                                matches!(blocks.get(&index), Some(AnthropicBlockState::Thinking));
                            if !is_thinking {
                                if let Some(text) = delta.get("text").and_then(Value::as_str) {
                                    if !text.is_empty() {
                                        full_reply.push_str(text);
                                        on_delta(text);
                                        cancel.check()?;
                                    }
                                }
                            }
                        }
                        "input_json_delta" => {
                            if let Some(partial) = delta.get("partial_json").and_then(Value::as_str)
                            {
                                if let Some(AnthropicBlockState::ToolUse { input_json, .. }) =
                                    blocks.get_mut(&index)
                                {
                                    input_json.push_str(partial);
                                }
                            }
                        }
                        // Explicitly ignore extended thinking (`thinking_delta`),
                        // `signature_delta`, and unknown delta variants so they are never spoken.
                        _ => {}
                    }
                }
            }
            "message_stop" => break,
            "error" => {
                let msg = value
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("unknown Anthropic stream error");
                let safe_msg = redact_secrets(msg, secrets);
                return Err(VoiceError::Llm(format!(
                    "Anthropic stream error: {safe_msg}"
                )));
            }
            // Ignore lifecycle / keepalive events (`content_block_stop`, `message_start`,
            // `message_delta`, `ping`) and unrecognized future event types.
            _ => {}
        }
    }

    cancel.check()?;
    let tool_calls = blocks
        .into_iter()
        .filter_map(|(idx, state)| match state {
            AnthropicBlockState::ToolUse {
                id,
                name,
                input_json,
                initial_input,
            } => {
                if name.is_empty() {
                    return None;
                }
                let final_id = if id.is_empty() {
                    format!("anthropic_call_{idx}")
                } else {
                    id
                };
                let trimmed = input_json.trim();
                let arguments = if !trimmed.is_empty() {
                    input_json
                } else if let Some(val) = initial_input {
                    val.to_string()
                } else {
                    "{}".to_owned()
                };
                Some(ToolCall {
                    id: final_id,
                    name,
                    arguments,
                })
            }
            _ => None,
        })
        .collect();

    Ok(LlmStepOutput {
        content: full_reply,
        tool_calls,
    })
}

/// Native Anthropic Messages API HTTP SSE streaming client implementing [`LlmBackend`].
#[derive(Clone)]
pub struct AnthropicLlmClient {
    config: AnthropicLlmConfig,
}

impl fmt::Debug for AnthropicLlmClient {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AnthropicLlmClient")
            .field("config", &self.config)
            .finish()
    }
}

impl AnthropicLlmClient {
    /// Construct a new Anthropic streaming client from `config`.
    #[must_use]
    pub const fn new(config: AnthropicLlmConfig) -> Self {
        Self { config }
    }

    /// Borrow active client configuration.
    #[must_use]
    pub const fn config(&self) -> &AnthropicLlmConfig {
        &self.config
    }
}

impl LlmBackend for AnthropicLlmClient {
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
        self.stream_chat_with_tool_choice(messages, tools, ToolChoice::Auto, cancel, on_delta)
    }

    fn stream_chat_with_tool_choice(
        &mut self,
        messages: &[ChatMessage],
        tools: &[ToolDefinition],
        tool_choice: ToolChoice,
        cancel: &CancelToken,
        on_delta: &mut dyn FnMut(&str),
    ) -> Result<LlmStepOutput, VoiceError> {
        cancel.check()?;

        let payload = build_anthropic_request_json_with_tool_choice(
            &self.config,
            messages,
            tools,
            tool_choice,
        );
        let body = serde_json::to_string(&payload)?;

        let api_key = resolve_credential(
            self.config.bearer_resolver.as_ref(),
            self.config.api_key.as_deref(),
        )?;
        let secrets = collect_secrets(
            api_key.as_deref(),
            self.config.api_key.as_deref(),
            &self.config.extra_headers,
        );

        let mut headers = Vec::with_capacity(self.config.extra_headers.len() + 4);
        headers.push(("Content-Type".to_owned(), "application/json".to_owned()));
        headers.push(("Accept".to_owned(), "text/event-stream".to_owned()));
        headers.push((
            "anthropic-version".to_owned(),
            self.config.anthropic_version.clone(),
        ));
        if let Some(key) = &api_key {
            headers.push(("x-api-key".to_owned(), key.clone()));
        }
        for (name, value) in &self.config.extra_headers {
            headers.push((name.clone(), value.clone()));
        }

        let stream = post_sse_cancellable(
            &self.config.endpoint,
            &headers,
            &body,
            &secrets,
            self.config.connect_timeout,
            self.config.read_timeout,
            cancel,
        )?;
        let reader = BufReader::new(stream);
        parse_anthropic_sse_stream_with_timeout(
            reader,
            cancel,
            self.config.read_timeout,
            &secrets,
            on_delta,
        )
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    use serde_json::{Value, json};

    use super::{
        ANTHROPIC_API_VERSION, AnthropicLlmClient, AnthropicLlmConfig,
        build_anthropic_request_json, normalize_anthropic_messages_url,
        parse_anthropic_sse_stream_with_timeout,
    };
    use crate::llm::{ChatMessage, LlmBackend, ToolCall, ToolDefinition};
    use crate::traits::{CancelToken, VoiceError};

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
    fn normalize_anthropic_url_handles_base_v1_and_full_paths() {
        assert_eq!(
            normalize_anthropic_messages_url("https://api.anthropic.com"),
            "https://api.anthropic.com/v1/messages"
        );
        assert_eq!(
            normalize_anthropic_messages_url("https://api.anthropic.com/v1/"),
            "https://api.anthropic.com/v1/messages"
        );
        assert_eq!(
            normalize_anthropic_messages_url("https://api.anthropic.com/v1/messages"),
            "https://api.anthropic.com/v1/messages"
        );
    }

    #[test]
    fn anthropic_request_maps_system_tools_and_merges_consecutive_tool_results() {
        let cfg = AnthropicLlmConfig::for_endpoint("http://127.0.0.1:8080")
            .with_model("claude-sonnet-4-5");
        let messages = vec![
            ChatMessage::system("You are Softwake."),
            ChatMessage::system("Be concise."),
            ChatMessage::user("Check status and clipboard."),
            ChatMessage::assistant_tool_calls(
                "Checking both.",
                &[
                    ToolCall {
                        id: "toolu_1".to_owned(),
                        name: "orca_status".to_owned(),
                        arguments: r#"{"verbose":true}"#.to_owned(),
                    },
                    ToolCall {
                        id: "toolu_2".to_owned(),
                        name: "clipboard_read".to_owned(),
                        arguments: "not-valid-json".to_owned(),
                    },
                ],
            ),
            ChatMessage::tool_result("toolu_1", "orca_status", "all green"),
            ChatMessage::tool_result("toolu_2", "clipboard_read", "hello"),
        ];
        let tools = vec![ToolDefinition {
            name: "orca_status".to_owned(),
            description: "Check Orca".to_owned(),
            parameters: json!({"type": "object", "properties": {}}),
        }];

        let payload = build_anthropic_request_json(&cfg, &messages, &tools);
        assert_eq!(payload["system"], "You are Softwake.\n\nBe concise.");
        assert_eq!(payload["stream"], true);
        assert_eq!(payload["max_tokens"], 2048);
        assert!(payload.get("temperature").is_none());
        assert_eq!(payload["tools"][0]["name"], "orca_status");
        assert_eq!(payload["tools"][0]["input_schema"]["type"], "object");

        let wire_msgs = payload["messages"].as_array().expect("messages array");
        assert_eq!(wire_msgs.len(), 3);
        assert_eq!(wire_msgs[0]["role"], "user");
        assert_eq!(wire_msgs[1]["role"], "assistant");
        let asst_blocks = wire_msgs[1]["content"]
            .as_array()
            .expect("assistant blocks");
        assert_eq!(asst_blocks.len(), 3);
        assert_eq!(asst_blocks[0]["type"], "text");
        assert_eq!(asst_blocks[1]["type"], "tool_use");
        assert_eq!(asst_blocks[1]["id"], "toolu_1");
        assert_eq!(asst_blocks[1]["input"]["verbose"], true);
        assert_eq!(asst_blocks[2]["type"], "tool_use");
        assert_eq!(asst_blocks[2]["input"], json!({}));

        // Consecutive tool results must be merged into ONE user message!
        assert_eq!(wire_msgs[2]["role"], "user");
        let tool_blocks = wire_msgs[2]["content"].as_array().expect("tool blocks");
        assert_eq!(tool_blocks.len(), 2);
        assert_eq!(tool_blocks[0]["type"], "tool_result");
        assert_eq!(tool_blocks[0]["tool_use_id"], "toolu_1");
        assert_eq!(tool_blocks[0]["content"], "all green");
        assert_eq!(tool_blocks[1]["type"], "tool_result");
        assert_eq!(tool_blocks[1]["tool_use_id"], "toolu_2");
        assert_eq!(tool_blocks[1]["content"], "hello");
    }

    #[test]
    fn anthropic_sse_streams_text_accumulates_tool_use_and_filters_thinking() {
        let sse = concat!(
            "event: message_start\n",
            "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_1\"}}\n\n",
            "event: ping\n",
            "data: {\"type\":\"ping\"}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"secret chain of thought\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig123\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"Let me \"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"check.\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_99\",\"name\":\"orca_status\",\"input\":{}}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"detail\\\":\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":2,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"\\\"full\\\"}\"}}\n\n",
            "event: content_block_stop\n",
            "data: {\"type\":\"content_block_stop\",\"index\":2}\n\n",
            "event: message_delta\n",
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n"
        );

        let cancel = CancelToken::new();
        let mut deltas = Vec::new();
        let out = parse_anthropic_sse_stream_with_timeout(
            sse.as_bytes(),
            &cancel,
            Duration::from_secs(5),
            &[],
            &mut |d| deltas.push(d.to_owned()),
        )
        .expect("parse anthropic sse");

        assert_eq!(deltas, vec!["Let me ", "check."]);
        assert_eq!(out.content, "Let me check.");
        assert!(!out.content.contains("secret chain of thought"));
        assert_eq!(
            out.tool_calls,
            vec![ToolCall {
                id: "toolu_99".to_owned(),
                name: "orca_status".to_owned(),
                arguments: r#"{"detail":"full"}"#.to_owned(),
            }]
        );
    }

    #[test]
    fn anthropic_client_sends_headers_and_streams_over_http() {
        let captured = Arc::new(Mutex::new(String::new()));
        let captured_srv = Arc::clone(&captured);

        let body = concat!(
            "event: content_block_start\n",
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\n",
            "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hi from Claude!\"}}\n\n",
            "event: message_stop\n",
            "data: {\"type\":\"message_stop\"}\n\n"
        );
        let http = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            *captured_srv.lock().expect("lock") = read_http_request(&mut stream);
            let _ = stream.write_all(http.as_bytes());
            let _ = stream.flush();
        });

        let cfg = AnthropicLlmConfig::for_endpoint(format!("http://{addr}"))
            .with_api_key("sk-ant-test-key");
        let mut client = AnthropicLlmClient::new(cfg);
        let cancel = CancelToken::new();
        let mut deltas = Vec::new();
        let reply = client
            .stream_chat(&[ChatMessage::user("hello")], &cancel, &mut |d| {
                deltas.push(d.to_owned());
            })
            .expect("anthropic stream");
        handle.join().expect("server");

        assert_eq!(deltas, vec!["Hi from Claude!"]);
        assert_eq!(reply, "Hi from Claude!");

        let raw = captured.lock().expect("lock").clone();
        let (headers, req_body) = raw.split_once("\r\n\r\n").unwrap_or(("", ""));
        let lower = headers.to_ascii_lowercase();
        assert!(headers.starts_with("POST /v1/messages "), "{headers}");
        assert!(lower.contains("x-api-key: sk-ant-test-key"), "{headers}");
        assert!(
            lower.contains(&format!("anthropic-version: {ANTHROPIC_API_VERSION}")),
            "{headers}"
        );
        let parsed: Value = serde_json::from_str(req_body).expect("json");
        assert_eq!(parsed["stream"], true);
    }

    #[test]
    fn anthropic_debug_redacts_api_key_and_sensitive_headers() {
        let cfg = AnthropicLlmConfig::for_endpoint("http://127.0.0.1:8080")
            .with_api_key("sk-ant-super-secret")
            .with_extra_header("x-api-key", "sk-ant-extra-secret")
            .with_extra_header("X-Custom", "visible");
        let client = AnthropicLlmClient::new(cfg.clone());
        for rendered in [format!("{cfg:?}"), format!("{client:?}")] {
            assert!(!rendered.contains("sk-ant-super-secret"), "{rendered}");
            assert!(!rendered.contains("sk-ant-extra-secret"), "{rendered}");
            assert!(rendered.contains("<redacted>"), "{rendered}");
            assert!(rendered.contains("visible"), "{rendered}");
        }
    }

    #[test]
    fn anthropic_rejects_redirects_and_cancels_stalled_sse_within_500ms() {
        // 1. Redirect rejection test (0 requests to target)
        let target_listener = TcpListener::bind("127.0.0.1:0").expect("bind target");
        let target_addr = target_listener.local_addr().expect("target addr");
        target_listener.set_nonblocking(true).expect("nonblocking");
        let target_hits = Arc::new(AtomicUsize::new(0));
        let target_hits_srv = Arc::clone(&target_hits);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_srv = Arc::clone(&stop);
        let target_handle = thread::spawn(move || {
            while !stop_srv.load(Ordering::Relaxed) {
                if target_listener.accept().is_ok() {
                    target_hits_srv.fetch_add(1, Ordering::SeqCst);
                }
                thread::sleep(Duration::from_millis(10));
            }
        });

        let redirect_listener = TcpListener::bind("127.0.0.1:0").expect("bind redirect");
        let redirect_addr = redirect_listener.local_addr().expect("redirect addr");
        let redirect_handle = thread::spawn(move || {
            let (mut stream, _) = redirect_listener.accept().expect("accept");
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let _ = read_http_request(&mut stream);
            let resp = format!(
                "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{target_addr}/leak\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        });

        let mut client = AnthropicLlmClient::new(
            AnthropicLlmConfig::for_endpoint(format!("http://{redirect_addr}"))
                .with_api_key("sk-ant-no-leak"),
        );
        let cancel = CancelToken::new();
        let err = client
            .stream_chat(&[ChatMessage::user("hi")], &cancel, &mut |_| {})
            .expect_err("redirect rejected");
        redirect_handle.join().expect("redirect server");
        stop.store(true, Ordering::Relaxed);
        target_handle.join().expect("target server");
        assert!(matches!(err, VoiceError::Llm(ref m) if m.contains("redirect")));
        assert_eq!(target_hits.load(Ordering::SeqCst), 0);

        // 2. Stalled SSE cancel < 500ms test
        let stall_listener = TcpListener::bind("127.0.0.1:0").expect("bind stall");
        let stall_addr = stall_listener.local_addr().expect("stall addr");
        let release = Arc::new(AtomicBool::new(false));
        let release_srv = Arc::clone(&release);
        let stall_handle = thread::spawn(move || {
            let (mut stream, _) = stall_listener.accept().expect("accept");
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let _ = read_http_request(&mut stream);
            let resp = concat!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                "event: content_block_start\n",
                "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
                "event: content_block_delta\n",
                "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Start\"}}\n\n"
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !release_srv.load(Ordering::Relaxed) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
        });

        let mut stall_cfg = AnthropicLlmConfig::for_endpoint(format!("http://{stall_addr}"));
        stall_cfg.read_timeout = Duration::from_secs(10);
        let mut stall_client = AnthropicLlmClient::new(stall_cfg);
        let cancel2 = CancelToken::new();
        let cancel2_trigger = cancel2.clone();
        let started_at = Arc::new(Mutex::new(None::<Instant>));
        let started_cb = Arc::clone(&started_at);

        let err2 = stall_client
            .stream_chat(&[ChatMessage::user("stall")], &cancel2, &mut |_| {
                let trigger = cancel2_trigger.clone();
                let ts = Arc::clone(&started_cb);
                thread::spawn(move || {
                    thread::sleep(Duration::from_millis(40));
                    *ts.lock().expect("lock") = Some(Instant::now());
                    trigger.cancel();
                });
            })
            .expect_err("must cancel");
        let elapsed = started_at
            .lock()
            .expect("lock")
            .expect("cancel timestamp")
            .elapsed();
        release.store(true, Ordering::Relaxed);
        stall_handle.join().expect("stall server");

        assert!(matches!(err2, VoiceError::Cancelled), "got {err2:?}");
        assert!(
            elapsed < Duration::from_millis(500),
            "cancel took too long: {elapsed:?}"
        );
    }

    #[test]
    fn anthropic_sse_error_event_propagates_and_redacts_secret() {
        let sse = concat!(
            "event: error\n",
            "data: {\"type\":\"error\",\"error\":{\"type\":\"authentication_error\",\"message\":\"bad key sk-ant-bad\"}}\n\n"
        );
        let cancel = CancelToken::new();
        let err = parse_anthropic_sse_stream_with_timeout(
            sse.as_bytes(),
            &cancel,
            Duration::from_secs(5),
            &["sk-ant-bad"],
            &mut |_| {},
        )
        .expect_err("error event fails");
        let msg = err.to_string();
        assert!(!msg.contains("sk-ant-bad"), "{msg}");
        assert!(msg.contains("<redacted>"), "{msg}");
    }

    #[test]
    fn anthropic_request_tool_choice_none_keeps_tools_and_sets_none_type() {
        use super::{DEFAULT_ANTHROPIC_MAX_TOKENS, build_anthropic_request_json_with_tool_choice};
        use crate::llm::ToolChoice;

        assert_eq!(DEFAULT_ANTHROPIC_MAX_TOKENS, 2048);
        let cfg = AnthropicLlmConfig::for_endpoint("http://127.0.0.1:8080");
        let msgs = vec![
            ChatMessage::user("check status"),
            ChatMessage::assistant_tool_calls(
                "",
                &[ToolCall {
                    id: "toolu_1".to_owned(),
                    name: "orca_status".to_owned(),
                    arguments: "{}".to_owned(),
                }],
            ),
            ChatMessage::tool_result("toolu_1", "orca_status", "ok"),
        ];
        let tools = vec![ToolDefinition {
            name: "orca_status".to_owned(),
            description: "Inspect status".to_owned(),
            parameters: json!({"type": "object", "properties": {}}),
        }];

        let auto_payload =
            build_anthropic_request_json_with_tool_choice(&cfg, &msgs, &tools, ToolChoice::Auto);
        assert!(auto_payload.get("tools").is_some());
        assert!(auto_payload.get("tool_choice").is_none());

        let none_payload =
            build_anthropic_request_json_with_tool_choice(&cfg, &msgs, &tools, ToolChoice::None);
        assert_eq!(none_payload["tools"][0]["name"], "orca_status");
        assert_eq!(none_payload["tool_choice"], json!({ "type": "none" }));

        let empty_tools_payload =
            build_anthropic_request_json_with_tool_choice(&cfg, &msgs, &[], ToolChoice::None);
        assert!(empty_tools_payload.get("tools").is_none());
        assert!(empty_tools_payload.get("tool_choice").is_none());
    }
}
