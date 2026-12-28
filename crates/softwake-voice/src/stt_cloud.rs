//! Pluggable cloud speech-to-text clients implementing [`SttEngine`]:
//! - [`OpenAiCompatStt`]: `POST <base>/audio/transcriptions` (`multipart/form-data`
//!   WAV upload supporting `OpenAI` `gpt-4o-mini-transcribe`, Groq `whisper-large-v3-turbo`,
//!   and custom OpenAI-compatible STT endpoints).
//! - [`XaiStt`]: `POST https://api.x.ai/v1/stt` (`multipart/form-data` with text fields
//!   emitted strictly before `file`, default `grok-voice-transcribe-2.0`).
//! - [`GeminiStt`]: `POST <base>/v1beta/models/<model>:generateContent` authenticated
//!   strictly via `x-goog-api-key` header (inline base64 WAV + `thought` filtering).
//! - [`DeepgramStt`]: `POST <base>/v1/listen` (raw WAV upload with `Authorization: Token`,
//!   strictly validated/percent-encoded query parameters, and zero multipart overhead).
//!
//! All clients reuse the hardened cancellable HTTP/1.1 transport in `llm_http`
//! (non-blocking `socket2` TCP connect cancel, `rustls`/`webpki-roots` TLS,
//! `.redirects(0)` / `3xx` rejection, `401`/`403` no-body + secret redaction,
//! bounded response bodies, and `< 500 ms` cancel worker teardown).

use std::fmt;
use std::fmt::Write as _;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use serde_json::{Map, Value, json};

use crate::llm::BearerResolver;
use crate::llm_gemini::gemini_thinking_config;
use crate::llm_http::{
    HttpErrorKind, collect_secrets, debug_redacted_headers, post_stream_cancellable,
    redact_secrets, resolve_credential,
};
use crate::pcm_wav::wav_from_pcm16;
use crate::stt::SttEngine;
use crate::traits::{CancelToken, VoiceError};
use crate::vision::{GEMINI_API_BASE, validate_gemini_model_id};
use crate::xai_oauth::XAI_API_BASE;
use crate::xai_s2s::f32_to_pcm16_samples;

/// Default `OpenAI` Audio API base URL.
pub const OPENAI_STT_API_BASE: &str = "https://api.openai.com/v1";

/// Default `OpenAI` transcription model identifier.
pub const DEFAULT_OPENAI_STT_MODEL: &str = "gpt-4o-mini-transcribe";

/// Default Groq OpenAI-compatible Audio API base URL.
pub const GROQ_STT_API_BASE: &str = "https://api.groq.com/openai/v1";

/// Default Groq Whisper transcription model identifier.
pub const DEFAULT_GROQ_STT_MODEL: &str = "whisper-large-v3-turbo";

/// Default xAI speech-to-text model identifier (`POST https://api.x.ai/v1/stt`).
pub const DEFAULT_XAI_STT_MODEL: &str = "grok-voice-transcribe-2.0";

/// Default Google Gemini speech-to-text model identifier.
pub const DEFAULT_GEMINI_STT_MODEL: &str = "gemini-4-neon";

/// Default `maxOutputTokens` for Google Gemini multimodal audio transcription.
pub const DEFAULT_GEMINI_STT_MAX_OUTPUT_TOKENS: u32 = 4096;

/// Default Deepgram API base URL.
pub const DEEPGRAM_API_BASE: &str = "https://api.deepgram.com";

/// Default Deepgram transcription model identifier.
pub const DEFAULT_DEEPGRAM_STT_MODEL: &str = "nova-3";

/// Maximum bounded JSON response size accepted from cloud STT endpoints (`4 MiB`).
pub const MAX_STT_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

/// Normalize a base URL or full endpoint into `<base>/audio/transcriptions`.
///
/// Accepts:
/// - `https://api.openai.com/v1` -> `https://api.openai.com/v1/audio/transcriptions`
/// - `https://api.openai.com/v1/audio/transcriptions` -> unchanged
/// - `https://api.groq.com/openai/v1` -> `https://api.groq.com/openai/v1/audio/transcriptions`
/// - `http://127.0.0.1:8080` -> `http://127.0.0.1:8080/v1/audio/transcriptions`
#[must_use]
pub fn normalize_audio_transcriptions_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.ends_with("/v1/audio/transcriptions") || trimmed.ends_with("/audio/transcriptions") {
        trimmed.to_owned()
    } else if trimmed.ends_with("/v1") {
        format!("{trimmed}/audio/transcriptions")
    } else {
        format!("{trimmed}/v1/audio/transcriptions")
    }
}

/// Configuration for [`OpenAiCompatStt`].
#[derive(Clone)]
pub struct OpenAiCompatSttConfig {
    /// Full OpenAI-compatible audio transcriptions URL
    /// (default: `"https://api.openai.com/v1/audio/transcriptions"`).
    pub endpoint: String,
    /// Transcription model identifier (default: `"gpt-4o-mini-transcribe"`).
    pub model: String,
    /// Optional ISO-639-1 language hint (e.g. `"en"`).
    pub language: Option<String>,
    /// Optional transcription prompt/vocabulary hint.
    pub prompt: Option<String>,
    /// Optional static bearer token (redacted in `Debug` output and errors).
    pub api_key: Option<String>,
    /// Optional dynamic per-request credential resolver (takes precedence over `api_key`).
    pub bearer_resolver: Option<BearerResolver>,
    /// Extra HTTP headers attached to every request (sensitive headers redacted in `Debug`).
    pub extra_headers: Vec<(String, String)>,
    /// TCP connect timeout (default: `10 s`).
    pub connect_timeout: Duration,
    /// Overall response header/body idle read timeout (default: `60 s`).
    pub read_timeout: Duration,
    /// Maximum response JSON size in bytes (default: `4 MiB`).
    pub max_response_bytes: usize,
}

impl Default for OpenAiCompatSttConfig {
    fn default() -> Self {
        Self {
            endpoint: normalize_audio_transcriptions_url(OPENAI_STT_API_BASE),
            model: DEFAULT_OPENAI_STT_MODEL.to_owned(),
            language: None,
            prompt: None,
            api_key: None,
            bearer_resolver: None,
            extra_headers: Vec::new(),
            connect_timeout: Duration::from_secs(10),
            read_timeout: Duration::from_secs(60),
            max_response_bytes: MAX_STT_RESPONSE_BYTES,
        }
    }
}

impl fmt::Debug for OpenAiCompatSttConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OpenAiCompatSttConfig")
            .field("endpoint", &self.endpoint)
            .field("model", &self.model)
            .field("language", &self.language)
            .field("prompt", &self.prompt)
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
            .field("max_response_bytes", &self.max_response_bytes)
            .finish()
    }
}

impl OpenAiCompatSttConfig {
    /// Construct a configuration pointing at `endpoint` (accepts a base URL like
    /// `https://api.openai.com/v1` or a full `/audio/transcriptions` URL).
    #[must_use]
    pub fn for_endpoint(endpoint: impl AsRef<str>) -> Self {
        Self {
            endpoint: normalize_audio_transcriptions_url(endpoint.as_ref()),
            ..Self::default()
        }
    }

    /// Override the transcription model identifier.
    #[must_use]
    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = model.into();
        self
    }

    /// Attach an optional ISO-639-1 language hint.
    #[must_use]
    pub fn with_language(mut self, language: impl Into<String>) -> Self {
        self.language = Some(language.into());
        self
    }

    /// Attach an optional transcription prompt.
    #[must_use]
    pub fn with_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.prompt = Some(prompt.into());
        self
    }

    /// Attach a static bearer API key.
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

