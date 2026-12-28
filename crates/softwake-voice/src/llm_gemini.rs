//! Native Google Gemini `streamGenerateContent?alt=sse` streaming LLM client
//! (`GeminiLlmClient`).
//!
//! Security invariants matching [`crate::vision`]:
//! - API key is sent strictly via the `x-goog-api-key` HTTP header (never `?key=` in URLs).
//! - `<model>` is validated via [`validate_gemini_model_id`] before URL interpolation.
//! - Manual `Debug` redacts API keys and sensitive extra headers; error strings scrub secrets.
//! - `.redirects(0)` + defensive `3xx` rejection + sub-second [`CancelToken`] polling.
//! - Thinking parts (`part.thought == true`) are strictly filtered so reasoning text is
//!   never emitted via `on_delta` or spoken aloud.

use std::collections::HashMap;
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
use crate::vision::{GEMINI_API_BASE, validate_gemini_model_id};

/// Default Google Gemini streaming LLM model identifier.
pub const DEFAULT_GEMINI_LLM_MODEL: &str = "gemini-4-neon";

/// Default maximum output tokens requested from Gemini.
pub const DEFAULT_GEMINI_MAX_OUTPUT_TOKENS: u32 = 8192;

/// Return the model-family-appropriate Gemini `generationConfig.thinkingConfig`
/// object, or `None` when `thinkingConfig` must be omitted to avoid HTTP 400.
///
/// Rules:
/// - Strips optional `models/` prefix and lowercases.
/// - Never applied to `-tts` models.
/// - Gemini 3 / Gemini 4+ (`gemini-<major>` with `major >= 3`, e.g. `gemini-4-neon`,
///   `gemini-3-flash-preview`): `{ "thinkingLevel": "low" }` (never `"minimal"` or
///   `thinkingBudget`).
/// - Gemini 2.5 (`gemini-2.5-*`): `{ "thinkingBudget": 0 }` for Flash variants,
///   `{ "thinkingBudget": 128 }` for Pro / other 2.5 variants (never `thinkingLevel`).
/// - Older (`gemini-2.0-*`, `gemini-1.5-*`) or unknown model names: `None`.
#[must_use]
pub(crate) fn gemini_thinking_config(model: &str) -> Option<Value> {
    let normalized = model.trim().to_ascii_lowercase();
    let name = normalized.strip_prefix("models/").unwrap_or(&normalized);
    if name.contains("-tts") {
        return None;
    }
    let rest = name.strip_prefix("gemini-")?;
    let version_token: String = rest
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    if version_token.is_empty() {
        return None;
    }
    let suffix = &rest[version_token.len()..];
    if !suffix.is_empty() && !suffix.starts_with('-') {
        return None;
    }
    let mut parts = version_token.split('.');
    let major: u32 = parts.next()?.parse().ok()?;
    let minor: Option<u32> = match parts.next() {
        Some(s) => Some(s.parse().ok()?),
        None => None,
    };
    if parts.next().is_some() {
        return None;
    }

    if major >= 3 {
        Some(json!({ "thinkingLevel": "low" }))
    } else if major == 2 && minor == Some(5) {
        if name.contains("flash") {
            Some(json!({ "thinkingBudget": 0 }))
        } else {
            Some(json!({ "thinkingBudget": 128 }))
        }
    } else {
        None
    }
}

/// Build the validated Gemini `streamGenerateContent?alt=sse` endpoint URL.
///
/// Never places credentials in the query string.
///
/// # Errors
///
/// Returns [`VoiceError::InvalidInput`] if `api_base` is empty or `model` fails
/// [`validate_gemini_model_id`].
pub fn build_gemini_stream_url(api_base: &str, model: &str) -> Result<String, VoiceError> {
    validate_gemini_model_id(model).map_err(VoiceError::InvalidInput)?;
    let base = api_base.trim().trim_end_matches('/');
    if base.is_empty() {
        return Err(VoiceError::InvalidInput(
            "Gemini api_base cannot be empty".to_owned(),
        ));
    }
    let base = base.strip_suffix("/v1beta").unwrap_or(base);
    Ok(format!(
        "{base}/v1beta/models/{model}:streamGenerateContent?alt=sse"
    ))
}

/// Configuration for [`GeminiLlmClient`].
#[derive(Clone)]
pub struct GeminiLlmConfig {
    /// Gemini API base URL (default: `"https://generativelanguage.googleapis.com"`).
    pub api_base: String,
    /// Gemini model identifier (default: `"gemini-4-neon"`).
    pub model: String,
    /// Optional sampling temperature (omitted from `generationConfig` when `None`).
    pub temperature: Option<f32>,
    /// Optional `maxOutputTokens` cap (default: `Some(8192)`).
    pub max_output_tokens: Option<u32>,
    /// Optional static Gemini API key sent ONLY via `x-goog-api-key` (redacted in `Debug`).
    pub api_key: Option<String>,
    /// Optional dynamic per-request credential resolver (takes precedence over `api_key`).
    pub bearer_resolver: Option<BearerResolver>,
    /// Extra HTTP headers attached to every request. Sensitive headers are redacted in `Debug`.
    pub extra_headers: Vec<(String, String)>,
    /// TCP connect timeout (default: `10 s`).
    pub connect_timeout: Duration,
    /// Overall idle read timeout while streaming SSE (default: `60 s`).
    pub read_timeout: Duration,
}

