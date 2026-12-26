//! xAI `grok-voice-latest` realtime Speech-to-Speech (S2S) WebSocket protocol
//! and mockable socket boundary.
//!
//! All protocol builders, event parsers, PCM helpers, and the [`S2sSocket`] /
//! [`XaiS2sSession`] abstraction compile unconditionally so unit and E2E tests
//! run deterministically offline. The live `tungstenite` connector compiles
//! behind the `xai-s2s` Cargo feature.

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::VoiceError;

/// Default xAI realtime voice model alias.
pub const XAI_S2S_MODEL_DEFAULT: &str = "grok-voice-latest";

/// Capture sample rate sent to xAI (`16 kHz` linear PCM16 LE).
pub const XAI_S2S_INPUT_RATE_HZ: u32 = 16_000;

/// Playback sample rate received from xAI (`24 kHz` linear PCM16 LE).
pub const XAI_S2S_OUTPUT_RATE_HZ: u32 = 24_000;

/// Default xAI S2S voice.
pub const XAI_S2S_DEFAULT_VOICE: &str = "eve";

/// Supported xAI S2S voice roster (case-insensitive on input).
pub const XAI_S2S_VOICES: &[&str] = &["eve", "ara", "leo", "rex", "sal"];

/// Default output speech speed.
pub const XAI_S2S_DEFAULT_SPEED: f64 = 1.0;

/// Minimum clamped output speech speed.
pub const XAI_S2S_MIN_SPEED: f64 = 0.7;

/// Maximum clamped output speech speed.
pub const XAI_S2S_MAX_SPEED: f64 = 1.5;

/// Character cap for `session.update` instructions.
pub const XAI_S2S_INSTRUCTIONS_MAX_CHARS: usize = 8_000;

/// Underlying TCP socket read timeout so outbound mic frames and cancel/shutdown
/// signals are serviced with <15 ms latency.
pub const XAI_S2S_READ_TIMEOUT_MS: u64 = 15;

/// Tool definition advertised to xAI realtime S2S in `session.update`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RealtimeToolDef {
    /// Unique tool name exposed to the model.
    pub name: String,
    /// Concise description of what the tool does.
    pub description: String,
    /// JSON Schema describing the tool's object parameters.
    pub parameters: serde_json::Value,
}

impl RealtimeToolDef {
    /// Construct a [`RealtimeToolDef`] directly from a [`softwake_tools::ToolSpec`].
    #[must_use]
    pub fn from_tool_spec(spec: &softwake_tools::ToolSpec) -> Self {
        Self {
            name: spec.name.clone(),
            description: spec.description.clone(),
            parameters: spec.parameters.clone(),
        }
    }
}

impl From<&softwake_tools::ToolSpec> for RealtimeToolDef {
    fn from(spec: &softwake_tools::ToolSpec) -> Self {
        Self::from_tool_spec(spec)
    }
}

/// Parsed server event from the xAI realtime S2S WebSocket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VoiceAgentEvent {
    /// Decoded 24 kHz PCM16 LE assistant audio chunk.
    OutputAudioDelta(Vec<u8>),
    /// Assistant finished streaming audio for the current response.
    OutputAudioDone,
    /// Incremental assistant transcript fragment.
    TranscriptDelta(String),
    /// Final assistant transcript for the current response.
    TranscriptDone(String),
    /// Server VAD detected the user began speaking.
    SpeechStarted,
    /// Server VAD detected the user stopped speaking.
    SpeechStopped,
    /// Completed user input speech transcript.
    InputTranscript(String),
    /// Model requested a function/tool invocation.
    FunctionCall {
        /// Provider-assigned call identifier echoed back in `function_call_output`.
        call_id: String,
        /// Registered tool name requested by the model.
        name: String,
        /// Raw JSON-encoded arguments payload.
        arguments: String,
    },
    /// Current model response finished (or completed cancellation).
    ResponseDone,
    /// Server acknowledged `session.update`.
    SessionUpdated,
    /// Server error payload.
    Error(String),
    /// Ping, unknown, or ignored control event.
    Ignored,
}

/// Raw WebSocket frame delivered by [`S2sSocket::try_read_frame`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum S2sFrame {
    /// UTF-8 JSON event frame.
    Text(String),
    /// Binary PCM audio frame.
    Binary(Vec<u8>),
}

/// Mockable WebSocket transport backing [`XaiS2sSession`].
pub trait S2sSocket: Send + 'static {
    /// Send a UTF-8 JSON text frame.
    ///
    /// # Errors
    ///
    /// Returns [`VoiceError::S2s`] on socket send failure.
    fn send_text(&mut self, payload: &str) -> Result<(), VoiceError>;

    /// Attempt to read the next frame with a short (~15 ms) timeout.
    ///
    /// Returns `Ok(None)` when no frame arrived before the timeout.
    ///
    /// # Errors
    ///
    /// Returns [`VoiceError::S2s`] when the socket closes or errors fatally.
    fn try_read_frame(&mut self) -> Result<Option<S2sFrame>, VoiceError>;

    /// Gracefully close the underlying WebSocket.
    fn close(self: Box<Self>);
}

/// Factory opening [`S2sSocket`] connections (mockable for offline tests).
pub trait S2sConnector: Send + Sync + 'static {
    /// Open a realtime S2S socket authenticated with `bearer`.
    ///
    /// # Errors
    ///
    /// Returns [`VoiceError::S2s`] if URL construction, handshake, or TLS fails.
    fn connect(
        &self,
        api_base: &str,
        bearer: &str,
        model: &str,
    ) -> Result<Box<dyn S2sSocket>, VoiceError>;
}