fn contains_subsequence(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

fn pick_collision_safe_boundary(
    wav_bytes: &[u8],
    model: &str,
    language: Option<&str>,
    prompt: Option<&str>,
) -> String {
    let mut counter: u64 = 0;
    loop {
        let candidate = format!("----SoftwakeSttBoundary{counter:016x}7f9a3c");
        let needle = candidate.as_bytes();
        let collides = contains_subsequence(wav_bytes, needle)
            || contains_subsequence(model.as_bytes(), needle)
            || language.is_some_and(|v| contains_subsequence(v.as_bytes(), needle))
            || prompt.is_some_and(|v| contains_subsequence(v.as_bytes(), needle));
        if !collides {
            return candidate;
        }
        counter = counter.wrapping_add(1);
    }
}

/// Validate an `OpenAI`-compatible STT multipart text field (`model`, `language`, or `prompt`).
///
/// Rejects `\r`, `\n`, and any ASCII or Unicode control character to prevent
/// multipart header or part-boundary injection.
///
/// # Errors
///
/// Returns [`VoiceError::InvalidInput`] if `value` contains any control character.
pub fn validate_openai_stt_field(label: &str, value: &str) -> Result<(), VoiceError> {
    if value.chars().any(char::is_control) {
        return Err(VoiceError::InvalidInput(format!(
            "OpenAI-compatible STT `{label}` parameter cannot contain CR, LF, or control characters"
        )));
    }
    Ok(())
}

/// Build a `multipart/form-data` body for `POST /audio/transcriptions`, returning
/// `(boundary, body_bytes)`.
///
/// Validates `model`, `language`, and `prompt` against CR/LF/control-character
/// injection and selects a boundary guaranteed not to collide with any field or
/// WAV payload bytes.
///
/// # Errors
///
/// Returns [`VoiceError::InvalidInput`] if `model` is empty or any text field
/// contains CR, LF, or control characters.
pub fn build_multipart_transcription_body(
    wav_bytes: &[u8],
    model: &str,
    language: Option<&str>,
    prompt: Option<&str>,
) -> Result<(String, Vec<u8>), VoiceError> {
    validate_openai_stt_field("model", model)?;
    let clean_model = model.trim();
    if clean_model.is_empty() {
        return Err(VoiceError::InvalidInput(
            "OpenAI-compatible STT model cannot be empty".to_owned(),
        ));
    }

    if let Some(raw_lang) = language {
        validate_openai_stt_field("language", raw_lang)?;
    }
    if let Some(raw_prompt) = prompt {
        validate_openai_stt_field("prompt", raw_prompt)?;
    }

    let clean_lang = language.map(str::trim).filter(|v| !v.is_empty());
    let clean_prompt = prompt.map(str::trim).filter(|v| !v.is_empty());
    let boundary = pick_collision_safe_boundary(wav_bytes, clean_model, clean_lang, clean_prompt);

    let mut body = Vec::with_capacity(wav_bytes.len().saturating_add(512));

    // Emit text form fields BEFORE the binary `file` part for universal
    // compatibility with OpenAI, Groq, and streaming multipart parsers.
    let push_text_field = |buf: &mut Vec<u8>, name: &str, value: &str| {
        buf.extend_from_slice(b"--");
        buf.extend_from_slice(boundary.as_bytes());
        buf.extend_from_slice(b"\r\nContent-Disposition: form-data; name=\"");
        buf.extend_from_slice(name.as_bytes());
        buf.extend_from_slice(b"\"\r\n\r\n");
        buf.extend_from_slice(value.as_bytes());
        buf.extend_from_slice(b"\r\n");
    };

    push_text_field(&mut body, "model", clean_model);
    push_text_field(&mut body, "response_format", "json");
    if let Some(lang) = clean_lang {
        push_text_field(&mut body, "language", lang);
    }
    if let Some(hint) = clean_prompt {
        push_text_field(&mut body, "prompt", hint);
    }

    // Final part: audio.wav binary payload
    body.extend_from_slice(b"--");
    body.extend_from_slice(boundary.as_bytes());
    body.extend_from_slice(
        b"\r\nContent-Disposition: form-data; name=\"file\"; filename=\"audio.wav\"\r\nContent-Type: audio/wav\r\n\r\n",
    );
    body.extend_from_slice(wav_bytes);
    body.extend_from_slice(b"\r\n");

    body.extend_from_slice(b"--");
    body.extend_from_slice(boundary.as_bytes());
    body.extend_from_slice(b"--\r\n");

    Ok((boundary, body))
}

/// Parse an `OpenAI` transcription JSON response (`{"text": "..."}`) into trimmed text.
///
/// # Errors
///
/// Returns [`VoiceError::Stt`] if the payload is not valid JSON or lacks a string `text` field.
pub fn parse_openai_stt_response(body: &[u8]) -> Result<String, VoiceError> {
    let payload: Value = serde_json::from_slice(body)
        .map_err(|err| VoiceError::Stt(format!("OpenAI STT returned invalid JSON: {err}")))?;
    let text = payload.get("text").and_then(Value::as_str).ok_or_else(|| {
        VoiceError::Stt("OpenAI STT response missing string `text` field".to_owned())
    })?;
    Ok(text.trim().to_owned())
}

/// Cloud STT client targeting `OpenAI`-compatible `POST /audio/transcriptions` endpoints.
#[derive(Debug, Clone)]
pub struct OpenAiCompatStt {
    config: OpenAiCompatSttConfig,
}

impl OpenAiCompatStt {
    /// Construct a new [`OpenAiCompatStt`] client from `config`.
    #[must_use]
    pub const fn new(config: OpenAiCompatSttConfig) -> Self {
        Self { config }
    }

    /// Active client configuration.
    #[must_use]
    pub const fn config(&self) -> &OpenAiCompatSttConfig {
        &self.config
    }
}

impl SttEngine for OpenAiCompatStt {
    fn transcribe(
        &mut self,
        pcm_16khz: &[f32],
        cancel: &CancelToken,
    ) -> Result<String, VoiceError> {
        cancel.check()?;
        if pcm_16khz.is_empty() {
            return Ok(String::new());
        }

        validate_openai_stt_field("model", &self.config.model)?;
        let model = self.config.model.trim();
        if model.is_empty() {
            return Err(VoiceError::InvalidInput(
                "OpenAI-compatible STT model cannot be empty".to_owned(),
            ));
        }
        if let Some(lang) = self.config.language.as_deref() {
            validate_openai_stt_field("language", lang)?;
        }
        if let Some(prompt) = self.config.prompt.as_deref() {
            validate_openai_stt_field("prompt", prompt)?;
        }

        let pcm16 = f32_to_pcm16_samples(pcm_16khz);
        let wav_bytes = wav_from_pcm16(&pcm16);
        cancel.check()?;

        let resolved_key = resolve_credential(
            self.config.bearer_resolver.as_ref(),
            self.config.api_key.as_deref(),
        )?;
        let secrets = collect_secrets(
            resolved_key.as_deref(),
            self.config.api_key.as_deref(),
            &self.config.extra_headers,
        );

        let (boundary, body) = build_multipart_transcription_body(
            &wav_bytes,
            model,
            self.config.language.as_deref(),
            self.config.prompt.as_deref(),
        )?;

        let mut headers = Vec::with_capacity(3 + self.config.extra_headers.len());
        headers.push((
            "Content-Type".to_owned(),
            format!("multipart/form-data; boundary={boundary}"),
        ));
        headers.push(("Accept".to_owned(), "application/json".to_owned()));
        if let Some(token) = resolved_key.as_deref() {
            headers.push(("Authorization".to_owned(), format!("Bearer {token}")));
        }
        headers.extend(self.config.extra_headers.iter().cloned());

        cancel.check()?;
        let mut stream = post_stream_cancellable(
            &self.config.endpoint,
            &headers,
            &body,
            &secrets,
            self.config.connect_timeout,
            self.config.read_timeout,
            cancel,
            HttpErrorKind::Stt,
        )?;

        let raw_body = stream.read_bounded_body_cancellable(
            self.config.max_response_bytes.max(1),
            cancel,
            self.config.read_timeout,
            &secrets,
            HttpErrorKind::Stt,
        )?;
        parse_openai_stt_response(&raw_body).map_err(|err| match err {
            VoiceError::Stt(msg) => VoiceError::Stt(redact_secrets(&msg, &secrets)),
            other => other,
        })
    }
}

/// Validate a Deepgram query parameter (`model` or `language`) before encoding.
///
/// Rejects empty values, `..` traversal sequences, control characters, and raw
/// URL delimiters (`/`, `\`, `?`, `#`, `&`, `=`) so callers cannot inject query
/// parameters or path segments.
///
/// # Errors
///
/// Returns [`VoiceError::InvalidInput`] if the parameter contains unsafe characters.
pub fn validate_deepgram_param(label: &str, value: &str) -> Result<(), VoiceError> {
    if value.is_empty() {
        return Err(VoiceError::InvalidInput(format!(
            "Deepgram `{label}` parameter cannot be empty"
        )));
    }
    if value.contains("..") {
        return Err(VoiceError::InvalidInput(format!(
            "Deepgram `{label}` parameter `{value}` cannot contain `..`"
        )));
    }
    if value.chars().any(|ch| {
        ch.is_control()
            || matches!(ch, '/' | '\\' | '?' | '#' | '&' | '=' | '%')
            || ch.is_whitespace()
    }) {
        return Err(VoiceError::InvalidInput(format!(
            "Deepgram `{label}` parameter contains illegal characters"
        )));
    }
    Ok(())
}

/// RFC 3986 percent-encoder for query parameter values.
#[must_use]
pub fn percent_encode_query_value(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(char::from(byte));
            }
            _ => {
                let _ = write!(out, "%{byte:02X}");
            }
        }
    }
    out
}

/// Build the validated Deepgram `POST <base>/v1/listen?...` URL with percent-encoded
/// query parameters.
///
/// # Errors
///
/// Returns [`VoiceError::InvalidInput`] if `api_base`, `model`, or `language` is invalid.
pub fn build_deepgram_listen_url(
    api_base: &str,
    model: &str,
    smart_format: bool,
    language: Option<&str>,
) -> Result<String, VoiceError> {
    let base = api_base.trim().trim_end_matches('/');
    if base.is_empty() {
        return Err(VoiceError::InvalidInput(
            "Deepgram api_base cannot be empty".to_owned(),
        ));
    }
    let clean_model = model.trim();
    validate_deepgram_param("model", clean_model)?;

    let normalized_base = base
        .strip_suffix("/v1/listen")
        .or_else(|| base.strip_suffix("/v1"))
        .unwrap_or(base);

    let mut url = format!(
        "{normalized_base}/v1/listen?model={}&smart_format={}",
        percent_encode_query_value(clean_model),
        if smart_format { "true" } else { "false" }
    );

    if let Some(raw_lang) = language.map(str::trim).filter(|v| !v.is_empty()) {
        validate_deepgram_param("language", raw_lang)?;
        let _ = write!(url, "&language={}", percent_encode_query_value(raw_lang));
    }

    Ok(url)
}