impl Default for GeminiLlmConfig {
    fn default() -> Self {
        Self {
            api_base: GEMINI_API_BASE.to_owned(),
            model: DEFAULT_GEMINI_LLM_MODEL.to_owned(),
            temperature: None,
            max_output_tokens: Some(DEFAULT_GEMINI_MAX_OUTPUT_TOKENS),
            api_key: None,
            bearer_resolver: None,
            extra_headers: Vec::new(),
            connect_timeout: Duration::from_secs(10),
            read_timeout: Duration::from_secs(60),
        }
    }
}

impl fmt::Debug for GeminiLlmConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("GeminiLlmConfig")
            .field("api_base", &self.api_base)
            .field("model", &self.model)
            .field("temperature", &self.temperature)
            .field("max_output_tokens", &self.max_output_tokens)
            .field("api_key", &self.api_key.as_ref().map(|_| "<redacted>"))
            .field(
                "bearer_resolver",
                &self.bearer_resolver.as_ref().map(|_| "<resolver>"),
            )
            .field(
                "extra_headers",
                &debug_redacted_headers(&self.extra_headers),
            )
            .field("connect_timeout", &self.connect_timeout)
            .field("read_timeout", &self.read_timeout)
            .finish()
    }
}

impl GeminiLlmConfig {
    /// Construct a configuration pointing at `api_base` with `model`.
    #[must_use]
    pub fn for_base(api_base: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            api_base: api_base.into(),
            model: model.into(),
            ..Self::default()
        }
    }

    /// Attach a static Gemini API key.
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

    /// Append an extra HTTP header.
    #[must_use]
    pub fn with_extra_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.extra_headers.push((name.into(), value.into()));
        self
    }
}

/// Provider-side metadata cached per tool call ID to preserve optional
/// `thoughtSignature` and provider-assigned call `id` across multi-step tool turns.
#[derive(Debug, Clone, Default)]
pub(crate) struct GeminiCallMeta {
    pub(crate) provider_id: Option<String>,
    pub(crate) thought_signature: Option<String>,
}

fn push_gemini_content(contents: &mut Vec<Value>, role: &'static str, mut parts: Vec<Value>) {
    if parts.is_empty() {
        return;
    }
    if let Some(last) = contents.last_mut() {
        if last.get("role").and_then(Value::as_str) == Some(role) {
            if let Some(arr) = last.get_mut("parts").and_then(Value::as_array_mut) {
                arr.append(&mut parts);
                return;
            }
        }
    }
    contents.push(json!({
        "role": role,
        "parts": parts,
    }));
}

fn parse_function_args(raw_arguments: &str) -> Value {
    match serde_json::from_str::<Value>(raw_arguments) {
        Ok(Value::Object(map)) => Value::Object(map),
        _ => Value::Object(Map::new()),
    }
}

/// Build a native Gemini `streamGenerateContent` JSON request payload from
/// Softwake [`ChatMessage`] history and [`ToolDefinition`] specs.
#[must_use]
pub fn build_gemini_request_json(
    config: &GeminiLlmConfig,
    messages: &[ChatMessage],
    tools: &[ToolDefinition],
) -> Value {
    build_gemini_request_json_with_tool_choice(config, messages, tools, ToolChoice::Auto)
}

/// Build a native Gemini `streamGenerateContent` JSON request payload with
/// explicit [`ToolChoice`] control.
#[must_use]
pub fn build_gemini_request_json_with_tool_choice(
    config: &GeminiLlmConfig,
    messages: &[ChatMessage],
    tools: &[ToolDefinition],
    tool_choice: ToolChoice,
) -> Value {
    build_gemini_request_json_with_meta(config, messages, tools, tool_choice, &HashMap::new())
}