/// Validate an xAI S2S voice name case-insensitively and return its canonical
/// lowercase spelling (`"eve"`, `"ara"`, `"leo"`, `"rex"`, or `"sal"`).
///
/// # Errors
///
/// Returns [`VoiceError::InvalidInput`] if `voice` is not in [`XAI_S2S_VOICES`].
pub fn validate_xai_voice(voice: &str) -> Result<String, VoiceError> {
    let trimmed = voice.trim();
    if trimmed.is_empty() {
        return Ok(XAI_S2S_DEFAULT_VOICE.to_owned());
    }
    for &candidate in XAI_S2S_VOICES {
        if trimmed.eq_ignore_ascii_case(candidate) {
            return Ok(candidate.to_owned());
        }
    }
    Err(VoiceError::InvalidInput(format!(
        "unknown xAI voice `{trimmed}` (expected one of: {})",
        XAI_S2S_VOICES.join(", ")
    )))
}

/// Clamp S2S output speed into `0.7..=1.5` (falling back to `1.0` for NaN).
#[must_use]
pub fn clamp_s2s_speed(speed: f64) -> f64 {
    if !speed.is_finite() {
        return XAI_S2S_DEFAULT_SPEED;
    }
    speed.clamp(XAI_S2S_MIN_SPEED, XAI_S2S_MAX_SPEED)
}

/// Truncate `instructions` safely on UTF-8 char boundaries to at most `max_chars`.
#[must_use]
pub fn clip_s2s_instructions(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_owned();
    }
    trimmed.chars().take(max_chars).collect()
}

/// Build `wss://api.x.ai/v1/realtime?model=grok-voice-latest` from `api_base` and `model`.
///
/// # Errors
///
/// Returns [`VoiceError::InvalidInput`] on unsupported scheme or blank/hostile model ID.
pub fn xai_realtime_url(api_base: &str, model: &str) -> Result<String, VoiceError> {
    let base = api_base.trim().trim_end_matches('/');
    let (scheme, rest) = if let Some(rest) = base.strip_prefix("https://") {
        ("wss", rest)
    } else if let Some(rest) = base.strip_prefix("http://") {
        ("ws", rest)
    } else if let Some(rest) = base.strip_prefix("wss://") {
        ("wss", rest)
    } else if let Some(rest) = base.strip_prefix("ws://") {
        ("ws", rest)
    } else {
        return Err(VoiceError::InvalidInput(format!(
            "unsupported xAI API base URL scheme: `{base}`"
        )));
    };
    let model = model.trim();
    if model.is_empty() {
        return Err(VoiceError::InvalidInput(
            "xAI S2S model cannot be empty".to_owned(),
        ));
    }
    if !model
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' || ch == '.')
    {
        return Err(VoiceError::InvalidInput(format!(
            "invalid xAI S2S model identifier: `{model}`"
        )));
    }
    Ok(format!("{scheme}://{rest}/realtime?model={model}"))
}

/// Build the initial `session.update` JSON payload for `grok-voice-latest` without tools.
#[must_use]
pub fn session_update_json(voice: &str, instructions: &str, speed: f64) -> String {
    session_update_json_with_tools(voice, instructions, speed, &[])
}

/// Build the `session.update` JSON payload for `grok-voice-latest`, always
/// including `"tools"` (with `[]` when empty so live updates clear previously
/// registered tools) and `"tool_choice": "auto"` when tools are present.
#[must_use]
pub fn session_update_json_with_tools(
    voice: &str,
    instructions: &str,
    speed: f64,
    tools: &[RealtimeToolDef],
) -> String {
    let canonical_voice =
        validate_xai_voice(voice).unwrap_or_else(|_| XAI_S2S_DEFAULT_VOICE.to_owned());
    let clipped = clip_s2s_instructions(instructions, XAI_S2S_INSTRUCTIONS_MAX_CHARS);
    let mut session = json!({
        "voice": canonical_voice,
        "instructions": clipped,
        "turn_detection": { "type": "server_vad" },
        "reasoning": { "effort": "none" },
        "audio": {
            "input": {
                "format": { "type": "audio/pcm", "rate": XAI_S2S_INPUT_RATE_HZ },
                "transport": "json"
            },
            "output": {
                "format": { "type": "audio/pcm", "rate": XAI_S2S_OUTPUT_RATE_HZ },
                "transport": "json",
                "speed": clamp_s2s_speed(speed)
            }
        }
    });

    let tool_values: Vec<Value> = tools
        .iter()
        .map(|tool| {
            json!({
                "type": "function",
                "name": tool.name,
                "description": tool.description,
                "parameters": tool.parameters,
            })
        })
        .collect();
    if let Some(obj) = session.as_object_mut() {
        obj.insert("tools".to_owned(), Value::Array(tool_values));
        if !tools.is_empty() {
            obj.insert("tool_choice".to_owned(), Value::String("auto".to_owned()));
        }
    }

    json!({
        "type": "session.update",
        "session": session
    })
    .to_string()
}

/// Encode mono `i16` samples as standard base64 little-endian PCM16.
#[must_use]
pub fn encode_pcm16_base64(samples: &[i16]) -> String {
    B64.encode(pcm16_le_bytes(samples))
}

/// Build an `input_audio_buffer.append` frame from little-endian 16 kHz PCM16 bytes.
#[must_use]
pub fn append_audio_json(pcm16_le: &[u8]) -> String {
    json!({
        "type": "input_audio_buffer.append",
        "audio": B64.encode(pcm16_le)
    })
    .to_string()
}