/// Parse a Deepgram `/v1/listen` JSON response (`results.channels[0].alternatives[0].transcript`).
///
/// Gracefully returns `Ok(String::new())` when `results` is present but no speech
/// transcript was produced (e.g. silence).
///
/// # Errors
///
/// Returns [`VoiceError::Stt`] if the payload is not valid JSON or lacks a `results` object.
pub fn parse_deepgram_stt_response(body: &[u8]) -> Result<String, VoiceError> {
    let payload: Value = serde_json::from_slice(body)
        .map_err(|err| VoiceError::Stt(format!("Deepgram STT returned invalid JSON: {err}")))?;
    let Some(results) = payload.get("results") else {
        return Err(VoiceError::Stt(
            "Deepgram STT response missing `results` object".to_owned(),
        ));
    };
    let transcript = results
        .get("channels")
        .and_then(Value::as_array)
        .and_then(|channels| channels.first())
        .and_then(|channel| channel.get("alternatives"))
        .and_then(Value::as_array)
        .and_then(|alts| alts.first())
        .and_then(|alt| alt.get("transcript"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    Ok(transcript.to_owned())
}

/// Configuration for [`DeepgramStt`].
#[derive(Clone)]
pub struct DeepgramSttConfig {
    /// Deepgram API base URL (default: `"https://api.deepgram.com"`).
    pub api_base: String,
    /// Deepgram model identifier (default: `"nova-3"`).
    pub model: String,
    /// Optional BCP-47 language tag (e.g. `"en"`, `"en-US"`).
    pub language: Option<String>,
    /// Enable Deepgram `smart_format=true` punctuation/formatting (default: `true`).
    pub smart_format: bool,
    /// Optional static Deepgram API key sent via `Authorization: Token <key>` (redacted in `Debug`).
    pub api_key: Option<String>,
    /// Optional dynamic per-request credential resolver (takes precedence over `api_key`).
    pub bearer_resolver: Option<BearerResolver>,
    /// Extra HTTP headers attached to every request (sensitive headers redacted in `Debug`).
    pub extra_headers: Vec<(String, String)>,
    /// TCP connect timeout (default: `10 s`).
    pub connect_timeout: Duration,
    /// Overall response header/body idle read timeout (default: `60 s`).
    pub read_timeout: Duration,
    /// Maximum response JSON size in bytes (default: `4 MiB`).
    pub max_response_bytes: usize,
}

impl Default for DeepgramSttConfig {
    fn default() -> Self {
        Self {
            api_base: DEEPGRAM_API_BASE.to_owned(),
            model: DEFAULT_DEEPGRAM_STT_MODEL.to_owned(),
            language: None,
            smart_format: true,
            api_key: None,
            bearer_resolver: None,
            extra_headers: Vec::new(),
            connect_timeout: Duration::from_secs(10),
            read_timeout: Duration::from_secs(60),
            max_response_bytes: MAX_STT_RESPONSE_BYTES,
        }
    }
}

impl fmt::Debug for DeepgramSttConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DeepgramSttConfig")
            .field("api_base", &self.api_base)
            .field("model", &self.model)
            .field("language", &self.language)
            .field("smart_format", &self.smart_format)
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
            .field("max_response_bytes", &self.max_response_bytes)
            .finish()
    }
}

impl DeepgramSttConfig {
    /// Construct a Deepgram STT config targeting `api_base` (e.g. local mock server or cloud URL).
    #[must_use]
    pub fn for_base(api_base: impl Into<String>) -> Self {
        Self {
            api_base: api_base.into(),
            ..Self::default()
        }
    }

    /// Override the Deepgram model identifier.
    #[must_use]
    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = model.into();
        self
    }

    /// Set an optional BCP-47 language tag (e.g. `"en-US"`).
    #[must_use]
    pub fn with_language(mut self, language: impl Into<String>) -> Self {
        self.language = Some(language.into());
        self
    }

    /// Toggle Deepgram `smart_format`.
    #[must_use]
    pub const fn with_smart_format(mut self, enabled: bool) -> Self {
        self.smart_format = enabled;
        self
    }

    /// Attach a static Deepgram API key.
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

/// Cloud STT client targeting Deepgram's `POST /v1/listen` raw WAV endpoint.
#[derive(Debug, Clone)]
pub struct DeepgramStt {
    config: DeepgramSttConfig,
}

impl DeepgramStt {
    /// Construct a new [`DeepgramStt`] client from `config`.
    #[must_use]
    pub const fn new(config: DeepgramSttConfig) -> Self {
        Self { config }
    }

    /// Active client configuration.
    #[must_use]
    pub const fn config(&self) -> &DeepgramSttConfig {
        &self.config
    }
}

impl SttEngine for DeepgramStt {
    fn transcribe(
        &mut self,
        pcm_16khz: &[f32],
        cancel: &CancelToken,
    ) -> Result<String, VoiceError> {
        cancel.check()?;
        if pcm_16khz.is_empty() {
            return Ok(String::new());
        }

        let url = build_deepgram_listen_url(
            &self.config.api_base,
            &self.config.model,
            self.config.smart_format,
            self.config.language.as_deref(),
        )?;

        let pcm16 = f32_to_pcm16_samples(pcm_16khz);
        let wav_bytes = wav_from_pcm16(&pcm16);
        cancel.check()?;

        let resolved_key = resolve_credential(
            self.config.bearer_resolver.as_ref(),
            self.config.api_key.as_deref(),
        )?;
        let secrets = collect_secrets(
            resolved_key.as_deref(),
            self.config.api_key.as_deref(),
            &self.config.extra_headers,
        );

        let mut headers = Vec::with_capacity(3 + self.config.extra_headers.len());
        headers.push(("Content-Type".to_owned(), "audio/wav".to_owned()));
        headers.push(("Accept".to_owned(), "application/json".to_owned()));
        if let Some(key) = resolved_key.as_deref() {
            headers.push(("Authorization".to_owned(), format!("Token {key}")));
        }
        headers.extend(self.config.extra_headers.iter().cloned());

        cancel.check()?;
        let mut stream = post_stream_cancellable(
            &url,
            &headers,
            &wav_bytes,
            &secrets,
            self.config.connect_timeout,
            self.config.read_timeout,
            cancel,
            HttpErrorKind::Stt,
        )?;

        let raw_body = stream.read_bounded_body_cancellable(
            self.config.max_response_bytes.max(1),
            cancel,
            self.config.read_timeout,
            &secrets,
            HttpErrorKind::Stt,
        )?;
        parse_deepgram_stt_response(&raw_body).map_err(|err| match err {
            VoiceError::Stt(msg) => VoiceError::Stt(redact_secrets(&msg, &secrets)),
            other => other,
        })
    }
}

/// Normalize a base URL or full endpoint into `<base>/v1/stt` for xAI speech-to-text.
///
/// Accepts:
/// - `https://api.x.ai` -> `https://api.x.ai/v1/stt`
/// - `https://api.x.ai/v1` -> `https://api.x.ai/v1/stt`
/// - `https://api.x.ai/v1/stt` -> unchanged
/// - `http://127.0.0.1:8080` -> `http://127.0.0.1:8080/v1/stt`
#[must_use]
pub fn normalize_xai_stt_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.ends_with("/v1/stt") {
        trimmed.to_owned()
    } else if trimmed.ends_with("/v1") {
        format!("{trimmed}/stt")
    } else {
        format!("{trimmed}/v1/stt")
    }
}

/// Build the `multipart/form-data` body for xAI `POST /v1/stt`, returning
/// `(boundary, body_bytes)`.
///
/// Per official `docs.x.ai` requirements, emits text fields strictly **before** `file`:
/// 1. `model` (e.g. `grok-voice-transcribe-2.0`)
/// 2. `language` (optional, if non-empty)
/// 3. `format` = `"true"` (emitted ONLY when `language` is set)
/// 4. `file` (`filename="audio.wav"`, `Content-Type: audio/wav`)
///
/// # Errors
///
/// Returns [`VoiceError::InvalidInput`] if `model` is empty or any text field
/// contains CR, LF, or control characters.
pub fn build_xai_multipart_stt_body(
    wav_bytes: &[u8],
    model: &str,
    language: Option<&str>,
) -> Result<(String, Vec<u8>), VoiceError> {
    validate_openai_stt_field("model", model)?;
    let clean_model = model.trim();
    if clean_model.is_empty() {
        return Err(VoiceError::InvalidInput(
            "xAI STT model cannot be empty".to_owned(),
        ));
    }

    if let Some(raw_lang) = language {
        validate_openai_stt_field("language", raw_lang)?;
    }

    let clean_lang = language.map(str::trim).filter(|v| !v.is_empty());
    let boundary = pick_collision_safe_boundary(wav_bytes, clean_model, clean_lang, None);

    let mut body = Vec::with_capacity(wav_bytes.len().saturating_add(512));

    let push_text_field = |buf: &mut Vec<u8>, name: &str, value: &str| {
        buf.extend_from_slice(b"--");
        buf.extend_from_slice(boundary.as_bytes());
        buf.extend_from_slice(b"\r\nContent-Disposition: form-data; name=\"");
        buf.extend_from_slice(name.as_bytes());
        buf.extend_from_slice(b"\"\r\n\r\n");
        buf.extend_from_slice(value.as_bytes());
        buf.extend_from_slice(b"\r\n");
    };

    push_text_field(&mut body, "model", clean_model);
    if let Some(lang) = clean_lang {
        push_text_field(&mut body, "language", lang);
        push_text_field(&mut body, "format", "true");
    }

    body.extend_from_slice(b"--");
    body.extend_from_slice(boundary.as_bytes());
    body.extend_from_slice(
        b"\r\nContent-Disposition: form-data; name=\"file\"; filename=\"audio.wav\"\r\nContent-Type: audio/wav\r\n\r\n",
    );
    body.extend_from_slice(wav_bytes);
    body.extend_from_slice(b"\r\n");

    body.extend_from_slice(b"--");
    body.extend_from_slice(boundary.as_bytes());
    body.extend_from_slice(b"--\r\n");

    Ok((boundary, body))
}

/// Configuration for [`XaiStt`] targeting `POST https://api.x.ai/v1/stt`.
#[derive(Clone)]
pub struct XaiSttConfig {
    /// Full xAI STT endpoint URL (default: `"https://api.x.ai/v1/stt"`).
    pub endpoint: String,
    /// xAI transcription model identifier (default: `"grok-voice-transcribe-2.0"`).
    pub model: String,
    /// Optional ISO-639-1 language code (e.g. `"en"`); also enables `format=true` when set.
    pub language: Option<String>,
    /// Optional static bearer token (redacted in `Debug` output and errors).
    pub api_key: Option<String>,
    /// Optional dynamic per-request credential resolver (takes precedence over `api_key`).
    pub bearer_resolver: Option<BearerResolver>,
    /// Extra HTTP headers attached to every request (sensitive headers redacted in `Debug`).
    pub extra_headers: Vec<(String, String)>,
    /// TCP connect timeout (default: `10 s`).
    pub connect_timeout: Duration,
    /// Overall response header/body idle read timeout (default: `60 s`).
    pub read_timeout: Duration,
    /// Maximum response JSON size in bytes (default: `4 MiB`).
    pub max_response_bytes: usize,
}

impl Default for XaiSttConfig {
    fn default() -> Self {
        Self {
            endpoint: normalize_xai_stt_url(XAI_API_BASE),
            model: DEFAULT_XAI_STT_MODEL.to_owned(),
            language: None,
            api_key: None,
            bearer_resolver: None,
            extra_headers: Vec::new(),
            connect_timeout: Duration::from_secs(10),
            read_timeout: Duration::from_secs(60),
            max_response_bytes: MAX_STT_RESPONSE_BYTES,
        }
    }
}