#[allow(clippy::too_many_lines)]
fn build_gemini_request_json_with_meta(
    config: &GeminiLlmConfig,
    messages: &[ChatMessage],
    tools: &[ToolDefinition],
    tool_choice: ToolChoice,
    call_meta: &HashMap<String, GeminiCallMeta>,
) -> Value {
    let mut system_parts = Vec::new();
    let mut contents: Vec<Value> = Vec::new();
    let mut call_id_to_name: HashMap<String, String> = HashMap::new();

    for msg in messages {
        match msg.role {
            ChatRole::System => {
                let trimmed = msg.content.trim();
                if !trimmed.is_empty() {
                    system_parts.push(trimmed);
                }
            }
            ChatRole::User => {
                push_gemini_content(&mut contents, "user", vec![json!({ "text": msg.content })]);
            }
            ChatRole::Assistant => {
                let mut parts = Vec::new();
                if !msg.content.is_empty() {
                    parts.push(json!({ "text": msg.content }));
                }
                if let Some(calls) = &msg.tool_calls {
                    for call in calls {
                        call_id_to_name.insert(call.id.clone(), call.function.name.clone());

                        let mut fc = Map::new();
                        fc.insert("name".to_owned(), Value::String(call.function.name.clone()));
                        fc.insert(
                            "args".to_owned(),
                            parse_function_args(&call.function.arguments),
                        );

                        let meta = call_meta.get(&call.id);
                        if let Some(pid) = meta.and_then(|m| m.provider_id.as_deref()) {
                            fc.insert("id".to_owned(), Value::String(pid.to_owned()));
                        }

                        let mut part = Map::new();
                        part.insert("functionCall".to_owned(), Value::Object(fc));
                        if let Some(sig) = meta.and_then(|m| m.thought_signature.as_deref()) {
                            part.insert(
                                "thoughtSignature".to_owned(),
                                Value::String(sig.to_owned()),
                            );
                        }
                        parts.push(Value::Object(part));
                    }
                }
                if parts.is_empty() {
                    parts.push(json!({ "text": "" }));
                }
                push_gemini_content(&mut contents, "model", parts);
            }
            ChatRole::Tool => {
                let resolved_name = msg
                    .tool_call_id
                    .as_deref()
                    .and_then(|id| call_id_to_name.get(id).map(String::as_str))
                    .or_else(|| {
                        msg.name
                            .as_deref()
                            .map(str::trim)
                            .filter(|name| !name.is_empty())
                    })
                    .unwrap_or("unknown_tool");

                let mut fr = Map::new();
                fr.insert("name".to_owned(), Value::String(resolved_name.to_owned()));
                fr.insert("response".to_owned(), json!({ "result": msg.content }));
                if let Some(pid) = msg
                    .tool_call_id
                    .as_deref()
                    .and_then(|id| call_meta.get(id))
                    .and_then(|m| m.provider_id.as_deref())
                {
                    fr.insert("id".to_owned(), Value::String(pid.to_owned()));
                }

                push_gemini_content(
                    &mut contents,
                    "user",
                    vec![json!({ "functionResponse": Value::Object(fr) })],
                );
            }
        }
    }

    let mut payload = Map::new();
    if !system_parts.is_empty() {
        payload.insert(
            "systemInstruction".to_owned(),
            json!({
                "parts": [{ "text": system_parts.join("\n\n") }]
            }),
        );
    }
    payload.insert("contents".to_owned(), Value::Array(contents));

    if !tools.is_empty() {
        let declarations: Vec<Value> = tools
            .iter()
            .map(|tool| {
                json!({
                    "name": tool.name,
                    "description": tool.description,
                    "parameters": tool.parameters,
                })
            })
            .collect();
        payload.insert(
            "tools".to_owned(),
            json!([{ "functionDeclarations": declarations }]),
        );
        if matches!(tool_choice, ToolChoice::None) {
            payload.insert(
                "toolConfig".to_owned(),
                json!({
                    "functionCallingConfig": {
                        "mode": "NONE"
                    }
                }),
            );
        }
    }

    let mut gen_cfg = Map::new();
    if let Some(temp) = config.temperature {
        gen_cfg.insert("temperature".to_owned(), json!(temp));
    }
    if let Some(max_out) = config.max_output_tokens {
        gen_cfg.insert("maxOutputTokens".to_owned(), Value::from(max_out.max(1)));
    }
    if let Some(thinking_cfg) = gemini_thinking_config(&config.model) {
        gen_cfg.insert("thinkingConfig".to_owned(), thinking_cfg);
    }
    if !gen_cfg.is_empty() {
        payload.insert("generationConfig".to_owned(), Value::Object(gen_cfg));
    }

    Value::Object(payload)
}

