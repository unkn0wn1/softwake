//! Pluggable cloud speech-to-text clients implementing [`SttEngine`]:
//! - [`OpenAiCompatStt`]: `POST <base>/audio/transcriptions` (`multipart/form-data`
//!   WAV upload supporting `OpenAI` `gpt-4o-mini-transcribe`/`whisper-1`, Groq Whisper,
//!   xAI STT, and custom OpenAI-compatible STT endpoints).
//! - [`DeepgramStt`]: `POST <base>/v1/listen` (raw WAV upload with `Authorization: Token`,
//!   strictly validated/percent-encoded query parameters, and zero multipart overhead).
//!
//! Both clients reuse the hardened cancellable HTTP/1.1 transport in `llm_http`
//! (non-blocking `socket2` TCP connect cancel, `rustls`/`webpki-roots` TLS,
//! `.redirects(0)` / `3xx` rejection, `401`/`403` no-body + secret redaction,
//! bounded response bodies, and `< 500 ms` cancel worker teardown).

use std::fmt;
use std::fmt::Write as _;
use std::time::Duration;

use serde_json::Value;

use crate::llm::BearerResolver;
use crate::llm_http::{
    HttpErrorKind, collect_secrets, debug_redacted_headers, post_stream_cancellable,
    redact_secrets, resolve_credential,
};
use crate::pcm_wav::wav_from_pcm16;
use crate::stt::SttEngine;
use crate::traits::{CancelToken, VoiceError};
use crate::xai_s2s::f32_to_pcm16_samples;

/// Default `OpenAI` Audio API base URL.
pub const OPENAI_STT_API_BASE: &str = "https://api.openai.com/v1";

/// Default `OpenAI` transcription model identifier.
pub const DEFAULT_OPENAI_STT_MODEL: &str = "gpt-4o-mini-transcribe";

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

    // Part 1: audio.wav binary payload
    body.extend_from_slice(b"--");
    body.extend_from_slice(boundary.as_bytes());
    body.extend_from_slice(
        b"\r\nContent-Disposition: form-data; name=\"file\"; filename=\"audio.wav\"\r\nContent-Type: audio/wav\r\n\r\n",
    );
    body.extend_from_slice(wav_bytes);
    body.extend_from_slice(b"\r\n");

    // Helper for text form fields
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

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    use super::{
        DeepgramStt, DeepgramSttConfig, OpenAiCompatStt, OpenAiCompatSttConfig,
        build_deepgram_listen_url, build_multipart_transcription_body,
        normalize_audio_transcriptions_url, parse_deepgram_stt_response,
        percent_encode_query_value,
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
        assert!(body_lossy.contains("name=\"file\"; filename=\"audio.wav\""));
        assert!(body_lossy.contains("name=\"model\"\r\n\r\ngpt-4o-mini-transcribe"));
        assert!(body_lossy.contains("name=\"response_format\"\r\n\r\njson"));
        assert!(body_lossy.contains("name=\"language\"\r\n\r\nen"));
        assert!(body_lossy.contains("name=\"prompt\"\r\n\r\nSoftwake"));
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
    }
}