impl fmt::Debug for XaiSttConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("XaiSttConfig")
            .field("endpoint", &self.endpoint)
            .field("model", &self.model)
            .field("language", &self.language)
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
            .field("max_response_bytes", &self.max_response_bytes)
            .finish()
    }
}

impl XaiSttConfig {
    /// Construct an xAI STT config pointing at `endpoint` (base URL or `/v1/stt` URL).
    #[must_use]
    pub fn for_endpoint(endpoint: impl AsRef<str>) -> Self {
        Self {
            endpoint: normalize_xai_stt_url(endpoint.as_ref()),
            ..Self::default()
        }
    }

    /// Override the xAI STT model identifier.
    #[must_use]
    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = model.into();
        self
    }

    /// Attach an optional language hint (also emits `format=true` per xAI STT docs).
    #[must_use]
    pub fn with_language(mut self, language: impl Into<String>) -> Self {
        self.language = Some(language.into());
        self
    }

    /// Attach a static bearer API key.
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

/// Cloud STT client targeting xAI's native `POST https://api.x.ai/v1/stt` endpoint.
#[derive(Debug, Clone)]
pub struct XaiStt {
    config: XaiSttConfig,
}

impl XaiStt {
    /// Construct a new [`XaiStt`] client from `config`.
    #[must_use]
    pub const fn new(config: XaiSttConfig) -> Self {
        Self { config }
    }

    /// Active client configuration.
    #[must_use]
    pub const fn config(&self) -> &XaiSttConfig {
        &self.config
    }
}

impl SttEngine for XaiStt {
    fn transcribe(
        &mut self,
        pcm_16khz: &[f32],
        cancel: &CancelToken,
    ) -> Result<String, VoiceError> {
        cancel.check()?;
        if pcm_16khz.is_empty() {
            return Ok(String::new());
        }

        validate_openai_stt_field("model", &self.config.model)?;
        let model = self.config.model.trim();
        if model.is_empty() {
            return Err(VoiceError::InvalidInput(
                "xAI STT model cannot be empty".to_owned(),
            ));
        }
        if let Some(lang) = self.config.language.as_deref() {
            validate_openai_stt_field("language", lang)?;
        }

        let pcm16 = f32_to_pcm16_samples(pcm_16khz);
        let wav_bytes = wav_from_pcm16(&pcm16);
        cancel.check()?;

        let resolved_key = resolve_credential(
            self.config.bearer_resolver.as_ref(),
            self.config.api_key.as_deref(),
        )?;
        let secrets = collect_secrets(
            resolved_key.as_deref(),
            self.config.api_key.as_deref(),
            &self.config.extra_headers,
        );

        let (boundary, body) =
            build_xai_multipart_stt_body(&wav_bytes, model, self.config.language.as_deref())?;

        let mut headers = Vec::with_capacity(3 + self.config.extra_headers.len());
        headers.push((
            "Content-Type".to_owned(),
            format!("multipart/form-data; boundary={boundary}"),
        ));
        headers.push(("Accept".to_owned(), "application/json".to_owned()));
        if let Some(token) = resolved_key.as_deref() {
            headers.push(("Authorization".to_owned(), format!("Bearer {token}")));
        }
        headers.extend(self.config.extra_headers.iter().cloned());

        cancel.check()?;
        let mut stream = post_stream_cancellable(
            &self.config.endpoint,
            &headers,
            &body,
            &secrets,
            self.config.connect_timeout,
            self.config.read_timeout,
            cancel,
            HttpErrorKind::Stt,
        )?;

        let raw_body = stream.read_bounded_body_cancellable(
            self.config.max_response_bytes.max(1),
            cancel,
            self.config.read_timeout,
            &secrets,
            HttpErrorKind::Stt,
        )?;
        parse_openai_stt_response(&raw_body).map_err(|err| match err {
            VoiceError::Stt(msg) => VoiceError::Stt(redact_secrets(
                &msg.replace("OpenAI STT", "xAI STT"),
                &secrets,
            )),
            other => other,
        })
    }
}

/// Build the validated Google Gemini `:generateContent` STT URL.
///
/// Never places credentials in the query string.
///
/// # Errors
///
/// Returns [`VoiceError::InvalidInput`] if `api_base` is empty or `model` fails
/// [`validate_gemini_model_id`].
pub fn build_gemini_stt_url(api_base: &str, model: &str) -> Result<String, VoiceError> {
    validate_gemini_model_id(model).map_err(VoiceError::InvalidInput)?;
    let base = api_base.trim().trim_end_matches('/');
    if base.is_empty() {
        return Err(VoiceError::InvalidInput(
            "Gemini api_base cannot be empty".to_owned(),
        ));
    }
    let base = base.strip_suffix("/v1beta").unwrap_or(base);
    Ok(format!("{base}/v1beta/models/{model}:generateContent"))
}

/// Build the JSON request payload for Google Gemini multimodal audio transcription.
#[must_use]
pub fn build_gemini_stt_request_json(
    model: &str,
    wav_bytes: &[u8],
    language: Option<&str>,
) -> Value {
    let mut instruction = String::from(
        "Transcribe the spoken audio accurately. Return only the verbatim transcript text with no extra commentary.",
    );
    if let Some(lang) = language.map(str::trim).filter(|v| !v.is_empty()) {
        let _ = write!(instruction, " Spoken language hint: {lang}.");
    }
    let encoded_wav = BASE64_STANDARD.encode(wav_bytes);
    let mut gen_cfg = Map::new();
    gen_cfg.insert(
        "maxOutputTokens".to_owned(),
        Value::from(DEFAULT_GEMINI_STT_MAX_OUTPUT_TOKENS),
    );
    if let Some(thinking_cfg) = gemini_thinking_config(model) {
        gen_cfg.insert("thinkingConfig".to_owned(), thinking_cfg);
    }

    json!({
        "contents": [
            {
                "role": "user",
                "parts": [
                    { "text": instruction },
                    {
                        "inlineData": {
                            "mimeType": "audio/wav",
                            "data": encoded_wav
                        }
                    }
                ]
            }
        ],
        "generationConfig": Value::Object(gen_cfg)
    })
}