#[allow(clippy::too_many_lines)]
fn parse_gemini_sse_stream_with_timeout<R: BufRead>(
    mut reader: R,
    turn_num: u64,
    call_meta: &mut HashMap<String, GeminiCallMeta>,
    cancel: &CancelToken,
    idle_timeout: Duration,
    secrets: &[&str],
    on_delta: &mut dyn FnMut(&str),
) -> Result<LlmStepOutput, VoiceError> {
    let mut line = String::new();
    let mut full_reply = String::new();
    let mut tool_calls = Vec::new();
    let mut call_idx = 0usize;
    let mut last_activity = Instant::now();
    let mut turn_thought_signature: Option<String> = None;
    let mut any_call_has_direct_signature = false;
    let mut last_finish_reason: Option<String> = None;
    let mut block_reason: Option<String> = None;
    let mut thought_parts_skipped: usize = 0;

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
        if trimmed.is_empty() || trimmed.starts_with(':') {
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
                "malformed Gemini SSE JSON chunk ({err}): {safe_data}"
            ))
        })?;

        if let Some(err_obj) = value.get("error") {
            let msg = err_obj
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown Gemini stream error");
            let safe_msg = redact_secrets(msg, secrets);
            return Err(VoiceError::Llm(format!("Gemini stream error: {safe_msg}")));
        }

        if let Some(reason) = value
            .get("promptFeedback")
            .and_then(|pf| pf.get("blockReason"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            block_reason = Some(reason.to_owned());
        }

        let first_candidate = value
            .get("candidates")
            .and_then(Value::as_array)
            .and_then(|cands| cands.first());

        if let Some(reason) = first_candidate
            .and_then(|cand| cand.get("finishReason"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            last_finish_reason = Some(reason.to_owned());
        }

        let parts = first_candidate
            .and_then(|cand| cand.get("content"))
            .and_then(|content| content.get("parts"))
            .and_then(Value::as_array);

        if let Some(parts) = parts {
            for part in parts {
                // Capture `thoughtSignature` regardless of whether Gemini attaches it to a
                // `thought` part, a `functionCall` part, or a trailing empty `text` part.
                let part_thought_signature = part
                    .get("thoughtSignature")
                    .and_then(Value::as_str)
                    .filter(|sig| !sig.is_empty())
                    .map(str::to_owned);
                if let Some(sig) = &part_thought_signature {
                    turn_thought_signature = Some(sig.clone());
                }

                // CRITICAL: Never emit Gemini thinking/reasoning text to speech!
                if part.get("thought").and_then(Value::as_bool) == Some(true) {
                    thought_parts_skipped += 1;
                    continue;
                }

                if let Some(text) = part.get("text").and_then(Value::as_str) {
                    if !text.is_empty() {
                        full_reply.push_str(text);
                        on_delta(text);
                        cancel.check()?;
                    }
                }

                if let Some(fc) = part.get("functionCall") {
                    let name = fc
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .trim()
                        .to_owned();
                    if name.is_empty() {
                        continue;
                    }
                    let arguments = fc
                        .get("args")
                        .filter(|v| !v.is_null())
                        .map_or_else(|| "{}".to_owned(), Value::to_string);
                    let provider_id = fc
                        .get("id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    let call_id = provider_id
                        .clone()
                        .unwrap_or_else(|| format!("gemini_call_{turn_num}_{call_idx}"));
                    call_idx += 1;

                    if part_thought_signature.is_some() {
                        any_call_has_direct_signature = true;
                    }
                    if provider_id.is_some() || part_thought_signature.is_some() {
                        call_meta.insert(
                            call_id.clone(),
                            GeminiCallMeta {
                                provider_id,
                                thought_signature: part_thought_signature,
                            },
                        );
                    }

                    tool_calls.push(ToolCall {
                        id: call_id,
                        name,
                        arguments,
                    });
                }
            }
        }
    }

    // If Gemini emitted `thoughtSignature` on a `thought` part or trailing empty `text`
    // part rather than directly on a `functionCall` part, preserve it on the first tool
    // call of the turn for follow-up tool replay.
    if !any_call_has_direct_signature {
        if let (Some(sig), Some(first_call)) = (turn_thought_signature, tool_calls.first()) {
            let entry = call_meta.entry(first_call.id.clone()).or_default();
            entry.thought_signature = Some(sig);
        }
    }

    cancel.check()?;
    let abnormal_finish = last_finish_reason
        .as_deref()
        .is_some_and(|reason| !reason.eq_ignore_ascii_case("STOP"));
    if full_reply.trim().is_empty()
        && tool_calls.is_empty()
        && (block_reason.is_some() || thought_parts_skipped > 0 || abnormal_finish)
    {
        let mut diag = Vec::new();
        if let Some(reason) = &last_finish_reason {
            diag.push(format!("finishReason={reason}"));
        }
        if let Some(block) = &block_reason {
            diag.push(format!("blockReason={block}"));
        }
        if thought_parts_skipped > 0 {
            diag.push(format!("thought_parts_skipped={thought_parts_skipped}"));
        }
        let safe_diag = redact_secrets(&diag.join(", "), secrets);
        return Err(VoiceError::Llm(format!(
            "Gemini returned an empty response ({safe_diag})"
        )));
    }

    Ok(LlmStepOutput {
        content: full_reply,
        tool_calls,
    })
}

/// Native Google Gemini streaming LLM client implementing [`LlmBackend`].
#[derive(Clone)]
pub struct GeminiLlmClient {
    config: GeminiLlmConfig,
    turn_counter: u64,
    call_meta: HashMap<String, GeminiCallMeta>,
}

impl fmt::Debug for GeminiLlmClient {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("GeminiLlmClient")
            .field("config", &self.config)
            .field("turn_counter", &self.turn_counter)
            .finish_non_exhaustive()
    }
}

impl GeminiLlmClient {
    /// Construct a new Gemini streaming client from `config`.
    #[must_use]
    pub fn new(config: GeminiLlmConfig) -> Self {
        Self {
            config,
            turn_counter: 0,
            call_meta: HashMap::new(),
        }
    }

    /// Borrow active client configuration.
    #[must_use]
    pub const fn config(&self) -> &GeminiLlmConfig {
        &self.config
    }
}

impl LlmBackend for GeminiLlmClient {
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