/// Build a `response.cancel` client event frame.
#[must_use]
pub fn response_cancel_json() -> String {
    json!({ "type": "response.cancel" }).to_string()
}

/// Build a user `conversation.item.create` frame for a typed text turn.
#[must_use]
pub fn text_turn_item_json(text: &str) -> String {
    json!({
        "type": "conversation.item.create",
        "item": {
            "type": "message",
            "role": "user",
            "content": [{ "type": "input_text", "text": text }]
        }
    })
    .to_string()
}

/// Build a `conversation.item.create` frame returning a `function_call_output` to xAI.
#[must_use]
pub fn function_call_output_item_json(call_id: &str, output: &str) -> String {
    json!({
        "type": "conversation.item.create",
        "item": {
            "type": "function_call_output",
            "call_id": call_id,
            "output": output
        }
    })
    .to_string()
}

/// Build a `response.create` frame to trigger a reply after a typed text turn.
#[must_use]
pub fn response_create_json() -> String {
    json!({ "type": "response.create" }).to_string()
}

/// Encode mono `i16` samples as little-endian bytes.
#[must_use]
pub fn pcm16_le_bytes(samples: &[i16]) -> Vec<u8> {
    let mut out = Vec::with_capacity(samples.len() * 2);
    for sample in samples {
        out.extend_from_slice(&sample.to_le_bytes());
    }
    out
}

/// Decode little-endian PCM16 bytes into normalized `f32` samples in `[-1.0, 1.0]`.
#[must_use]
pub fn pcm16_le_to_f32(bytes: &[u8]) -> Vec<f32> {
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.chunks_exact(2) {
        let sample = i16::from_le_bytes([pair[0], pair[1]]);
        out.push(f32::from(sample) / 32_768.0);
    }
    out
}

/// Convert normalized `f32` samples in `[-1.0, 1.0]` to clamped `i16` samples.
#[must_use]
pub fn f32_to_pcm16_samples(samples: &[f32]) -> Vec<i16> {
    let mut out = Vec::with_capacity(samples.len());
    for &s in samples {
        #[allow(
            clippy::cast_possible_truncation,
            reason = "clamped f32 scaled by 32767.0 fits in i16"
        )]
        let q = (s.clamp(-1.0, 1.0) * 32_767.0).round() as i16;
        out.push(q);
    }
    out
}

/// Whether a server `error` message is a benign `response.cancel` race.
#[must_use]
pub fn is_benign_cancel_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("no active response") || lower.contains("cancellation failed")
}

fn parse_function_call_fields(obj: &Value) -> VoiceAgentEvent {
    let call_id = obj
        .get("call_id")
        .and_then(Value::as_str)
        .map_or("", str::trim);
    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .map_or("", str::trim);
    if call_id.is_empty() || name.is_empty() {
        return VoiceAgentEvent::Ignored;
    }
    let arguments = obj
        .get("arguments")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    VoiceAgentEvent::FunctionCall {
        call_id: call_id.to_owned(),
        name: name.to_owned(),
        arguments,
    }
}