/// Parse a Google Gemini `:generateContent` transcription JSON response.
///
/// Skips any part with `part.thought == true`, joins all non-thought `part.text`
/// entries, and trims whitespace. Normal empty/silent candidates (`finishReason` is
/// `None` or `"STOP"`, no `blockReason`, zero `thought` parts skipped) return
/// `Ok(String::new())`; blocked, thought-exhausted, or abnormally terminated
/// responses return `Err(VoiceError::Stt(...))` with diagnostics.
///
/// # Errors
///
/// Returns [`VoiceError::Stt`] if the response is invalid JSON, contains an API
/// `error` object, has `promptFeedback.blockReason`, or yields empty visible text
/// due to skipped thought parts or an abnormal `finishReason`.
pub fn parse_gemini_stt_response(body: &[u8]) -> Result<String, VoiceError> {
    let payload: Value = serde_json::from_slice(body)
        .map_err(|err| VoiceError::Stt(format!("Gemini STT returned invalid JSON: {err}")))?;
    if let Some(err_obj) = payload.get("error") {
        let msg = err_obj
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown Gemini STT error");
        return Err(VoiceError::Stt(format!("Gemini STT error: {msg}")));
    }

    let block_reason = payload
        .get("promptFeedback")
        .and_then(|pf| pf.get("blockReason"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let first_candidate = payload
        .get("candidates")
        .and_then(Value::as_array)
        .and_then(|cands| cands.first());

    let finish_reason = first_candidate
        .and_then(|cand| cand.get("finishReason"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let parts = first_candidate
        .and_then(|cand| cand.get("content"))
        .and_then(|content| content.get("parts"))
        .and_then(Value::as_array);

    let mut transcript = String::new();
    let mut thought_parts_skipped = 0usize;
    if let Some(parts) = parts {
        for part in parts {
            if part.get("thought").and_then(Value::as_bool) == Some(true) {
                thought_parts_skipped += 1;
                continue;
            }
            if let Some(text) = part.get("text").and_then(Value::as_str) {
                transcript.push_str(text);
            }
        }
    }

    let trimmed = transcript.trim().to_owned();
    let abnormal_finish = finish_reason.is_some_and(|reason| !reason.eq_ignore_ascii_case("STOP"));
    if block_reason.is_some()
        || (trimmed.is_empty() && (thought_parts_skipped > 0 || abnormal_finish))
    {
        let mut diag = Vec::new();
        if let Some(reason) = finish_reason {
            diag.push(format!("finishReason={reason}"));
        }
        if let Some(block) = block_reason {
            diag.push(format!("blockReason={block}"));
        }
        if thought_parts_skipped > 0 {
            diag.push(format!("thought_parts_skipped={thought_parts_skipped}"));
        }
        return Err(VoiceError::Stt(format!(
            "Gemini STT returned no usable transcript ({})",
            diag.join(", ")
        )));
    }

    Ok(trimmed)
}

/// Configuration for [`GeminiStt`] targeting Google Gemini `:generateContent`.
#[derive(Clone)]
pub struct GeminiSttConfig {
    /// Gemini API base URL (default: `"https://generativelanguage.googleapis.com"`).
    pub api_base: String,
    /// Gemini model identifier (default: `"gemini-4-neon"`).
    pub model: String,
    /// Optional language hint appended to the transcription prompt.
    pub language: Option<String>,
    /// Optional static Gemini API key sent strictly via `x-goog-api-key` (redacted in `Debug`).
    pub api_key: Option<String>,
    /// Optional dynamic per-request credential resolver (takes precedence over `api_key`).
    pub bearer_resolver: Option<BearerResolver>,
    /// Extra HTTP headers attached to every request (sensitive headers redacted in `Debug`).
    pub extra_headers: Vec<(String, String)>,
    /// TCP connect timeout (default: `10 s`).
    pub connect_timeout: Duration,
    /// Overall response header/body idle read timeout (default: `60 s`).
    pub read_timeout: Duration,
    /// Maximum response JSON size in bytes (default: `4 MiB`).
    pub max_response_bytes: usize,
}

impl Default for GeminiSttConfig {
    fn default() -> Self {
        Self {
            api_base: GEMINI_API_BASE.to_owned(),
            model: DEFAULT_GEMINI_STT_MODEL.to_owned(),
            language: None,
            api_key: None,
            bearer_resolver: None,
            extra_headers: Vec::new(),
            connect_timeout: Duration::from_secs(10),
            read_timeout: Duration::from_secs(60),
            max_response_bytes: MAX_STT_RESPONSE_BYTES,
        }
    }
}

impl fmt::Debug for GeminiSttConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("GeminiSttConfig")
            .field("api_base", &self.api_base)
            .field("model", &self.model)
            .field("language", &self.language)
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
            .field("max_response_bytes", &self.max_response_bytes)
            .finish()
    }
}

impl GeminiSttConfig {
    /// Construct a Gemini STT config targeting `api_base`.
    #[must_use]
    pub fn for_base(api_base: impl Into<String>) -> Self {
        Self {
            api_base: api_base.into(),
            ..Self::default()
        }
    }

    /// Override the Gemini model identifier.
    #[must_use]
    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = model.into();
        self
    }

    /// Attach an optional spoken language hint.
    #[must_use]
    pub fn with_language(mut self, language: impl Into<String>) -> Self {
        self.language = Some(language.into());
        self
    }

    /// Attach a static Gemini API key (sent strictly via `x-goog-api-key`).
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

/// Cloud STT client targeting Google Gemini's native `:generateContent` endpoint.
#[derive(Debug, Clone)]
pub struct GeminiStt {
    config: GeminiSttConfig,
}

impl GeminiStt {
    /// Construct a new [`GeminiStt`] client from `config`.
    #[must_use]
    pub const fn new(config: GeminiSttConfig) -> Self {
        Self { config }
    }

    /// Active client configuration.
    #[must_use]
    pub const fn config(&self) -> &GeminiSttConfig {
        &self.config
    }
}

impl SttEngine for GeminiStt {
    fn transcribe(
        &mut self,
        pcm_16khz: &[f32],
        cancel: &CancelToken,
    ) -> Result<String, VoiceError> {
        cancel.check()?;
        if pcm_16khz.is_empty() {
            return Ok(String::new());
        }

        let url = build_gemini_stt_url(&self.config.api_base, &self.config.model)?;
        if let Some(lang) = self.config.language.as_deref() {
            if lang.chars().any(char::is_control) {
                return Err(VoiceError::InvalidInput(
                    "Gemini STT `language` parameter cannot contain CR, LF, or control characters"
                        .to_owned(),
                ));
            }
        }

        let pcm16 = f32_to_pcm16_samples(pcm_16khz);
        let wav_bytes = wav_from_pcm16(&pcm16);
        cancel.check()?;

        let resolved_key = resolve_credential(
            self.config.bearer_resolver.as_ref(),
            self.config.api_key.as_deref(),
        )?;
        let secrets = collect_secrets(
            resolved_key.as_deref(),
            self.config.api_key.as_deref(),
            &self.config.extra_headers,
        );

        let body_json = build_gemini_stt_request_json(
            &self.config.model,
            &wav_bytes,
            self.config.language.as_deref(),
        )
        .to_string();

        let mut headers = Vec::with_capacity(3 + self.config.extra_headers.len());
        headers.push(("Content-Type".to_owned(), "application/json".to_owned()));
        headers.push(("Accept".to_owned(), "application/json".to_owned()));
        if let Some(key) = resolved_key.as_deref() {
            headers.push(("x-goog-api-key".to_owned(), key.to_owned()));
        }
        headers.extend(self.config.extra_headers.iter().cloned());

        cancel.check()?;
        let mut stream = post_stream_cancellable(
            &url,
            &headers,
            body_json.as_bytes(),
            &secrets,
            self.config.connect_timeout,
            self.config.read_timeout,
            cancel,
            HttpErrorKind::Stt,
        )?;

        let raw_body = stream.read_bounded_body_cancellable(
            self.config.max_response_bytes.max(1),
            cancel,
            self.config.read_timeout,
            &secrets,
            HttpErrorKind::Stt,
        )?;
        parse_gemini_stt_response(&raw_body).map_err(|err| match err {
            VoiceError::Stt(msg) => VoiceError::Stt(redact_secrets(&msg, &secrets)),
            other => other,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
    use serde_json::Value;

    use super::{
        DEFAULT_GROQ_STT_MODEL, DEFAULT_XAI_STT_MODEL, DeepgramStt, DeepgramSttConfig,
        GROQ_STT_API_BASE, GeminiStt, GeminiSttConfig, OpenAiCompatStt, OpenAiCompatSttConfig,
        XaiStt, XaiSttConfig, build_deepgram_listen_url, build_gemini_stt_url,
        build_multipart_transcription_body, build_xai_multipart_stt_body,
        normalize_audio_transcriptions_url, normalize_xai_stt_url, parse_deepgram_stt_response,
        parse_gemini_stt_response, percent_encode_query_value,
    };
    use crate::llm_http::install_worker_exit_hook;
    use crate::stt::SttEngine;
    use crate::traits::{CancelToken, VoiceError};

    fn read_full_http_request(stream: &mut std::net::TcpStream) -> Vec<u8> {
        let mut raw = Vec::new();
        let mut chunk = [0u8; 4096];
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
        raw
    }

    #[test]
    fn url_normalization_and_deepgram_query_validation() {
        assert_eq!(
            normalize_audio_transcriptions_url("https://api.openai.com/v1"),
            "https://api.openai.com/v1/audio/transcriptions"
        );
        assert_eq!(
            normalize_audio_transcriptions_url("https://api.openai.com/v1/audio/transcriptions/"),
            "https://api.openai.com/v1/audio/transcriptions"
        );
        assert_eq!(
            normalize_audio_transcriptions_url("https://api.groq.com/openai/v1"),
            "https://api.groq.com/openai/v1/audio/transcriptions"
        );
        assert_eq!(
            normalize_audio_transcriptions_url("http://127.0.0.1:8080"),
            "http://127.0.0.1:8080/v1/audio/transcriptions"
        );

        assert_eq!(
            build_deepgram_listen_url("https://api.deepgram.com", "nova-3", true, Some("en-US"))
                .expect("valid deepgram url"),
            "https://api.deepgram.com/v1/listen?model=nova-3&smart_format=true&language=en-US"
        );
        assert_eq!(
            build_deepgram_listen_url("https://api.deepgram.com/v1", "nova-3+general", false, None)
                .expect("encodes plus"),
            "https://api.deepgram.com/v1/listen?model=nova-3%2Bgeneral&smart_format=false"
        );
        assert_eq!(percent_encode_query_value("a+b:c"), "a%2Bb%3Ac");

        for bad in [
            "",
            "nova-3&tier=injected",
            "nova-3=bad",
            "nova-3?foo=bar",
            "nova-3#frag",
            "../evil",
            "nova/3",
            "nova\\3",
            "nova 3",
            "nova-3\r\nX-Injected: 1",
        ] {
            assert!(
                build_deepgram_listen_url("https://api.deepgram.com", bad, true, None).is_err(),
                "must reject model `{bad}`"
            );
            assert!(
                build_deepgram_listen_url("https://api.deepgram.com", "nova-3", true, Some(bad))
                    .is_err()
                    || bad.is_empty(),
                "must reject language `{bad}`"
            );
        }
    }

    #[test]
    fn openai_stt_rejects_control_chars_in_model_language_and_prompt_before_http() {
        let payloads = [
            "whisper-1\r\n\r\n--x\r\nContent-Disposition: form-data; name=\"injected\"\r\n\r\npwn",
            "bad\nnewline",
            "bad\rcarriage",
            "bad\0nul",
            "bad\ttab",
            "bad\u{007f}del",
        ];

        for bad in payloads {
            // Invalid model rejected before any network call (unreachable port 1 would error as Stt if touched).
            let mut stt_model = OpenAiCompatStt::new(
                OpenAiCompatSttConfig::for_endpoint("http://127.0.0.1:1").with_model(bad),
            );
            let err = stt_model
                .transcribe(&[0.1; 16], &CancelToken::new())
                .expect_err("control chars in model must fail");
            assert!(
                matches!(err, VoiceError::InvalidInput(_)),
                "expected InvalidInput for model `{bad:?}`, got {err:?}"
            );

            // Invalid language rejected before any network call.
            let mut stt_lang = OpenAiCompatStt::new(
                OpenAiCompatSttConfig::for_endpoint("http://127.0.0.1:1").with_language(bad),
            );
            let err = stt_lang
                .transcribe(&[0.1; 16], &CancelToken::new())
                .expect_err("control chars in language must fail");
            assert!(
                matches!(err, VoiceError::InvalidInput(_)),
                "expected InvalidInput for language `{bad:?}`, got {err:?}"
            );

            // Invalid prompt rejected before any network call.
            let mut stt_prompt = OpenAiCompatStt::new(
                OpenAiCompatSttConfig::for_endpoint("http://127.0.0.1:1").with_prompt(bad),
            );
            let err = stt_prompt
                .transcribe(&[0.1; 16], &CancelToken::new())
                .expect_err("control chars in prompt must fail");
            assert!(
                matches!(err, VoiceError::InvalidInput(_)),
                "expected InvalidInput for prompt `{bad:?}`, got {err:?}"
            );
        }

        // Verify boundary collision avoidance advances when initial candidate appears in payload.
        let colliding_prompt = "mention ----SoftwakeSttBoundary00000000000000007f9a3c inside";
        let (boundary, body) = build_multipart_transcription_body(
            b"RIFFfake----SoftwakeSttBoundary00000000000000017f9a3c",
            "whisper-1",
            Some("en"),
            Some(colliding_prompt),
        )
        .expect("collision-safe multipart build");
        assert_eq!(boundary, "----SoftwakeSttBoundary00000000000000027f9a3c");
        assert!(String::from_utf8_lossy(&body).contains(colliding_prompt));
    }

    #[test]
    fn openai_stt_uploads_multipart_wav_uses_dynamic_bearer_and_parses_text() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let captured = Arc::new(Mutex::new(Vec::<u8>::new()));
        let captured_srv = Arc::clone(&captured);

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
            let req = read_full_http_request(&mut stream);
            *captured_srv.lock().expect("lock") = req;
            let body = r#"{"text":"  hello from cloud stt  "}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        });

        let cfg = OpenAiCompatSttConfig::for_endpoint(format!("http://{addr}/v1"))
            .with_model("gpt-4o-mini-transcribe")
            .with_language("en")
            .with_prompt("Softwake")
            .with_api_key("sk-static-fallback-ignored")
            .with_bearer_resolver(Arc::new(|| Ok(Some("xai-live-oauth-token".to_owned()))));

        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("sk-static-fallback-ignored"));
        assert!(dbg.contains("<redacted>"));

        let mut stt = OpenAiCompatStt::new(cfg);
        let cancel = CancelToken::new();

        // Empty audio must make zero network calls and return empty string.
        assert_eq!(stt.transcribe(&[], &cancel).expect("empty audio"), "");

        let transcript = stt
            .transcribe(&[0.0, 0.25, -0.25, 0.5], &cancel)
            .expect("transcribe succeeds");
        server.join().expect("server");

        assert_eq!(transcript, "hello from cloud stt");

        let raw = captured.lock().expect("lock");
        let header_end = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("header end");
        let headers = String::from_utf8_lossy(&raw[..header_end]);
        let body = &raw[header_end + 4..];

        assert!(headers.starts_with("POST /v1/audio/transcriptions HTTP/1.1\r\n"));
        assert!(
            headers
                .lines()
                .any(|line| line.eq_ignore_ascii_case("authorization: bearer xai-live-oauth-token")),
            "missing Authorization header in:\n{headers}"
        );
        assert!(
            headers
                .to_ascii_lowercase()
                .contains("content-type: multipart/form-data; boundary=")
        );
        assert!(body.windows(4).any(|w| w == b"RIFF"));
        assert!(body.windows(4).any(|w| w == b"WAVE"));
        let body_lossy = String::from_utf8_lossy(body);
        let model_pos = body_lossy
            .find("name=\"model\"\r\n\r\ngpt-4o-mini-transcribe")
            .expect("model part present");
        let response_format_pos = body_lossy
            .find("name=\"response_format\"\r\n\r\njson")
            .expect("response_format part present");
        let lang_pos = body_lossy
            .find("name=\"language\"\r\n\r\nen")
            .expect("language part present");
        let prompt_pos = body_lossy
            .find("name=\"prompt\"\r\n\r\nSoftwake")
            .expect("prompt part present");
        let file_pos = body_lossy
            .find("name=\"file\"; filename=\"audio.wav\"")
            .expect("file part present");
        assert!(
            model_pos < file_pos
                && response_format_pos < file_pos
                && lang_pos < file_pos
                && prompt_pos < file_pos,
            "OpenAI/Groq multipart text fields must precede file part"
        );
    }

    #[test]
    fn openai_stt_rejects_redirects_redacts_401_and_caps_response_size() {
        for status in [302u16, 307u16] {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
            let addr = listener.local_addr().expect("addr");
            let server = thread::spawn(move || {
                let (mut stream, _) = listener.accept().expect("accept");
                let _ = read_full_http_request(&mut stream);
                let resp = format!(
                    "HTTP/1.1 {status} Redirect\r\nLocation: http://127.0.0.1:1/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(resp.as_bytes());
            });
            let mut stt = OpenAiCompatStt::new(
                OpenAiCompatSttConfig::for_endpoint(format!("http://{addr}"))
                    .with_api_key("sk-redirect-secret"),
            );
            let err = stt
                .transcribe(&[0.1, 0.2], &CancelToken::new())
                .expect_err("redirect must fail");
            server.join().expect("server");
            let msg = err.to_string();
            assert!(matches!(err, VoiceError::Stt(_)));
            assert!(msg.contains(&status.to_string()) && msg.contains("redirect"));
            assert!(!msg.contains("sk-redirect-secret"));
        }

        // 401 must redact secret and drop untrusted response body.
        {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
            let addr = listener.local_addr().expect("addr");
            let server = thread::spawn(move || {
                let (mut stream, _) = listener.accept().expect("accept");
                let _ = read_full_http_request(&mut stream);
                let body = r#"{"error":"bad key sk-401-stt-secret"}"#;
                let resp = format!(
                    "HTTP/1.1 401 Unauthorized\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            });
            let mut stt = OpenAiCompatStt::new(
                OpenAiCompatSttConfig::for_endpoint(format!("http://{addr}"))
                    .with_api_key("sk-401-stt-secret"),
            );
            let err = stt
                .transcribe(&[0.1, 0.2], &CancelToken::new())
                .expect_err("401 must fail");
            server.join().expect("server");
            let msg = err.to_string();
            assert!(msg.contains("401"));
            assert!(!msg.contains("sk-401-stt-secret"));
            assert!(!msg.contains("bad key"));
        }

        // Response size cap prevents OOM on malicious oversized response.
        {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
            let addr = listener.local_addr().expect("addr");
            let server = thread::spawn(move || {
                let (mut stream, _) = listener.accept().expect("accept");
                let _ = read_full_http_request(&mut stream);
                let big = "a".repeat(2048);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{big}",
                    big.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            });
            let mut cfg = OpenAiCompatSttConfig::for_endpoint(format!("http://{addr}"));
            cfg.max_response_bytes = 256;
            let mut stt = OpenAiCompatStt::new(cfg);
            let err = stt
                .transcribe(&[0.1, 0.2], &CancelToken::new())
                .expect_err("oversized body must fail");
            server.join().expect("server");
            assert!(matches!(err, VoiceError::Stt(msg) if msg.contains("256 byte limit")));
        }
    }

    #[test]
    fn deepgram_stt_sends_token_header_raw_wav_and_parses_nested_transcript() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let captured = Arc::new(Mutex::new(Vec::<u8>::new()));
        let captured_srv = Arc::clone(&captured);

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
            let req = read_full_http_request(&mut stream);
            *captured_srv.lock().expect("lock") = req;
            let body = r#"{"results":{"channels":[{"alternatives":[{"transcript":"  turn on the desk lamp  "}]}]}}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        });

        let cfg = DeepgramSttConfig::for_base(format!("http://{addr}"))
            .with_model("nova-3")
            .with_language("en-US")
            .with_api_key("dg-secret-token-xyz");

        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("dg-secret-token-xyz"));
        assert!(dbg.contains("<redacted>"));

        let mut stt = DeepgramStt::new(cfg);
        let cancel = CancelToken::new();

        // Empty audio -> zero network I/O.
        assert_eq!(stt.transcribe(&[], &cancel).expect("empty audio"), "");

        let text = stt
            .transcribe(&[0.0, 0.5, -0.5, 0.25], &cancel)
            .expect("deepgram stt succeeds");
        server.join().expect("server");
        assert_eq!(text, "turn on the desk lamp");

        let raw = captured.lock().expect("lock");
        let header_end = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("header end");
        let headers = String::from_utf8_lossy(&raw[..header_end]);
        let body = &raw[header_end + 4..];

        assert!(
            headers.starts_with(
                "POST /v1/listen?model=nova-3&smart_format=true&language=en-US HTTP/1.1\r\n"
            ),
            "unexpected request line: {headers}"
        );
        assert!(
            headers
                .lines()
                .any(|line| line.eq_ignore_ascii_case("authorization: token dg-secret-token-xyz")),
            "missing Authorization Token header in:\n{headers}"
        );
        assert!(
            headers
                .lines()
                .any(|line| line.eq_ignore_ascii_case("content-type: audio/wav")),
            "missing audio/wav content-type in:\n{headers}"
        );
        assert!(body.starts_with(b"RIFF"));
        assert_eq!(&body[8..12], b"WAVE");

        // Silence/empty transcript parses cleanly to empty string.
        assert_eq!(
            parse_deepgram_stt_response(br#"{"results":{"channels":[]}}"#).expect("empty channels"),
            ""
        );
        assert_eq!(
            parse_deepgram_stt_response(
                br#"{"results":{"channels":[{"alternatives":[{"transcript":"   "}]}]}}"#
            )
            .expect("blank transcript"),
            ""
        );
    }

    #[test]
    fn stt_stalled_body_cancel_exits_worker_under_500ms_for_both_clients() {
        for use_deepgram in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
            let addr = listener.local_addr().expect("addr");
            let release_server = Arc::new(AtomicBool::new(false));
            let release_srv = Arc::clone(&release_server);

            let server = thread::spawn(move || {
                let (mut stream, _) = listener.accept().expect("accept");
                let _ = read_full_http_request(&mut stream);
                // Send 200 OK headers with Content-Length: 100 but stall after 5 bytes.
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{\"te",
                );
                let _ = stream.flush();
                let deadline = Instant::now() + Duration::from_secs(10);
                while !release_srv.load(Ordering::Acquire) && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(10));
                }
                drop(stream);
            });

            let cancel = CancelToken::new();
            let exit_rx = install_worker_exit_hook();
            let cancel_trigger = cancel.clone();
            let cancel_at = Arc::new(Mutex::new(None::<Instant>));
            let cancel_at_bg = Arc::clone(&cancel_at);

            let canceller = thread::spawn(move || {
                thread::sleep(Duration::from_millis(80));
                *cancel_at_bg.lock().expect("lock") = Some(Instant::now());
                cancel_trigger.cancel();
            });

            let err = if use_deepgram {
                let mut stt = DeepgramStt::new(
                    DeepgramSttConfig::for_base(format!("http://{addr}")).with_api_key("dg-key"),
                );
                stt.transcribe(&[0.1; 160], &cancel)
                    .expect_err("deepgram stalled body must cancel")
            } else {
                let mut stt = OpenAiCompatStt::new(
                    OpenAiCompatSttConfig::for_endpoint(format!("http://{addr}"))
                        .with_api_key("sk-key"),
                );
                stt.transcribe(&[0.1; 160], &cancel)
                    .expect_err("openai stalled body must cancel")
            };
            canceller.join().expect("canceller");

            let cancelled_at = cancel_at
                .lock()
                .expect("lock")
                .expect("cancel timestamp recorded");
            assert!(matches!(err, VoiceError::Cancelled), "got {err:?}");
            assert!(
                cancelled_at.elapsed() < Duration::from_millis(500),
                "STT cancel took {:?}",
                cancelled_at.elapsed()
            );
            assert!(
                exit_rx.recv_timeout(Duration::from_millis(500)).is_ok(),
                "STT worker thread did not exit promptly after cancel"
            );

            release_server.store(true, Ordering::Release);
            server.join().expect("server");
        }
    }

    #[test]
    fn deepgram_stt_rejects_redirects() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let _ = read_full_http_request(&mut stream);
            let _ = stream.write_all(
                b"HTTP/1.1 307 Temporary Redirect\r\nLocation: http://127.0.0.1:1/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        });
        let mut stt = DeepgramStt::new(
            DeepgramSttConfig::for_base(format!("http://{addr}")).with_api_key("dg-secret"),
        );
        let err = stt
            .transcribe(&[0.1; 32], &CancelToken::new())
            .expect_err("307 redirect must fail");
        server.join().expect("server");
        let msg = err.to_string();
        assert!(matches!(err, VoiceError::Stt(_)));
        assert!(msg.contains("307") && msg.contains("redirect"));
        assert!(!msg.contains("dg-secret"));
    }

    #[cfg(not(feature = "https"))]
    #[test]
    fn cloud_stt_https_guard_returns_actionable_error_without_https_feature() {
        let cancel = CancelToken::new();

        let mut openai =
            OpenAiCompatStt::new(OpenAiCompatSttConfig::default().with_api_key("sk-never-leak"));
        let err_oai = openai
            .transcribe(&[0.1; 16], &cancel)
            .expect_err("https without feature must fail");
        let msg_oai = err_oai.to_string();
        assert!(matches!(err_oai, VoiceError::Stt(_)));
        assert!(msg_oai.contains("--features https"));
        assert!(!msg_oai.contains("sk-never-leak"));

        let mut dg = DeepgramStt::new(DeepgramSttConfig::default().with_api_key("dg-never-leak"));
        let err_dg = dg
            .transcribe(&[0.1; 16], &cancel)
            .expect_err("https without feature must fail");
        let msg_dg = err_dg.to_string();
        assert!(matches!(err_dg, VoiceError::Stt(_)));
        assert!(msg_dg.contains("--features https"));
        assert!(!msg_dg.contains("dg-never-leak"));

        let mut xai = XaiStt::new(XaiSttConfig::default().with_api_key("xai-never-leak"));
        let xai_err = xai
            .transcribe(&[0.1; 16], &cancel)
            .expect_err("https without feature must fail");
        let xai_msg = xai_err.to_string();
        assert!(matches!(xai_err, VoiceError::Stt(_)));
        assert!(xai_msg.contains("--features https"));
        assert!(!xai_msg.contains("xai-never-leak"));

        let mut gem = GeminiStt::new(GeminiSttConfig::default().with_api_key("gem-never-leak"));
        let err_gem = gem
            .transcribe(&[0.1; 16], &cancel)
            .expect_err("https without feature must fail");
        let msg_gem = err_gem.to_string();
        assert!(matches!(err_gem, VoiceError::Stt(_)));
        assert!(msg_gem.contains("--features https"));
        assert!(!msg_gem.contains("gem-never-leak"));
    }

    #[test]
    fn xai_stt_url_normalization_multipart_field_ordering_and_contract() {
        assert_eq!(
            normalize_xai_stt_url("https://api.x.ai"),
            "https://api.x.ai/v1/stt"
        );
        assert_eq!(
            normalize_xai_stt_url("https://api.x.ai/v1"),
            "https://api.x.ai/v1/stt"
        );
        assert_eq!(
            normalize_xai_stt_url("https://api.x.ai/v1/stt/"),
            "https://api.x.ai/v1/stt"
        );
        assert_eq!(
            normalize_xai_stt_url("http://127.0.0.1:8080"),
            "http://127.0.0.1:8080/v1/stt"
        );
        assert_eq!(DEFAULT_XAI_STT_MODEL, "grok-voice-transcribe-2.0");

        // Without language: `model` before `file`, and NO `format` field.
        let (_b1, body_no_lang) =
            build_xai_multipart_stt_body(b"RIFFtestWAVE", DEFAULT_XAI_STT_MODEL, None)
                .expect("build without lang");
        let no_lang_str = String::from_utf8_lossy(&body_no_lang);
        let m1 = no_lang_str
            .find("name=\"model\"\r\n\r\ngrok-voice-transcribe-2.0")
            .expect("model");
        let f1 = no_lang_str
            .find("name=\"file\"; filename=\"audio.wav\"")
            .expect("file");
        assert!(m1 < f1, "xAI multipart model must precede file");
        assert!(
            !no_lang_str.contains("name=\"format\""),
            "format must be omitted when language is not set"
        );

        // Live HTTP contract test with language set (`model`, `language`, `format=true` before `file`).
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let captured = Arc::new(Mutex::new(Vec::<u8>::new()));
        let captured_srv = Arc::clone(&captured);

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
            *captured_srv.lock().expect("lock") = read_full_http_request(&mut stream);
            let body = r#"{"text":"  hello from xai stt  "}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        });

        let cfg = XaiSttConfig::for_endpoint(format!("http://{addr}/v1"))
            .with_language("en")
            .with_api_key("xai-static-ignored")
            .with_bearer_resolver(Arc::new(|| Ok(Some("xai-oauth-bearer-live".to_owned()))));
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("xai-static-ignored"));
        assert!(dbg.contains("<redacted>"));

        let mut stt = XaiStt::new(cfg);
        assert_eq!(stt.transcribe(&[], &CancelToken::new()).expect("empty"), "");
        let text = stt
            .transcribe(&[0.0, 0.25, -0.25, 0.5], &CancelToken::new())
            .expect("xai stt succeeds");
        server.join().expect("server");
        assert_eq!(text, "hello from xai stt");

        let raw = captured.lock().expect("lock");
        let header_end = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("header end");
        let headers = String::from_utf8_lossy(&raw[..header_end]);
        let body = String::from_utf8_lossy(&raw[header_end + 4..]);

        assert!(
            headers.starts_with("POST /v1/stt HTTP/1.1\r\n"),
            "{headers}"
        );
        assert!(
            headers.lines().any(
                |line| line.eq_ignore_ascii_case("authorization: bearer xai-oauth-bearer-live")
            ),
            "missing Bearer auth header in:\n{headers}"
        );
        let model_pos = body
            .find("name=\"model\"\r\n\r\ngrok-voice-transcribe-2.0")
            .expect("model");
        let lang_pos = body.find("name=\"language\"\r\n\r\nen").expect("language");
        let fmt_pos = body.find("name=\"format\"\r\n\r\ntrue").expect("format");
        let file_pos = body
            .find("name=\"file\"; filename=\"audio.wav\"")
            .expect("file");
        assert!(
            model_pos < lang_pos && lang_pos < fmt_pos && fmt_pos < file_pos,
            "xAI multipart ordering violation: model={model_pos} lang={lang_pos} fmt={fmt_pos} file={file_pos}"
        );
    }

    #[test]
    fn groq_stt_uses_openai_compat_with_groq_url_default_model_and_text_before_file() {
        assert_eq!(
            normalize_audio_transcriptions_url(GROQ_STT_API_BASE),
            "https://api.groq.com/openai/v1/audio/transcriptions"
        );
        assert_eq!(DEFAULT_GROQ_STT_MODEL, "whisper-large-v3-turbo");

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let captured = Arc::new(Mutex::new(Vec::<u8>::new()));
        let captured_srv = Arc::clone(&captured);

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
            *captured_srv.lock().expect("lock") = read_full_http_request(&mut stream);
            let body = r#"{"text":"groq turbo transcript"}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        });

        let mut stt = OpenAiCompatStt::new(
            OpenAiCompatSttConfig::for_endpoint(format!("http://{addr}/openai/v1"))
                .with_model(DEFAULT_GROQ_STT_MODEL)
                .with_api_key("gsk-secret-groq-key"),
        );
        let text = stt
            .transcribe(&[0.1, -0.1, 0.2, -0.2], &CancelToken::new())
            .expect("groq stt");
        server.join().expect("server");
        assert_eq!(text, "groq turbo transcript");

        let raw = captured.lock().expect("lock");
        let header_end = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("header end");
        let headers = String::from_utf8_lossy(&raw[..header_end]);
        let body = String::from_utf8_lossy(&raw[header_end + 4..]);
        assert!(
            headers.starts_with("POST /openai/v1/audio/transcriptions HTTP/1.1\r\n"),
            "{headers}"
        );
        assert!(
            headers
                .lines()
                .any(|line| line.eq_ignore_ascii_case("authorization: bearer gsk-secret-groq-key"))
        );
        let model_pos = body
            .find("name=\"model\"\r\n\r\nwhisper-large-v3-turbo")
            .expect("groq model");
        let file_pos = body
            .find("name=\"file\"; filename=\"audio.wav\"")
            .expect("file");
        assert!(model_pos < file_pos);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn gemini_stt_sends_x_goog_api_key_inline_wav_and_filters_thought_parts() {
        assert_eq!(
            build_gemini_stt_url("https://generativelanguage.googleapis.com", "gemini-4-neon")
                .expect("valid url"),
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-4-neon:generateContent"
        );
        assert_eq!(
            build_gemini_stt_url(
                "https://generativelanguage.googleapis.com/v1beta/",
                "gemini-2.5-flash"
            )
            .expect("valid url"),
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-flash:generateContent"
        );
        for bad in [
            "",
            "../evil",
            "gemini?key=leak",
            "gemini/bad",
            "gemini\nbad",
        ] {
            assert!(
                build_gemini_stt_url("https://generativelanguage.googleapis.com", bad).is_err(),
                "must reject `{bad}`"
            );
        }

        // Empty/silent candidates return Ok("") cleanly.
        assert_eq!(
            parse_gemini_stt_response(br#"{"candidates":[]}"#).expect("empty candidates"),
            ""
        );
        assert_eq!(
            parse_gemini_stt_response(
                br#"{"candidates":[{"finishReason":"STOP","content":{"parts":[]}}]}"#
            )
            .expect("normal silent stop"),
            ""
        );
        // Thought-only exhaustion must surface a diagnostic Stt error.
        let thought_err = parse_gemini_stt_response(
            br#"{"candidates":[{"finishReason":"MAX_TOKENS","content":{"parts":[{"thought":true,"text":"just thinking"}]}}]}"#,
        )
        .expect_err("thought-only must fail with diagnostics");
        let thought_msg = thought_err.to_string();
        assert!(thought_msg.contains("MAX_TOKENS"), "{thought_msg}");
        assert!(
            thought_msg.contains("thought_parts_skipped=1"),
            "{thought_msg}"
        );

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let captured = Arc::new(Mutex::new(Vec::<u8>::new()));
        let captured_srv = Arc::clone(&captured);

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
            *captured_srv.lock().expect("lock") = read_full_http_request(&mut stream);
            let body = r#"{"candidates":[{"content":{"role":"model","parts":[{"thought":true,"text":"Internal chain of thought must be skipped."},{"text":"  check the weather "},{"text":"in Austin  "}]}}]}"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        });

        let cfg = GeminiSttConfig::for_base(format!("http://{addr}"))
            .with_model("gemini-4-neon")
            .with_language("en")
            .with_api_key("gem-stt-secret-key-99");
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("gem-stt-secret-key-99"));
        assert!(dbg.contains("<redacted>"));

        let mut stt = GeminiStt::new(cfg);
        assert_eq!(stt.transcribe(&[], &CancelToken::new()).expect("empty"), "");
        let text = stt
            .transcribe(&[0.0, 0.3, -0.3, 0.6], &CancelToken::new())
            .expect("gemini stt succeeds");
        server.join().expect("server");
        assert_eq!(text, "check the weather in Austin");
        assert!(!text.contains("Internal chain of thought"));

        let raw = captured.lock().expect("lock");
        let header_end = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("header end");
        let headers = String::from_utf8_lossy(&raw[..header_end]);
        let body: Value = serde_json::from_slice(&raw[header_end + 4..]).expect("json body");

        assert!(
            headers.starts_with("POST /v1beta/models/gemini-4-neon:generateContent HTTP/1.1\r\n"),
            "{headers}"
        );
        assert!(
            !headers.contains("?key=") && !headers.contains("&key="),
            "must never place Gemini key in URL"
        );
        assert!(
            headers
                .lines()
                .any(|line| line.eq_ignore_ascii_case("x-goog-api-key: gem-stt-secret-key-99")),
            "missing x-goog-api-key header in:\n{headers}"
        );
        let parts = body["contents"][0]["parts"].as_array().expect("parts");
        assert_eq!(parts.len(), 2);
        assert!(
            parts[0]["text"]
                .as_str()
                .expect("prompt text")
                .contains("Spoken language hint: en")
        );
        assert_eq!(parts[1]["inlineData"]["mimeType"], "audio/wav");
        let wav_b64 = parts[1]["inlineData"]["data"].as_str().expect("b64 wav");
        let wav = BASE64_STANDARD.decode(wav_b64).expect("valid base64 wav");
        assert!(wav.starts_with(b"RIFF"));
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(
            body["generationConfig"]["maxOutputTokens"],
            super::DEFAULT_GEMINI_STT_MAX_OUTPUT_TOKENS
        );
        assert_eq!(
            body["generationConfig"]["thinkingConfig"],
            serde_json::json!({ "thinkingLevel": "low" })
        );

        // Verify thinkingConfig family selection & diagnostic errors for Gemini STT.
        let v25_req = super::build_gemini_stt_request_json("gemini-2.5-flash", b"RIFF", None);
        assert_eq!(v25_req["generationConfig"]["maxOutputTokens"], 4096);
        assert_eq!(
            v25_req["generationConfig"]["thinkingConfig"],
            serde_json::json!({ "thinkingBudget": 0 })
        );
        let v20_req = super::build_gemini_stt_request_json("gemini-2.0-flash", b"RIFF", None);
        assert!(v20_req["generationConfig"].get("thinkingConfig").is_none());

        let blocked_err = parse_gemini_stt_response(
            br#"{"promptFeedback":{"blockReason":"PROHIBITED_CONTENT"},"candidates":[]}"#,
        )
        .expect_err("blockReason must fail");
        assert!(
            blocked_err.to_string().contains("PROHIBITED_CONTENT"),
            "{blocked_err}"
        );

        let safety_err = parse_gemini_stt_response(
            br#"{"candidates":[{"finishReason":"SAFETY","content":{"parts":[]}}]}"#,
        )
        .expect_err("abnormal finishReason with empty text must fail");
        assert!(safety_err.to_string().contains("SAFETY"), "{safety_err}");
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn xai_and_gemini_stt_reject_redirects_redact_401_and_cancel_under_500ms() {
        // Redirect & 401 redaction for both XaiStt and GeminiStt.
        for use_gemini in [false, true] {
            // 302 redirect rejected
            {
                let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
                let addr = listener.local_addr().expect("addr");
                let server = thread::spawn(move || {
                    let (mut stream, _) = listener.accept().expect("accept");
                    let _ = read_full_http_request(&mut stream);
                    let _ = stream.write_all(
                        b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                });
                let err = if use_gemini {
                    let mut stt = GeminiStt::new(
                        GeminiSttConfig::for_base(format!("http://{addr}"))
                            .with_api_key("gem-redir-secret"),
                    );
                    stt.transcribe(&[0.1; 16], &CancelToken::new())
                        .expect_err("redirect")
                } else {
                    let mut stt = XaiStt::new(
                        XaiSttConfig::for_endpoint(format!("http://{addr}"))
                            .with_api_key("xai-redir-secret"),
                    );
                    stt.transcribe(&[0.1; 16], &CancelToken::new())
                        .expect_err("redirect")
                };
                server.join().expect("server");
                let msg = err.to_string();
                assert!(matches!(err, VoiceError::Stt(_)));
                assert!(msg.contains("302") && msg.contains("redirect"));
                assert!(!msg.contains("redir-secret"));
            }

            // 401/403 secret redaction + dropped body
            {
                let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
                let addr = listener.local_addr().expect("addr");
                let server = thread::spawn(move || {
                    let (mut stream, _) = listener.accept().expect("accept");
                    let _ = read_full_http_request(&mut stream);
                    let body = r#"{"error":"denied secret-403-token"}"#;
                    let resp = format!(
                        "HTTP/1.1 403 Forbidden\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                });
                let err = if use_gemini {
                    let mut stt = GeminiStt::new(
                        GeminiSttConfig::for_base(format!("http://{addr}"))
                            .with_api_key("secret-403-token"),
                    );
                    stt.transcribe(&[0.1; 16], &CancelToken::new())
                        .expect_err("403")
                } else {
                    let mut stt = XaiStt::new(
                        XaiSttConfig::for_endpoint(format!("http://{addr}"))
                            .with_api_key("secret-403-token"),
                    );
                    stt.transcribe(&[0.1; 16], &CancelToken::new())
                        .expect_err("403")
                };
                server.join().expect("server");
                let msg = err.to_string();
                assert!(msg.contains("403"));
                assert!(!msg.contains("secret-403-token"));
                assert!(!msg.contains("denied"));
            }

            // Stalled-body cancel exits worker under 500 ms.
            {
                let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
                let addr = listener.local_addr().expect("addr");
                let release_server = Arc::new(AtomicBool::new(false));
                let release_srv = Arc::clone(&release_server);
                let server = thread::spawn(move || {
                    let (mut stream, _) = listener.accept().expect("accept");
                    let _ = read_full_http_request(&mut stream);
                    let _ = stream.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 100\r\nConnection: close\r\n\r\n{\"ca",
                    );
                    let _ = stream.flush();
                    let deadline = Instant::now() + Duration::from_secs(10);
                    while !release_srv.load(Ordering::Acquire) && Instant::now() < deadline {
                        thread::sleep(Duration::from_millis(10));
                    }
                    drop(stream);
                });

                let cancel = CancelToken::new();
                let exit_rx = install_worker_exit_hook();
                let cancel_trigger = cancel.clone();
                let cancel_at = Arc::new(Mutex::new(None::<Instant>));
                let cancel_at_bg = Arc::clone(&cancel_at);
                let canceller = thread::spawn(move || {
                    thread::sleep(Duration::from_millis(80));
                    *cancel_at_bg.lock().expect("lock") = Some(Instant::now());
                    cancel_trigger.cancel();
                });

                let err = if use_gemini {
                    let mut stt = GeminiStt::new(
                        GeminiSttConfig::for_base(format!("http://{addr}")).with_api_key("gem-key"),
                    );
                    stt.transcribe(&[0.1; 160], &cancel)
                        .expect_err("gemini cancel")
                } else {
                    let mut stt = XaiStt::new(
                        XaiSttConfig::for_endpoint(format!("http://{addr}"))
                            .with_api_key("xai-key"),
                    );
                    stt.transcribe(&[0.1; 160], &cancel)
                        .expect_err("xai cancel")
                };
                canceller.join().expect("canceller");

                let cancelled_at = cancel_at.lock().expect("lock").expect("ts");
                assert!(matches!(err, VoiceError::Cancelled), "got {err:?}");
                assert!(cancelled_at.elapsed() < Duration::from_millis(500));
                assert!(exit_rx.recv_timeout(Duration::from_millis(500)).is_ok());

                release_server.store(true, Ordering::Release);
                server.join().expect("server");
            }
        }
    }
}