        let url = build_gemini_stream_url(&self.config.api_base, &self.config.model)?;
        let payload = build_gemini_request_json_with_meta(
            &self.config,
            messages,
            tools,
            tool_choice,
            &self.call_meta,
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

        let mut headers = Vec::with_capacity(self.config.extra_headers.len() + 3);
        headers.push(("Content-Type".to_owned(), "application/json".to_owned()));
        headers.push(("Accept".to_owned(), "text/event-stream".to_owned()));
        if let Some(key) = &api_key {
            headers.push(("x-goog-api-key".to_owned(), key.clone()));
        }
        for (name, value) in &self.config.extra_headers {
            headers.push((name.clone(), value.clone()));
        }

        let stream = post_sse_cancellable(
            &url,
            &headers,
            &body,
            &secrets,
            self.config.connect_timeout,
            self.config.read_timeout,
            cancel,
        )?;
        self.turn_counter = self.turn_counter.saturating_add(1);
        let turn_num = self.turn_counter;

        let reader = BufReader::new(stream);
        parse_gemini_sse_stream_with_timeout(
            reader,
            turn_num,
            &mut self.call_meta,
            cancel,
            self.config.read_timeout,
            &secrets,
            on_delta,
        )
    }

    fn shutdown(&mut self) {
        self.call_meta.clear();
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    use serde_json::{Value, json};

    use super::{
        GeminiLlmClient, GeminiLlmConfig, build_gemini_request_json, build_gemini_stream_url,
        parse_gemini_sse_stream_with_timeout,
    };
    use crate::llm::{ChatMessage, ChatRole, LlmBackend, ToolCall, ToolDefinition};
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
    fn gemini_url_validates_model_id_and_rejects_traversal_and_injection() {
        assert_eq!(
            build_gemini_stream_url("https://generativelanguage.googleapis.com", "gemini-4-neon")
                .expect("valid"),
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-4-neon:streamGenerateContent?alt=sse"
        );
        assert_eq!(
            build_gemini_stream_url(
                "https://generativelanguage.googleapis.com/v1beta/",
                "gemini-2.5-flash"
            )
            .expect("valid"),
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-flash:streamGenerateContent?alt=sse"
        );

        for bad in [
            "",
            "../evil",
            "gemini/foo",
            "gemini?key=leak",
            "gemini#frag",
            "gemini model",
            "gemini\nheader",
        ] {
            let err = build_gemini_stream_url("https://generativelanguage.googleapis.com", bad)
                .expect_err("must reject invalid model id");
            assert!(
                matches!(err, VoiceError::InvalidInput(_)),
                "bad model `{bad}` returned {err:?}"
            );
        }
    }

    #[test]
    fn gemini_sse_filters_thought_parts_and_collects_function_calls() {
        let sse = concat!(
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"thought\":true,\"text\":\"Internal reasoning that must never be spoken.\"}]}}]}\n\n",
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Hello \"},{\"thought\":true,\"text\":\"More secret thinking.\"}]}}]}\n\n",
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"world!\"},{\"functionCall\":{\"name\":\"orca_status\",\"args\":{\"verbose\":true}},\"thoughtSignature\":\"sig_xyz\"}]}}]}\n\n"
        );
        let cancel = CancelToken::new();
        let mut meta = HashMap::new();
        let mut deltas = Vec::new();
        let out = parse_gemini_sse_stream_with_timeout(
            sse.as_bytes(),
            1,
            &mut meta,
            &cancel,
            Duration::from_secs(5),
            &[],
            &mut |d| deltas.push(d.to_owned()),
        )
        .expect("parse gemini sse");

        assert_eq!(deltas, vec!["Hello ", "world!"]);
        assert_eq!(out.content, "Hello world!");
        assert!(!out.content.contains("Internal reasoning"));
        assert!(!out.content.contains("More secret thinking"));
        assert_eq!(
            out.tool_calls,
            vec![ToolCall {
                id: "gemini_call_1_0".to_owned(),
                name: "orca_status".to_owned(),
                arguments: r#"{"verbose":true}"#.to_owned(),
            }]
        );
        assert_eq!(
            meta.get("gemini_call_1_0")
                .and_then(|m| m.thought_signature.as_deref()),
            Some("sig_xyz")
        );
    }

    #[test]
    fn gemini_request_resolves_tool_names_merges_tool_results_and_maps_system_and_tools() {
        let mut cfg = GeminiLlmConfig::for_base("http://127.0.0.1:8080", "gemini-4-neon");
        cfg.temperature = Some(0.4);
        cfg.max_output_tokens = Some(512);

        // Second tool result intentionally omits `name` to prove lookup via prior assistant `tool_calls`.
        let mut tool_without_name = ChatMessage {
            role: ChatRole::Tool,
            content: "clipboard text".to_owned(),
            tool_calls: None,
            tool_call_id: Some("gemini_call_1_1".to_owned()),
            name: None,
        };
        assert!(tool_without_name.name.is_none());

        let messages = vec![
            ChatMessage::system("You are Softwake."),
            ChatMessage::user("Check both."),
            ChatMessage::assistant_tool_calls(
                "",
                &[
                    ToolCall {
                        id: "gemini_call_1_0".to_owned(),
                        name: "orca_status".to_owned(),
                        arguments: "{}".to_owned(),
                    },
                    ToolCall {
                        id: "gemini_call_1_1".to_owned(),
                        name: "clipboard_read".to_owned(),
                        arguments: "{}".to_owned(),
                    },
                ],
            ),
            ChatMessage::tool_result("gemini_call_1_0", "orca_status", "green"),
            std::mem::replace(&mut tool_without_name, ChatMessage::user("")),
        ];
        let tools = vec![ToolDefinition {
            name: "orca_status".to_owned(),
            description: "Inspect status".to_owned(),
            parameters: json!({"type": "object", "properties": {}}),
        }];

        let payload = build_gemini_request_json(&cfg, &messages, &tools);
        assert_eq!(
            payload["systemInstruction"]["parts"][0]["text"],
            "You are Softwake."
        );
        assert_eq!(payload["generationConfig"]["maxOutputTokens"], 512);
        assert_eq!(
            payload["tools"][0]["functionDeclarations"][0]["name"],
            "orca_status"
        );

        let contents = payload["contents"].as_array().expect("contents");
        assert_eq!(contents.len(), 3);
        assert_eq!(contents[0]["role"], "user");
        assert_eq!(contents[1]["role"], "model");
        assert_eq!(
            contents[1]["parts"][0]["functionCall"]["name"],
            "orca_status"
        );
        assert_eq!(
            contents[1]["parts"][1]["functionCall"]["name"],
            "clipboard_read"
        );

        // Consecutive tool results merged into ONE user turn with exact function names resolved!
        assert_eq!(contents[2]["role"], "user");
        let fr_parts = contents[2]["parts"].as_array().expect("fr parts");
        assert_eq!(fr_parts.len(), 2);
        assert_eq!(fr_parts[0]["functionResponse"]["name"], "orca_status");
        assert_eq!(
            fr_parts[0]["functionResponse"]["response"]["result"],
            "green"
        );
        assert_eq!(fr_parts[1]["functionResponse"]["name"], "clipboard_read");
        assert_eq!(
            fr_parts[1]["functionResponse"]["response"]["result"],
            "clipboard text"
        );
    }

    #[test]
    fn gemini_client_sends_key_only_in_header_and_preserves_thought_signature_on_roundtrip() {
        let captured = Arc::new(Mutex::new(Vec::<String>::new()));
        let captured_srv = Arc::clone(&captured);

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let handle = thread::spawn(move || {
            for turn in 0..2 {
                let (mut stream, _) = listener.accept().expect("accept");
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let req = read_http_request(&mut stream);
                captured_srv.lock().expect("lock").push(req);

                let body = if turn == 0 {
                    "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"name\":\"orca_status\",\"args\":{}},\"thoughtSignature\":\"sig_roundtrip_1\"}]}}]}\n\n"
                } else {
                    "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"All green!\"}]}}]}\n\n"
                };
                let http = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(http.as_bytes());
                let _ = stream.flush();
            }
        });

        let cfg = GeminiLlmConfig::for_base(format!("http://{addr}"), "gemini-4-neon")
            .with_api_key("AIza-secret-header-only");
        let mut client = GeminiLlmClient::new(cfg);
        let cancel = CancelToken::new();

        let step1 = client
            .stream_chat_with_tools(&[ChatMessage::user("status")], &[], &cancel, &mut |_| {})
            .expect("step 1");
        assert_eq!(step1.tool_calls.len(), 1);
        let call = &step1.tool_calls[0];

        let history = vec![
            ChatMessage::user("status"),
            ChatMessage::assistant_tool_calls("", &step1.tool_calls),
            ChatMessage::tool_result(&call.id, &call.name, "ok"),
        ];
        let step2 = client
            .stream_chat_with_tools(&history, &[], &cancel, &mut |_| {})
            .expect("step 2");
        handle.join().expect("server");

        assert_eq!(step2.content, "All green!");

        let reqs = captured.lock().expect("lock");
        let (h0, _) = reqs[0].split_once("\r\n\r\n").unwrap_or(("", ""));
        let first_line = h0.lines().next().unwrap_or("");
        assert!(
            first_line
                .starts_with("POST /v1beta/models/gemini-4-neon:streamGenerateContent?alt=sse "),
            "{first_line}"
        );
        assert!(
            !first_line.contains("key="),
            "API key must NEVER appear in URL: {first_line}"
        );
        assert!(
            h0.to_ascii_lowercase()
                .contains("x-goog-api-key: aiza-secret-header-only"),
            "{h0}"
        );

        let (_, body1) = reqs[1].split_once("\r\n\r\n").unwrap_or(("", ""));
        let parsed1: Value = serde_json::from_str(body1).expect("step 2 json");
        assert_eq!(
            parsed1["contents"][1]["parts"][0]["thoughtSignature"],
            "sig_roundtrip_1"
        );
    }

    #[test]
    fn gemini_debug_redacts_api_key_and_rejects_redirects_and_stalled_sse() {
        let cfg = GeminiLlmConfig::for_base("http://127.0.0.1:8080", "gemini-4-neon")
            .with_api_key("AIza-super-secret")
            .with_extra_header("x-goog-api-key", "AIza-extra-secret");
        let client = GeminiLlmClient::new(cfg.clone());
        for rendered in [format!("{cfg:?}"), format!("{client:?}")] {
            assert!(!rendered.contains("AIza-super-secret"), "{rendered}");
            assert!(!rendered.contains("AIza-extra-secret"), "{rendered}");
            assert!(rendered.contains("<redacted>"), "{rendered}");
        }

        // Redirect rejection test (0 requests to Location target)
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
                "HTTP/1.1 302 Found\r\nLocation: http://{target_addr}/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        });

        let mut redir_client = GeminiLlmClient::new(
            GeminiLlmConfig::for_base(format!("http://{redirect_addr}"), "gemini-4-neon")
                .with_api_key("AIza-no-leak"),
        );
        let cancel = CancelToken::new();
        let err = redir_client
            .stream_chat(&[ChatMessage::user("hi")], &cancel, &mut |_| {})
            .expect_err("redirect rejected");
        redirect_handle.join().expect("redirect server");
        stop.store(true, Ordering::Relaxed);
        target_handle.join().expect("target server");
        assert!(matches!(err, VoiceError::Llm(ref m) if m.contains("redirect")));
        assert_eq!(target_hits.load(Ordering::SeqCst), 0);

        // Stalled SSE cancel < 500ms test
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
                "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Hello\"}]}}]}\n\n"
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
            let deadline = Instant::now() + Duration::from_secs(5);
            while !release_srv.load(Ordering::Relaxed) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
        });