/// Decode one WebSocket text JSON frame into a [`VoiceAgentEvent`].
///
/// # Errors
///
/// Returns [`VoiceError::S2s`] if the payload is not valid JSON, lacks `"type"`,
/// or contains invalid base64 on an audio delta frame.
pub fn parse_voice_agent_event(payload: &str) -> Result<VoiceAgentEvent, VoiceError> {
    let value: Value = serde_json::from_str(payload)
        .map_err(|err| VoiceError::S2s(format!("invalid S2S JSON frame: {err}")))?;
    let kind = value
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| VoiceError::S2s("S2S frame missing string `type`".to_owned()))?;

    Ok(match kind {
        "response.output_audio.delta" | "response.audio.delta" => {
            let delta = value
                .get("delta")
                .and_then(Value::as_str)
                .ok_or_else(|| VoiceError::S2s("audio delta missing `delta`".to_owned()))?;
            if delta.is_empty() {
                return Ok(VoiceAgentEvent::Ignored);
            }
            let bytes = B64
                .decode(delta.trim())
                .map_err(|err| VoiceError::S2s(format!("invalid base64 audio delta: {err}")))?;
            if bytes.is_empty() {
                VoiceAgentEvent::Ignored
            } else {
                VoiceAgentEvent::OutputAudioDelta(bytes)
            }
        }
        "response.output_audio.done" | "response.audio.done" => VoiceAgentEvent::OutputAudioDone,
        "response.output_audio_transcript.delta" | "response.audio_transcript.delta" => {
            let text = value
                .get("delta")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if text.is_empty() {
                VoiceAgentEvent::Ignored
            } else {
                VoiceAgentEvent::TranscriptDelta(text)
            }
        }
        "response.output_audio_transcript.done" | "response.audio_transcript.done" => {
            let text = value
                .get("transcript")
                .or_else(|| value.get("delta"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            VoiceAgentEvent::TranscriptDone(text)
        }
        "input_audio_buffer.speech_started" => VoiceAgentEvent::SpeechStarted,
        "input_audio_buffer.speech_stopped" => VoiceAgentEvent::SpeechStopped,
        "conversation.item.input_audio_transcription.completed" => {
            let text = value
                .get("transcript")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned();
            if text.is_empty() {
                VoiceAgentEvent::Ignored
            } else {
                VoiceAgentEvent::InputTranscript(text)
            }
        }
        "response.function_call_arguments.done" => parse_function_call_fields(&value),
        "response.output_item.done" => {
            let Some(item) = value.get("item") else {
                return Ok(VoiceAgentEvent::Ignored);
            };
            let is_completed_call = item.get("type").and_then(Value::as_str)
                == Some("function_call")
                && item.get("status").and_then(Value::as_str) == Some("completed");
            if is_completed_call {
                parse_function_call_fields(item)
            } else {
                VoiceAgentEvent::Ignored
            }
        }
        "response.done" => VoiceAgentEvent::ResponseDone,
        "session.updated" => VoiceAgentEvent::SessionUpdated,
        "error" => {
            let message = value
                .get("error")
                .and_then(|err| {
                    err.get("message")
                        .and_then(Value::as_str)
                        .or_else(|| err.as_str())
                })
                .or_else(|| value.get("message").and_then(Value::as_str))
                .unwrap_or("xAI voice agent error")
                .to_owned();
            VoiceAgentEvent::Error(message)
        }
        _ => VoiceAgentEvent::Ignored,
    })
}

/// High-level xAI realtime S2S session over any [`S2sSocket`].
pub struct XaiS2sSession {
    socket: Box<dyn S2sSocket>,
}

impl XaiS2sSession {
    /// Wrap an already-connected [`S2sSocket`].
    #[must_use]
    pub fn new(socket: Box<dyn S2sSocket>) -> Self {
        Self { socket }
    }

    /// Connect using `connector` and immediately send `session.update` without tools.
    ///
    /// # Errors
    ///
    /// Propagates connection or initial `session.update` send errors.
    pub fn connect_and_init<C: S2sConnector + ?Sized>(
        connector: &C,
        api_base: &str,
        bearer: &str,
        model: &str,
        voice: &str,
        instructions: &str,
        speed: f64,
    ) -> Result<Self, VoiceError> {
        Self::connect_and_init_with_tools(
            connector,
            api_base,
            bearer,
            model,
            voice,
            instructions,
            speed,
            &[],
        )
    }

    /// Connect using `connector` and immediately send `session.update` with tool definitions.
    ///
    /// # Errors
    ///
    /// Propagates connection or initial `session.update` send errors.
    #[allow(clippy::too_many_arguments)]
    pub fn connect_and_init_with_tools<C: S2sConnector + ?Sized>(
        connector: &C,
        api_base: &str,
        bearer: &str,
        model: &str,
        voice: &str,
        instructions: &str,
        speed: f64,
        tools: &[RealtimeToolDef],
    ) -> Result<Self, VoiceError> {
        let socket = connector.connect(api_base, bearer, model)?;
        let mut session = Self::new(socket);
        session.send_session_update_with_tools(voice, instructions, speed, tools)?;
        Ok(session)
    }

    /// Send `session.update` configuring voice, soul instructions, VAD, and PCM rates.
    ///
    /// # Errors
    ///
    /// Returns [`VoiceError::S2s`] on socket failure.
    pub fn send_session_update(
        &mut self,
        voice: &str,
        instructions: &str,
        speed: f64,
    ) -> Result<(), VoiceError> {
        self.send_session_update_with_tools(voice, instructions, speed, &[])
    }

    /// Send `session.update` configuring voice, instructions, VAD, PCM rates, and function tools.
    ///
    /// # Errors
    ///
    /// Returns [`VoiceError::S2s`] on socket failure.
    pub fn send_session_update_with_tools(
        &mut self,
        voice: &str,
        instructions: &str,
        speed: f64,
        tools: &[RealtimeToolDef],
    ) -> Result<(), VoiceError> {
        let payload = session_update_json_with_tools(voice, instructions, speed, tools);
        self.socket.send_text(&payload)
    }

    /// Append one 16 kHz mono PCM16 chunk to the server input audio buffer.
    ///
    /// # Errors
    ///
    /// Returns [`VoiceError::S2s`] on socket failure.
    pub fn append_pcm16(&mut self, samples: &[i16]) -> Result<(), VoiceError> {
        if samples.is_empty() {
            return Ok(());
        }
        let bytes = pcm16_le_bytes(samples);
        let payload = append_audio_json(&bytes);
        self.socket.send_text(&payload)
    }

    /// Send a typed user text turn (`conversation.item.create` + `response.create`).
    ///
    /// # Errors
    ///
    /// Returns [`VoiceError::S2s`] on socket failure.
    pub fn send_text_turn(&mut self, text: &str) -> Result<(), VoiceError> {
        self.socket.send_text(&text_turn_item_json(text))?;
        self.socket.send_text(&response_create_json())
    }

    /// Append a `function_call_output` conversation item WITHOUT sending `response.create`.
    ///
    /// Used when an in-flight tool call is cancelled mid-session (e.g. playback
    /// barge-in or a new user text turn) so xAI's conversation history remains
    /// protocol-balanced without interrupting the user's new utterance.
    ///
    /// # Errors
    ///
    /// Returns [`VoiceError::S2s`] on socket failure.
    pub fn send_function_call_output_item(
        &mut self,
        call_id: &str,
        output: &str,
    ) -> Result<(), VoiceError> {
        self.socket
            .send_text(&function_call_output_item_json(call_id, output))
    }

    /// Return a tool execution result (`conversation.item.create` with `function_call_output`)
    /// followed by `response.create` so the model speaks the result.
    ///
    /// # Errors
    ///
    /// Returns [`VoiceError::S2s`] on socket failure.
    pub fn send_function_call_output(
        &mut self,
        call_id: &str,
        output: &str,
    ) -> Result<(), VoiceError> {
        self.send_function_call_output_item(call_id, output)?;
        self.socket.send_text(&response_create_json())
    }

    /// Best-effort cancel of any in-flight assistant response.
    pub fn cancel_response(&mut self) {
        let _ = self.socket.send_text(&response_cancel_json());
    }

    /// Poll for the next [`VoiceAgentEvent`] with a short timeout (`Ok(None)` on timeout).
    ///
    /// # Errors
    ///
    /// Returns [`VoiceError::S2s`] if the socket closes or receives malformed frames.
    pub fn try_read_event(&mut self) -> Result<Option<VoiceAgentEvent>, VoiceError> {
        match self.socket.try_read_frame()? {
            Some(S2sFrame::Text(payload)) => Ok(Some(parse_voice_agent_event(&payload)?)),
            Some(S2sFrame::Binary(bytes)) => {
                if bytes.is_empty() {
                    Ok(Some(VoiceAgentEvent::Ignored))
                } else {
                    Ok(Some(VoiceAgentEvent::OutputAudioDelta(bytes)))
                }
            }
            None => Ok(None),
        }
    }

    /// Gracefully close the underlying WebSocket.
    pub fn close(self) {
        self.socket.close();
    }
}

/// Live `tungstenite` WebSocket client for xAI `grok-voice-latest` S2S.
///
/// When built with `--features xai-s2s`, connects via `rustls-tls-webpki-roots`
/// with a 15 ms underlying TCP read timeout. Without `xai-s2s`, returns a clear
/// feature error.
#[derive(Debug, Default, Clone, Copy)]
pub struct XaiS2sClient;

impl XaiS2sClient {
    /// Construct a new live S2S client connector.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

#[cfg(feature = "xai-s2s")]
struct TungsteniteS2sSocket {
    socket: tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<std::net::TcpStream>>,
}

#[cfg(feature = "xai-s2s")]
impl TungsteniteS2sSocket {
    fn set_read_timeout_ms(&mut self, ms: u64) {
        use std::time::Duration;
        use tungstenite::stream::MaybeTlsStream;

        let dur = Some(Duration::from_millis(ms));
        match self.socket.get_ref() {
            MaybeTlsStream::Plain(stream) => {
                let _ = stream.set_read_timeout(dur);
            }
            MaybeTlsStream::Rustls(stream) => {
                let _ = stream.get_ref().set_read_timeout(dur);
            }
            _ => {}
        }
    }
}

#[cfg(feature = "xai-s2s")]
impl S2sSocket for TungsteniteS2sSocket {
    fn send_text(&mut self, payload: &str) -> Result<(), VoiceError> {
        self.socket
            .send(tungstenite::Message::Text(payload.to_owned()))
            .map_err(|err| VoiceError::S2s(format!("xAI S2S send failed: {err}")))
    }

    fn try_read_frame(&mut self) -> Result<Option<S2sFrame>, VoiceError> {
        use tungstenite::Message;

        match self.socket.read() {
            Ok(Message::Text(payload)) => Ok(Some(S2sFrame::Text(payload))),
            Ok(Message::Binary(bytes)) => Ok(Some(S2sFrame::Binary(bytes))),
            Ok(Message::Ping(data)) => {
                let _ = self.socket.send(Message::Pong(data));
                Ok(None)
            }
            Ok(Message::Pong(_) | Message::Frame(_)) => Ok(None),
            Ok(Message::Close(_)) => {
                Err(VoiceError::S2s("xAI S2S server closed socket".to_owned()))
            }
            Err(tungstenite::Error::Io(err))
                if err.kind() == std::io::ErrorKind::WouldBlock
                    || err.kind() == std::io::ErrorKind::TimedOut =>
            {
                Ok(None)
            }
            Err(err) => Err(VoiceError::S2s(format!("xAI S2S read failed: {err}"))),
        }
    }

    fn close(mut self: Box<Self>) {
        let _ = self.socket.close(None);
    }
}

impl S2sConnector for XaiS2sClient {
    fn connect(
        &self,
        api_base: &str,
        bearer: &str,
        model: &str,
    ) -> Result<Box<dyn S2sSocket>, VoiceError> {
        #[cfg(feature = "xai-s2s")]
        {
            use tungstenite::client::IntoClientRequest;
            use tungstenite::http::header::{AUTHORIZATION, HeaderValue};

            let url = xai_realtime_url(api_base, model)?;
            let mut request = url
                .as_str()
                .into_client_request()
                .map_err(|err| VoiceError::S2s(format!("invalid xAI S2S request: {err}")))?;
            let auth = format!("Bearer {}", bearer.trim());
            let header = HeaderValue::from_str(&auth)
                .map_err(|_| VoiceError::Auth("invalid xAI bearer token characters".to_owned()))?;
            request.headers_mut().insert(AUTHORIZATION, header);

            let (socket, _resp) = tungstenite::connect(request).map_err(|err| {
                VoiceError::S2s(format!("xAI S2S WebSocket connect failed: {err}"))
            })?;
            let mut wrapped = TungsteniteS2sSocket { socket };
            wrapped.set_read_timeout_ms(XAI_S2S_READ_TIMEOUT_MS);
            Ok(Box::new(wrapped))
        }
        #[cfg(not(feature = "xai-s2s"))]
        {
            let _ = (api_base, bearer, model);
            Err(VoiceError::S2s(
                "xAI S2S WebSocket support not compiled; rebuild with `--features xai-s2s` (or `local-full`)"
                    .to_owned(),
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD as B64;
    use serde_json::{Value, json};
    use softwake_tools::{ToolSpec, ToolTier};

    use super::{
        RealtimeToolDef, S2sConnector, S2sFrame, S2sSocket, VoiceAgentEvent, XAI_S2S_MODEL_DEFAULT,
        XaiS2sSession, append_audio_json, clamp_s2s_speed, clip_s2s_instructions,
        f32_to_pcm16_samples, function_call_output_item_json, is_benign_cancel_error,
        parse_voice_agent_event, pcm16_le_bytes, pcm16_le_to_f32, response_cancel_json,
        response_create_json, session_update_json, session_update_json_with_tools,
        text_turn_item_json, validate_xai_voice, xai_realtime_url,
    };
    use crate::VoiceError;

    struct FakeSocket {
        sent: Vec<String>,
        incoming: VecDeque<S2sFrame>,
        closed: bool,
    }

    impl S2sSocket for FakeSocket {
        fn send_text(&mut self, payload: &str) -> Result<(), VoiceError> {
            self.sent.push(payload.to_owned());
            Ok(())
        }

        fn try_read_frame(&mut self) -> Result<Option<S2sFrame>, VoiceError> {
            Ok(self.incoming.pop_front())
        }

        fn close(mut self: Box<Self>) {
            self.closed = true;
        }
    }

    #[test]
    fn realtime_url_and_voice_validation() {
        let url = xai_realtime_url("https://api.x.ai/v1/", XAI_S2S_MODEL_DEFAULT).expect("url");
        assert_eq!(url, "wss://api.x.ai/v1/realtime?model=grok-voice-latest");
        assert!(xai_realtime_url("https://api.x.ai/v1", "").is_err());
        assert!(xai_realtime_url("https://api.x.ai/v1", "grok voice").is_err());
        assert!(xai_realtime_url("ftp://api.x.ai/v1", "grok-voice-latest").is_err());

        assert_eq!(validate_xai_voice("EVE").expect("eve"), "eve");
        assert_eq!(validate_xai_voice("Ara").expect("ara"), "ara");
        assert_eq!(validate_xai_voice("sal").expect("sal"), "sal");
        assert_eq!(validate_xai_voice("").expect("default"), "eve");
        assert!(validate_xai_voice("unknown-voice").is_err());

        assert!((clamp_s2s_speed(0.2) - 0.7).abs() < f64::EPSILON);
        assert!((clamp_s2s_speed(2.5) - 1.5).abs() < f64::EPSILON);
        assert!((clamp_s2s_speed(f64::NAN) - 1.0).abs() < f64::EPSILON);
    }

    #[test]
    fn session_update_and_client_frames_match_grok_voice_schema() {
        let raw = session_update_json("REX", "Be brief.", 1.25);
        let value: Value = serde_json::from_str(&raw).expect("json");
        assert_eq!(value["type"], "session.update");
        assert_eq!(value["session"]["voice"], "rex");
        assert_eq!(value["session"]["instructions"], "Be brief.");
        assert_eq!(value["session"]["turn_detection"]["type"], "server_vad");
        assert_eq!(value["session"]["reasoning"]["effort"], "none");
        assert_eq!(
            value["session"]["audio"]["input"]["format"]["type"],
            "audio/pcm"
        );
        assert_eq!(value["session"]["audio"]["input"]["format"]["rate"], 16_000);
        assert_eq!(value["session"]["audio"]["input"]["transport"], "json");
        assert_eq!(
            value["session"]["audio"]["output"]["format"]["type"],
            "audio/pcm"
        );
        assert_eq!(
            value["session"]["audio"]["output"]["format"]["rate"],
            24_000
        );
        assert_eq!(value["session"]["audio"]["output"]["transport"], "json");
        assert_eq!(value["session"]["audio"]["output"]["speed"], 1.25);

        let append: Value =
            serde_json::from_str(&append_audio_json(&[0x01, 0x02])).expect("append");
        assert_eq!(append["type"], "input_audio_buffer.append");
        assert_eq!(append["audio"], B64.encode([0x01, 0x02]));

        let cancel: Value = serde_json::from_str(&response_cancel_json()).expect("cancel");
        assert_eq!(cancel["type"], "response.cancel");

        let text_item: Value =
            serde_json::from_str(&text_turn_item_json("hello")).expect("text item");
        assert_eq!(text_item["type"], "conversation.item.create");
        assert_eq!(text_item["item"]["role"], "user");
        assert_eq!(text_item["item"]["content"][0]["type"], "input_text");
        assert_eq!(text_item["item"]["content"][0]["text"], "hello");

        let resp_create: Value =
            serde_json::from_str(&response_create_json()).expect("response create");
        assert_eq!(resp_create["type"], "response.create");
    }

    #[test]
    fn parses_all_server_events_and_pcm_helpers() {
        let pcm = [0x00_u8, 0x40, 0x00, 0xC0];
        let audio_ev = parse_voice_agent_event(&format!(
            r#"{{"type":"response.output_audio.delta","delta":"{}"}}"#,
            B64.encode(pcm)
        ))
        .expect("audio");
        assert_eq!(audio_ev, VoiceAgentEvent::OutputAudioDelta(pcm.to_vec()));

        let alias_audio = parse_voice_agent_event(&format!(
            r#"{{"type":"response.audio.delta","delta":"{}"}}"#,
            B64.encode(pcm)
        ))
        .expect("alias audio");
        assert_eq!(alias_audio, VoiceAgentEvent::OutputAudioDelta(pcm.to_vec()));

        assert_eq!(
            parse_voice_agent_event(r#"{"type":"response.output_audio.done"}"#).expect("done"),
            VoiceAgentEvent::OutputAudioDone
        );
        assert_eq!(
            parse_voice_agent_event(
                r#"{"type":"response.output_audio_transcript.delta","delta":"Hi "}"#
            )
            .expect("delta"),
            VoiceAgentEvent::TranscriptDelta("Hi ".to_owned())
        );
        assert_eq!(
            parse_voice_agent_event(
                r#"{"type":"response.audio_transcript.done","transcript":"Hi there"}"#
            )
            .expect("tdone"),
            VoiceAgentEvent::TranscriptDone("Hi there".to_owned())
        );
        assert_eq!(
            parse_voice_agent_event(r#"{"type":"input_audio_buffer.speech_started"}"#)
                .expect("start"),
            VoiceAgentEvent::SpeechStarted
        );
        assert_eq!(
            parse_voice_agent_event(r#"{"type":"input_audio_buffer.speech_stopped"}"#)
                .expect("stop"),
            VoiceAgentEvent::SpeechStopped
        );
        assert_eq!(
            parse_voice_agent_event(
                r#"{"type":"conversation.item.input_audio_transcription.completed","transcript":"hey grok"}"#
            )
            .expect("input tr"),
            VoiceAgentEvent::InputTranscript("hey grok".to_owned())
        );
        assert_eq!(
            parse_voice_agent_event(r#"{"type":"response.done"}"#).expect("resp done"),
            VoiceAgentEvent::ResponseDone
        );
        assert_eq!(
            parse_voice_agent_event(r#"{"type":"session.updated"}"#).expect("updated"),
            VoiceAgentEvent::SessionUpdated
        );
        assert_eq!(
            parse_voice_agent_event(
                r#"{"type":"error","error":{"message":"Cancellation failed: no active response"}}"#
            )
            .expect("err"),
            VoiceAgentEvent::Error("Cancellation failed: no active response".to_owned())
        );
        assert!(is_benign_cancel_error(
            "Cancellation failed: no active response"
        ));
        assert!(!is_benign_cancel_error("invalid api key"));

        // PCM conversion helpers
        let bytes = pcm16_le_bytes(&[16_384, -16_384]);
        let f32s = pcm16_le_to_f32(&bytes);
        assert!((f32s[0] - 0.5).abs() < 1e-4);
        assert!((f32s[1] + 0.5).abs() < 1e-4);
        let back = f32_to_pcm16_samples(&[0.5, -0.5, 2.0, -2.0]);
        assert_eq!(back[2], i16::MAX);
        assert_eq!(back[3], -i16::MAX);

        // UTF-8 char boundary clipping
        let clipped = clip_s2s_instructions("héllo wörld", 5);
        assert_eq!(clipped, "héllo");
    }

    #[test]
    fn session_reads_binary_and_text_frames_via_mock_connector() {
        struct FakeConnector;
        impl S2sConnector for FakeConnector {
            fn connect(
                &self,
                _api_base: &str,
                _bearer: &str,
                _model: &str,
            ) -> Result<Box<dyn S2sSocket>, VoiceError> {
                Ok(Box::new(FakeSocket {
                    sent: Vec::new(),
                    incoming: VecDeque::from([
                        S2sFrame::Text(r#"{"type":"session.updated"}"#.to_owned()),
                        S2sFrame::Binary(vec![0, 1, 2, 3]),
                    ]),
                    closed: false,
                }))
            }
        }

        let mut session = XaiS2sSession::connect_and_init(
            &FakeConnector,
            "https://api.x.ai/v1",
            "tok",
            XAI_S2S_MODEL_DEFAULT,
            "eve",
            "Soul instructions",
            1.0,
        )
        .expect("init");
        session.append_pcm16(&[100, -100]).expect("append");
        session.send_text_turn("hello").expect("text");
        session.cancel_response();

        assert_eq!(
            session.try_read_event().expect("ev1"),
            Some(VoiceAgentEvent::SessionUpdated)
        );
        assert_eq!(
            session.try_read_event().expect("ev2"),
            Some(VoiceAgentEvent::OutputAudioDelta(vec![0, 1, 2, 3]))
        );
        assert_eq!(session.try_read_event().expect("ev3"), None);
        session.close();
    }

    #[test]
    fn session_update_with_tools_includes_or_omits_tools_and_tool_choice() {
        let spec = ToolSpec {
            name: "orca_status".to_owned(),
            description: "Check Orca status".to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {}
            }),
            tier: ToolTier::ReadOnly,
        };
        let tool = RealtimeToolDef::from(&spec);
        assert_eq!(tool.name, "orca_status");
        assert_eq!(tool.description, "Check Orca status");

        let with_tools: Value = serde_json::from_str(&session_update_json_with_tools(
            "eve",
            "Be concise.",
            1.0,
            std::slice::from_ref(&tool),
        ))
        .expect("json");
        assert_eq!(with_tools["session"]["tool_choice"], "auto");
        let tools_arr = with_tools["session"]["tools"]
            .as_array()
            .expect("tools array");
        assert_eq!(tools_arr.len(), 1);
        assert_eq!(tools_arr[0]["type"], "function");
        assert_eq!(tools_arr[0]["name"], "orca_status");
        assert_eq!(tools_arr[0]["description"], "Check Orca status");
        assert_eq!(tools_arr[0]["parameters"], spec.parameters);

        let without_tools: Value = serde_json::from_str(&session_update_json_with_tools(
            "eve",
            "Be concise.",
            1.0,
            &[],
        ))
        .expect("json");
        assert_eq!(without_tools["session"]["tools"], json!([]));
        assert!(without_tools["session"].get("tool_choice").is_none());
    }

    #[test]
    fn parses_function_call_events_from_arguments_done_and_output_item_done() {
        let ev1 = parse_voice_agent_event(
            r#"{"type":"response.function_call_arguments.done","call_id":"call_1","name":"clipboard_read","arguments":"{}"}"#,
        )
        .expect("arguments.done");
        assert_eq!(
            ev1,
            VoiceAgentEvent::FunctionCall {
                call_id: "call_1".to_owned(),
                name: "clipboard_read".to_owned(),
                arguments: "{}".to_owned(),
            }
        );

        // Missing or blank call_id/name must be ignored.
        assert_eq!(
            parse_voice_agent_event(
                r#"{"type":"response.function_call_arguments.done","call_id":"","name":"clipboard_read","arguments":"{}"}"#
            )
            .expect("empty call_id"),
            VoiceAgentEvent::Ignored
        );
        assert_eq!(
            parse_voice_agent_event(
                r#"{"type":"response.function_call_arguments.done","call_id":"call_1","name":" ","arguments":"{}"}"#
            )
            .expect("empty name"),
            VoiceAgentEvent::Ignored
        );

        // Defensive fallback on response.output_item.done.
        let ev2 = parse_voice_agent_event(
            r#"{"type":"response.output_item.done","item":{"type":"function_call","status":"completed","call_id":"call_2","name":"capture_screen","arguments":"{\"question\":\"what error?\"}"}}"#,
        )
        .expect("output_item.done");
        assert_eq!(
            ev2,
            VoiceAgentEvent::FunctionCall {
                call_id: "call_2".to_owned(),
                name: "capture_screen".to_owned(),
                arguments: r#"{"question":"what error?"}"#.to_owned(),
            }
        );

        // Non-completed or non-function_call output items are ignored.
        assert_eq!(
            parse_voice_agent_event(
                r#"{"type":"response.output_item.done","item":{"type":"function_call","status":"in_progress","call_id":"call_2","name":"capture_screen","arguments":"{}"}}"#
            )
            .expect("in_progress"),
            VoiceAgentEvent::Ignored
        );
        assert_eq!(
            parse_voice_agent_event(
                r#"{"type":"response.output_item.done","item":{"type":"message","status":"completed","role":"assistant"}}"#
            )
            .expect("message item"),
            VoiceAgentEvent::Ignored
        );
    }

    #[test]
    fn send_function_call_output_emits_item_create_then_response_create() {
        struct RecordingSocket {
            sent: Arc<Mutex<Vec<String>>>,
        }

        impl S2sSocket for RecordingSocket {
            fn send_text(&mut self, payload: &str) -> Result<(), VoiceError> {
                self.sent.lock().expect("lock").push(payload.to_owned());
                Ok(())
            }

            fn try_read_frame(&mut self) -> Result<Option<S2sFrame>, VoiceError> {
                Ok(None)
            }

            fn close(self: Box<Self>) {}
        }

        struct RecordingConnector {
            sent: Arc<Mutex<Vec<String>>>,
        }

        impl S2sConnector for RecordingConnector {
            fn connect(
                &self,
                _api_base: &str,
                _bearer: &str,
                _model: &str,
            ) -> Result<Box<dyn S2sSocket>, VoiceError> {
                Ok(Box::new(RecordingSocket {
                    sent: Arc::clone(&self.sent),
                }))
            }
        }

        let sent = Arc::new(Mutex::new(Vec::new()));
        let connector = RecordingConnector {
            sent: Arc::clone(&sent),
        };
        let tools = vec![RealtimeToolDef {
            name: "orca_status".to_owned(),
            description: "Status".to_owned(),
            parameters: json!({"type": "object"}),
        }];

        let mut session = XaiS2sSession::connect_and_init_with_tools(
            &connector,
            "https://api.x.ai/v1",
            "tok",
            XAI_S2S_MODEL_DEFAULT,
            "eve",
            "Be brief.",
            1.0,
            &tools,
        )
        .expect("init with tools");

        session
            .send_function_call_output("call_99", r#"{"ok":true,"summary":"all green"}"#)
            .expect("send function call output");

        let frames = sent.lock().expect("lock");
        assert_eq!(frames.len(), 3);

        let init: Value = serde_json::from_str(&frames[0]).expect("init json");
        assert_eq!(init["type"], "session.update");
        assert_eq!(init["session"]["tool_choice"], "auto");

        let output_frame: Value = serde_json::from_str(&frames[1]).expect("output json");
        assert_eq!(
            frames[1],
            function_call_output_item_json("call_99", r#"{"ok":true,"summary":"all green"}"#)
        );
        assert_eq!(output_frame["type"], "conversation.item.create");
        assert_eq!(output_frame["item"]["type"], "function_call_output");
        assert_eq!(output_frame["item"]["call_id"], "call_99");
        assert_eq!(
            output_frame["item"]["output"],
            r#"{"ok":true,"summary":"all green"}"#
        );

        let create_frame: Value = serde_json::from_str(&frames[2]).expect("create json");
        assert_eq!(create_frame["type"], "response.create");
    }
}