        let mut stall_cfg =
            GeminiLlmConfig::for_base(format!("http://{stall_addr}"), "gemini-4-neon");
        stall_cfg.read_timeout = Duration::from_secs(10);
        let mut stall_client = GeminiLlmClient::new(stall_cfg);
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
    fn gemini_preserves_thought_signature_from_thought_part_and_trailing_empty_text_part() {
        // Case 1: thoughtSignature emitted on a `thought: true` part before `functionCall`
        let sse_on_thought = concat!(
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"thought\":true,\"text\":\"Secret plan\",\"thoughtSignature\":\"sig_from_thought\"}]}}]}\n\n",
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"name\":\"orca_status\",\"args\":{}}}]}}]}\n\n"
        );
        let cancel = CancelToken::new();
        let mut meta1 = HashMap::new();
        let mut deltas1 = Vec::new();
        let out1 = parse_gemini_sse_stream_with_timeout(
            sse_on_thought.as_bytes(),
            1,
            &mut meta1,
            &cancel,
            Duration::from_secs(5),
            &[],
            &mut |d| deltas1.push(d.to_owned()),
        )
        .expect("parse thought-part signature");

        assert!(deltas1.is_empty(), "thought text must never be emitted");
        assert_eq!(out1.content, "");
        assert_eq!(out1.tool_calls.len(), 1);
        assert_eq!(
            meta1
                .get(&out1.tool_calls[0].id)
                .and_then(|m| m.thought_signature.as_deref()),
            Some("sig_from_thought")
        );

        // Case 2: thoughtSignature emitted on a trailing empty `text` part after `functionCall`
        // (full roundtrip verifying follow-up tool request replays `thoughtSignature`).
        let captured = Arc::new(Mutex::new(Vec::<String>::new()));
        let captured_srv = Arc::clone(&captured);

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = thread::spawn(move || {
            for turn in 0..2 {
                let (mut stream, _) = listener.accept().expect("accept");
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let req = read_http_request(&mut stream);
                captured_srv.lock().expect("lock").push(req);

                let body = if turn == 0 {
                    concat!(
                        "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"thought\":true,\"text\":\"Let me check.\"}]}}]}\n\n",
                        "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"name\":\"orca_status\",\"args\":{}}}]}}]}\n\n",
                        "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"\",\"thoughtSignature\":\"sig_trailing_empty_text\"}]}}]}\n\n"
                    )
                } else {
                    "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Done.\"}]}}]}\n\n"
                };
                let http = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(http.as_bytes());
                let _ = stream.flush();
            }
        });

        let cfg = GeminiLlmConfig::for_base(format!("http://{addr}"), "gemini-4-neon")
            .with_api_key("AIza-test-sig");
        let mut client = GeminiLlmClient::new(cfg);

        let step1 = client
            .stream_chat_with_tools(&[ChatMessage::user("status")], &[], &cancel, &mut |_| {})
            .expect("step 1");
        assert_eq!(step1.tool_calls.len(), 1);
        assert_eq!(step1.content, "");

        let call = &step1.tool_calls[0];
        let history = vec![
            ChatMessage::user("status"),
            ChatMessage::assistant_tool_calls("", &step1.tool_calls),
            ChatMessage::tool_result(&call.id, &call.name, "healthy"),
        ];
        let step2 = client
            .stream_chat_with_tools(&history, &[], &cancel, &mut |_| {})
            .expect("step 2");
        server.join().expect("server");
        assert_eq!(step2.content, "Done.");

        let reqs = captured.lock().expect("lock");
        let (_, body1) = reqs[1].split_once("\r\n\r\n").unwrap_or(("", ""));
        let parsed1: Value = serde_json::from_str(body1).expect("step 2 json");
        assert_eq!(
            parsed1["contents"][1]["parts"][0]["thoughtSignature"],
            "sig_trailing_empty_text"
        );
    }

    #[test]
    fn gemini_thinking_config_matches_model_families_and_skips_tts_and_legacy() {
        use super::{DEFAULT_GEMINI_MAX_OUTPUT_TOKENS, gemini_thinking_config};

        assert_eq!(DEFAULT_GEMINI_MAX_OUTPUT_TOKENS, 8192);
        assert_eq!(
            gemini_thinking_config("gemini-4-neon"),
            Some(json!({ "thinkingLevel": "low" }))
        );
        assert_eq!(
            gemini_thinking_config("models/Gemini-4-Neon"),
            Some(json!({ "thinkingLevel": "low" }))
        );
        assert_eq!(
            gemini_thinking_config("gemini-3-flash-preview"),
            Some(json!({ "thinkingLevel": "low" }))
        );
        assert_eq!(
            gemini_thinking_config("gemini-2.5-flash"),
            Some(json!({ "thinkingBudget": 0 }))
        );
        assert_eq!(
            gemini_thinking_config("gemini-2.5-flash-lite"),
            Some(json!({ "thinkingBudget": 0 }))
        );
        assert_eq!(
            gemini_thinking_config("gemini-2.5-pro"),
            Some(json!({ "thinkingBudget": 128 }))
        );
        assert_eq!(gemini_thinking_config("gemini-2.5-flash-preview-tts"), None);
        assert_eq!(gemini_thinking_config("gemini-3-tts"), None);
        assert_eq!(gemini_thinking_config("gemini-2.0-flash"), None);
        assert_eq!(gemini_thinking_config("gemini-1.5-pro"), None);
        assert_eq!(gemini_thinking_config("custom-model"), None);
        assert_eq!(gemini_thinking_config("gemini-3foo"), None);
        assert_eq!(gemini_thinking_config("gemini-2.5bar"), None);
        assert_eq!(gemini_thinking_config("gemini-2.5.1-flash"), None);
        assert_eq!(gemini_thinking_config("gemini-2."), None);
    }

    #[test]
    fn gemini_request_emits_thinking_config_and_tool_choice_none_mode() {
        use super::build_gemini_request_json_with_tool_choice;
        use crate::llm::ToolChoice;

        let cfg = GeminiLlmConfig::for_base("http://127.0.0.1:8080", "gemini-4-neon");
        let tools = vec![ToolDefinition {
            name: "orca_status".to_owned(),
            description: "Inspect status".to_owned(),
            parameters: json!({"type": "object", "properties": {}}),
        }];
        let msgs = vec![ChatMessage::user("hi")];

        let auto_payload =
            build_gemini_request_json_with_tool_choice(&cfg, &msgs, &tools, ToolChoice::Auto);
        assert_eq!(auto_payload["generationConfig"]["maxOutputTokens"], 8192);
        assert_eq!(
            auto_payload["generationConfig"]["thinkingConfig"],
            json!({ "thinkingLevel": "low" })
        );
        assert!(auto_payload.get("toolConfig").is_none());

        let none_payload =
            build_gemini_request_json_with_tool_choice(&cfg, &msgs, &tools, ToolChoice::None);
        assert_eq!(
            none_payload["tools"][0]["functionDeclarations"][0]["name"],
            "orca_status"
        );
        assert_eq!(
            none_payload["toolConfig"]["functionCallingConfig"]["mode"],
            "NONE"
        );

        // Older 2.0 model omits thinkingConfig completely.
        let legacy_cfg = GeminiLlmConfig::for_base("http://127.0.0.1:8080", "gemini-2.0-flash");
        let legacy_payload = build_gemini_request_json(&legacy_cfg, &msgs, &[]);
        assert!(
            legacy_payload["generationConfig"]
                .get("thinkingConfig")
                .is_none()
        );
    }

    #[test]
    fn gemini_sse_reports_diagnostics_on_max_tokens_thought_only_and_block_reason() {
        let cancel = CancelToken::new();
        let mut meta = HashMap::new();

        // 1. Thought-only MAX_TOKENS exhaustion must error with diagnostics.
        let sse_max = "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"thought\":true,\"text\":\"Long reasoning...\"}]},\"finishReason\":\"MAX_TOKENS\"}]}\n\n";
        let err_max = parse_gemini_sse_stream_with_timeout(
            sse_max.as_bytes(),
            1,
            &mut meta,
            &cancel,
            Duration::from_secs(5),
            &["AIza-secret"],
            &mut |_| {},
        )
        .expect_err("thought-only MAX_TOKENS must fail");
        let msg_max = err_max.to_string();
        assert!(msg_max.contains("MAX_TOKENS"), "{msg_max}");
        assert!(msg_max.contains("thought_parts_skipped=1"), "{msg_max}");

        // 2. promptFeedback.blockReason with empty response must error with blockReason.
        let sse_block = "data: {\"promptFeedback\":{\"blockReason\":\"SAFETY\"}}\n\n";
        let err_block = parse_gemini_sse_stream_with_timeout(
            sse_block.as_bytes(),
            2,
            &mut meta,
            &cancel,
            Duration::from_secs(5),
            &[],
            &mut |_| {},
        )
        .expect_err("blocked response must fail");
        let msg_block = err_block.to_string();
        assert!(msg_block.contains("blockReason=SAFETY"), "{msg_block}");
    }
}
