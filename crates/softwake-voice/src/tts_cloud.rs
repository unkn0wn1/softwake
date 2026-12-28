//! Pluggable streaming cloud text-to-speech clients implementing [`TtsEngine`]:
//! - [`OpenAiCompatTts`]: `POST <base>/audio/speech` (`response_format: "pcm"`,
//!   streaming `24 kHz` signed 16-bit LE mono PCM through stateful
//!   [`softwake_audio::StreamingResampler`] down to `16 kHz` `f32`).
//! - [`XaiTts`]: `POST https://api.x.ai/v1/tts` (`voice_id`, `language`,
//!   `output_format: { codec: "pcm", sample_rate: 16000 }`, streaming raw PCM
//!   with zero resampling at `16 kHz` or stateful resampling at `24 kHz`).
//! - [`GeminiTts`]: `POST <base>/v1beta/models/<model>:streamGenerateContent?alt=sse`
//!   authenticated strictly via `x-goog-api-key` header, streaming base64 `s16le` PCM
//!   from SSE `data:` frames (or single JSON fallback) through [`Pcm16StreamDecoder`].
//! - [`ElevenLabsTts`]: `POST <base>/v1/text-to-speech/<voice_id>/stream?output_format=...`
//!   authenticated strictly via `xi-api-key` header (never query params), streaming
//!   `pcm_16000` (zero resampling) or `pcm_24000` (via [`softwake_audio::StreamingResampler`]).
//!
//! All clients decode `s16le` PCM **incrementally as HTTP chunks arrive** (carrying
//! over any trailing odd byte across arbitrary TCP/chunk boundaries) and reuse the
//! hardened cancellable HTTP/1.1 transport in `llm_http` for `.redirects(0)` / `3xx`
//! rejection, `401`/`403` no-body secret redaction, and `< 500 ms` cancel teardown.

use std::fmt;
use std::io::BufReader;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use softwake_audio::StreamingResampler;

use crate::llm::BearerResolver;
use crate::llm_gemini::build_gemini_stream_url;
use crate::llm_http::{
    HttpErrorKind, collect_secrets, debug_redacted_headers, post_stream_cancellable,
    read_line_cancellable_for, redact_secrets, resolve_credential,
};
use crate::traits::{CancelToken, VoiceError};
use crate::tts::{TTS_OUTPUT_SAMPLE_RATE_HZ, TtsEngine, sanitize_tts_text};
use crate::vision::GEMINI_API_BASE;
use crate::xai_oauth::XAI_API_BASE;

/// Default `OpenAI` Audio API base URL.
pub const OPENAI_TTS_API_BASE: &str = "https://api.openai.com/v1";

/// Default `OpenAI` TTS model identifier.
pub const DEFAULT_OPENAI_TTS_MODEL: &str = "gpt-4o-mini-tts";

/// Default `OpenAI` TTS voice identifier.
pub const DEFAULT_OPENAI_TTS_VOICE: &str = "alloy";

/// Default xAI TTS voice identifier (`POST https://api.x.ai/v1/tts`).
pub const DEFAULT_XAI_TTS_VOICE: &str = "eve";

/// Default xAI TTS language setting (`"auto"` or BCP-47 tag such as `"en"`).
pub const DEFAULT_XAI_TTS_LANGUAGE: &str = "auto";

/// Default xAI TTS PCM sample rate (`16 kHz`, zero resampling required).
pub const DEFAULT_XAI_TTS_SAMPLE_RATE_HZ: u32 = 16_000;

/// Default Google Gemini TTS model identifier.
pub const DEFAULT_GEMINI_TTS_MODEL: &str = "gemini-3.8-flash-tts";

/// Default Google Gemini TTS prebuilt voice name.
pub const DEFAULT_GEMINI_TTS_VOICE: &str = "Kore";

/// Default PCM sample rate emitted by Google Gemini TTS (`audio/L16;codec=pcm;rate=24000`).
pub const GEMINI_TTS_DEFAULT_PCM_RATE_HZ: u32 = 24_000;

/// Maximum bounded JSON response size accepted if Gemini TTS responds with `application/json` (`32 MiB`).
pub const GEMINI_TTS_MAX_JSON_RESPONSE_BYTES: usize = 32 * 1024 * 1024;

/// Default `ElevenLabs` API base URL.
pub const ELEVENLABS_API_BASE: &str = "https://api.elevenlabs.io";

/// Default `ElevenLabs` low-latency streaming TTS model identifier.
pub const DEFAULT_ELEVENLABS_MODEL: &str = "eleven_flash_v2_5";

/// Default `ElevenLabs` public voice identifier (George).
pub const DEFAULT_ELEVENLABS_VOICE_ID: &str = "JBFqnCBsd6RMkjVDRZzb";

/// Native PCM sample rate emitted by `OpenAI` / xAI `response_format: "pcm"` streams (`24 kHz`).
pub const OPENAI_TTS_PCM_RATE_HZ: u32 = 24_000;

/// Default number of `16 kHz` samples emitted per `on_chunk` callback (`1_600` = `100 ms`).
pub const DEFAULT_CLOUD_TTS_CHUNK_SAMPLES_16KHZ: usize = 1_600;

/// Normalize a base URL or full endpoint into `<base>/audio/speech`.
///
/// Accepts:
/// - `https://api.openai.com/v1` -> `https://api.openai.com/v1/audio/speech`
/// - `https://api.openai.com/v1/audio/speech` -> unchanged
/// - `http://127.0.0.1:8080` -> `http://127.0.0.1:8080/v1/audio/speech`
#[must_use]
pub fn normalize_audio_speech_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.ends_with("/v1/audio/speech") || trimmed.ends_with("/audio/speech") {
        trimmed.to_owned()
    } else if trimmed.ends_with("/v1") {
        format!("{trimmed}/audio/speech")
    } else {
        format!("{trimmed}/v1/audio/speech")
    }
}

/// Incremental signed 16-bit little-endian (`s16le`) mono PCM decoder + optional
/// stateful polyphase resampler to `16 kHz` `f32`.
///
/// Handles arbitrary chunk boundaries (including 1-byte and 3-byte odd splits)
/// without sample framing corruption or clicks across chunk boundaries.
struct Pcm16StreamDecoder {
    carry: Option<u8>,
    resampler: Option<StreamingResampler>,
    pending_16k: Vec<f32>,
    chunk_samples: usize,
}

impl Pcm16StreamDecoder {
    fn new(src_rate_hz: u32, chunk_samples: usize) -> Result<Self, VoiceError> {
        let resampler = if src_rate_hz == TTS_OUTPUT_SAMPLE_RATE_HZ {
            None
        } else {
            let r =
                StreamingResampler::new(src_rate_hz, TTS_OUTPUT_SAMPLE_RATE_HZ).map_err(|err| {
                    VoiceError::Tts(format!("failed to initialize TTS resampler: {err}"))
                })?;
            Some(r)
        };
        let chunk_samples = chunk_samples.max(1);
        Ok(Self {
            carry: None,
            resampler,
            pending_16k: Vec::with_capacity(chunk_samples.saturating_mul(2)),
            chunk_samples,
        })
    }

    fn push_bytes(
        &mut self,
        bytes: &[u8],
        cancel: &CancelToken,
        on_chunk: &mut dyn FnMut(&[f32]) -> Result<(), VoiceError>,
    ) -> Result<(), VoiceError> {
        cancel.check()?;
        if bytes.is_empty() {
            return Ok(());
        }

        let mut slice = bytes;
        let est_samples = usize::midpoint(bytes.len(), usize::from(self.carry.is_some()));
        let mut decoded_src = Vec::with_capacity(est_samples);

        if let Some(lo) = self.carry.take() {
            let hi = slice[0];
            let sample = i16::from_le_bytes([lo, hi]);
            decoded_src.push(f32::from(sample) / 32_768.0);
            slice = &slice[1..];
        }

        let mut pairs = slice.chunks_exact(2);
        for pair in &mut pairs {
            let sample = i16::from_le_bytes([pair[0], pair[1]]);
            decoded_src.push(f32::from(sample) / 32_768.0);
        }
        if let [odd] = pairs.remainder() {
            self.carry = Some(*odd);
        }

        if decoded_src.is_empty() {
            return Ok(());
        }

        if let Some(resampler) = &mut self.resampler {
            let resampled = resampler.process_vec(&decoded_src);
            self.pending_16k.extend_from_slice(&resampled);
        } else {
            self.pending_16k.extend_from_slice(&decoded_src);
        }

        self.drain_full_chunks(cancel, on_chunk)
    }

    fn drain_full_chunks(
        &mut self,
        cancel: &CancelToken,
        on_chunk: &mut dyn FnMut(&[f32]) -> Result<(), VoiceError>,
    ) -> Result<(), VoiceError> {
        let mut offset = 0usize;
        while self.pending_16k.len().saturating_sub(offset) >= self.chunk_samples {
            cancel.check()?;
            let end = offset + self.chunk_samples;
            if let Err(err) = on_chunk(&self.pending_16k[offset..end]) {
                self.pending_16k.drain(..offset);
                return Err(err);
            }
            offset = end;
            cancel.check()?;
        }
        if offset > 0 {
            self.pending_16k.drain(..offset);
        }
        Ok(())
    }

    fn finish(
        &mut self,
        cancel: &CancelToken,
        on_chunk: &mut dyn FnMut(&[f32]) -> Result<(), VoiceError>,
    ) -> Result<(), VoiceError> {
        cancel.check()?;
        // Any stray trailing odd byte at EOF cannot form a full s16le sample.
        self.carry = None;
        self.drain_full_chunks(cancel, on_chunk)?;
        if !self.pending_16k.is_empty() {
            cancel.check()?;
            let tail = std::mem::take(&mut self.pending_16k);
            on_chunk(&tail)?;
            cancel.check()?;
        }
        Ok(())
    }
}

/// Configuration for [`OpenAiCompatTts`].
#[derive(Clone)]
pub struct OpenAiCompatTtsConfig {
    /// Full OpenAI-compatible speech endpoint URL
    /// (default: `"https://api.openai.com/v1/audio/speech"`).
    pub endpoint: String,
    /// TTS model identifier (default: `"gpt-4o-mini-tts"`).
    pub model: String,
    /// Voice identifier (default: `"alloy"`).
    pub voice: String,
    /// Optional speech speed multiplier (omitted from JSON when `None`).
    pub speed: Option<f32>,
    /// Optional style/delivery instructions (omitted from JSON when `None` or blank).
    pub instructions: Option<String>,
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
    /// Number of `16 kHz` samples delivered per `on_chunk` callback (default: `1_600` = `100 ms`).
    pub chunk_samples_16khz: usize,
}

impl Default for OpenAiCompatTtsConfig {
    fn default() -> Self {
        Self {
            endpoint: normalize_audio_speech_url(OPENAI_TTS_API_BASE),
            model: DEFAULT_OPENAI_TTS_MODEL.to_owned(),
            voice: DEFAULT_OPENAI_TTS_VOICE.to_owned(),
            speed: None,
            instructions: None,
            api_key: None,
            bearer_resolver: None,
            extra_headers: Vec::new(),
            connect_timeout: Duration::from_secs(10),
            read_timeout: Duration::from_secs(60),
            chunk_samples_16khz: DEFAULT_CLOUD_TTS_CHUNK_SAMPLES_16KHZ,
        }
    }
}

impl fmt::Debug for OpenAiCompatTtsConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OpenAiCompatTtsConfig")
            .field("endpoint", &self.endpoint)
            .field("model", &self.model)
            .field("voice", &self.voice)
            .field("speed", &self.speed)
            .field("instructions", &self.instructions)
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
            .field("chunk_samples_16khz", &self.chunk_samples_16khz)
            .finish()
    }
}

impl OpenAiCompatTtsConfig {
    /// Construct a configuration pointing at `endpoint` (accepts a base URL like
    /// `https://api.openai.com/v1` or a full `/audio/speech` URL).
    #[must_use]
    pub fn for_endpoint(endpoint: impl AsRef<str>) -> Self {
        Self {
            endpoint: normalize_audio_speech_url(endpoint.as_ref()),
            ..Self::default()
        }
    }

    /// Override the TTS model identifier.
    #[must_use]
    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = model.into();
        self
    }

    /// Override the voice identifier.
    #[must_use]
    pub fn with_voice(mut self, voice: impl Into<String>) -> Self {
        self.voice = voice.into();
        self
    }

    /// Set an optional speech speed multiplier.
    #[must_use]
    pub const fn with_speed(mut self, speed: f32) -> Self {
        self.speed = Some(speed);
        self
    }

    /// Set optional delivery instructions.
    #[must_use]
    pub fn with_instructions(mut self, instructions: impl Into<String>) -> Self {
        self.instructions = Some(instructions.into());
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

    /// Override the `16 kHz` output chunk size in samples.
    #[must_use]
    pub const fn with_chunk_samples(mut self, samples: usize) -> Self {
        self.chunk_samples_16khz = samples;
        self
    }
}

/// Build the JSON payload for `POST /audio/speech` requesting raw `pcm` streaming.
#[must_use]
pub fn build_openai_tts_request_json(config: &OpenAiCompatTtsConfig, text: &str) -> Value {
    let mut payload = Map::new();
    payload.insert("model".to_owned(), Value::String(config.model.clone()));
    payload.insert("input".to_owned(), Value::String(text.to_owned()));
    payload.insert("voice".to_owned(), Value::String(config.voice.clone()));
    payload.insert(
        "response_format".to_owned(),
        Value::String("pcm".to_owned()),
    );
    if let Some(speed) = config.speed.filter(|s| s.is_finite()) {
        payload.insert("speed".to_owned(), json!(speed));
    }
    if let Some(instructions) = config
        .instructions
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        payload.insert(
            "instructions".to_owned(),
            Value::String(instructions.to_owned()),
        );
    }
    Value::Object(payload)
}

/// Streaming cloud TTS client targeting `OpenAI`-compatible `POST /audio/speech` endpoints.
#[derive(Debug, Clone)]
pub struct OpenAiCompatTts {
    config: OpenAiCompatTtsConfig,
}

impl OpenAiCompatTts {
    /// Construct a new [`OpenAiCompatTts`] client from `config`.
    #[must_use]
    pub const fn new(config: OpenAiCompatTtsConfig) -> Self {
        Self { config }
    }

    /// Active client configuration.
    #[must_use]
    pub const fn config(&self) -> &OpenAiCompatTtsConfig {
        &self.config
    }
}

impl TtsEngine for OpenAiCompatTts {
    fn synthesize_16khz(
        &mut self,
        text: &str,
        cancel: &CancelToken,
        on_chunk: &mut dyn FnMut(&[f32]) -> Result<(), VoiceError>,
    ) -> Result<(), VoiceError> {
        cancel.check()?;
        let cleaned = sanitize_tts_text(text);
        if cleaned.is_empty() {
            return Ok(());
        }

        if self.config.model.trim().is_empty() {
            return Err(VoiceError::InvalidInput(
                "OpenAI-compatible TTS model cannot be empty".to_owned(),
            ));
        }
        if self.config.voice.trim().is_empty() {
            return Err(VoiceError::InvalidInput(
                "OpenAI-compatible TTS voice cannot be empty".to_owned(),
            ));
        }

        let resolved_key = resolve_credential(
            self.config.bearer_resolver.as_ref(),
            self.config.api_key.as_deref(),
        )?;
        let secrets = collect_secrets(
            resolved_key.as_deref(),
            self.config.api_key.as_deref(),
            &self.config.extra_headers,
        );

        let body_json = build_openai_tts_request_json(&self.config, &cleaned).to_string();
        let mut headers = Vec::with_capacity(3 + self.config.extra_headers.len());
        headers.push(("Content-Type".to_owned(), "application/json".to_owned()));
        headers.push(("Accept".to_owned(), "application/octet-stream".to_owned()));
        if let Some(token) = resolved_key.as_deref() {
            headers.push(("Authorization".to_owned(), format!("Bearer {token}")));
        }
        headers.extend(self.config.extra_headers.iter().cloned());

        cancel.check()?;
        let mut stream = post_stream_cancellable(
            &self.config.endpoint,
            &headers,
            body_json.as_bytes(),
            &secrets,
            self.config.connect_timeout,
            self.config.read_timeout,
            cancel,
            HttpErrorKind::Tts,
        )?;

        let mut decoder =
            Pcm16StreamDecoder::new(OPENAI_TTS_PCM_RATE_HZ, self.config.chunk_samples_16khz)?;
        let mut last_activity = Instant::now();
        while let Some(chunk) = stream.next_chunk_cancellable(
            cancel,
            &mut last_activity,
            self.config.read_timeout,
            &secrets,
            HttpErrorKind::Tts,
        )? {
            decoder.push_bytes(&chunk, cancel, on_chunk)?;
        }
        decoder.finish(cancel, on_chunk)
    }
}

/// Supported raw PCM output formats for [`ElevenLabsTts`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ElevenLabsOutputFormat {
    /// `pcm_16000` — signed 16-bit LE mono at `16 kHz` (zero resampling required).
    #[default]
    Pcm16000,
    /// `pcm_24000` — signed 16-bit LE mono at `24 kHz` (streamed through `StreamingResampler`).
    Pcm24000,
}

impl ElevenLabsOutputFormat {
    /// Query parameter value for `output_format=...`.
    #[must_use]
    pub const fn as_query_str(self) -> &'static str {
        match self {
            Self::Pcm16000 => "pcm_16000",
            Self::Pcm24000 => "pcm_24000",
        }
    }

    /// Native PCM sample rate in Hz for this format.
    #[must_use]
    pub const fn sample_rate_hz(self) -> u32 {
        match self {
            Self::Pcm16000 => 16_000,
            Self::Pcm24000 => 24_000,
        }
    }
}

/// Validate an `ElevenLabs` `voice_id` strictly before interpolating it into
/// `/v1/text-to-speech/<voice_id>/stream`.
///
/// Rejects empty strings, `..` path-traversal sequences, and any byte outside ASCII
/// alphanumeric plus `.`, `_`, and `-` (blocking `/`, `\`, `?`, `#`, whitespace, and
/// control characters).
///
/// # Errors
///
/// Returns a descriptive error string when `voice_id` is empty or contains unsafe bytes.
pub fn validate_elevenlabs_voice_id(voice_id: &str) -> Result<(), String> {
    if voice_id.is_empty() {
        return Err("ElevenLabs voice_id cannot be empty".to_owned());
    }
    if voice_id.contains("..") {
        return Err(format!(
            "ElevenLabs voice_id `{voice_id}` cannot contain `..`"
        ));
    }
    if !voice_id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(format!(
            "ElevenLabs voice_id `{voice_id}` contains invalid characters (allowed: ASCII alphanumeric, `.`, `_`, `-`)"
        ));
    }
    Ok(())
}

/// Build the validated `ElevenLabs` streaming TTS URL.
///
/// Never places API keys in the query string.
///
/// # Errors
///
/// Returns [`VoiceError::InvalidInput`] if `api_base` is empty or `voice_id` fails
/// [`validate_elevenlabs_voice_id`].
pub fn build_elevenlabs_stream_url(
    api_base: &str,
    voice_id: &str,
    output_format: ElevenLabsOutputFormat,
) -> Result<String, VoiceError> {
    validate_elevenlabs_voice_id(voice_id).map_err(VoiceError::InvalidInput)?;
    let base = api_base.trim().trim_end_matches('/');
    if base.is_empty() {
        return Err(VoiceError::InvalidInput(
            "ElevenLabs api_base cannot be empty".to_owned(),
        ));
    }
    let base = base.strip_suffix("/v1").unwrap_or(base);
    Ok(format!(
        "{base}/v1/text-to-speech/{voice_id}/stream?output_format={}",
        output_format.as_query_str()
    ))
}

/// Configuration for [`ElevenLabsTts`].
#[derive(Clone)]
pub struct ElevenLabsTtsConfig {
    /// `ElevenLabs` API base URL (default: `"https://api.elevenlabs.io"`).
    pub api_base: String,
    /// `ElevenLabs` voice ID interpolated into `/v1/text-to-speech/<voice_id>/stream`.
    pub voice_id: String,
    /// `ElevenLabs` model identifier (default: `"eleven_flash_v2_5"`).
    pub model_id: String,
    /// Raw PCM output format (default: [`ElevenLabsOutputFormat::Pcm16000`]).
    pub output_format: ElevenLabsOutputFormat,
    /// Optional static `ElevenLabs` API key sent strictly via `xi-api-key` header (redacted in `Debug`).
    pub api_key: Option<String>,
    /// Optional dynamic per-request credential resolver (takes precedence over `api_key`).
    pub bearer_resolver: Option<BearerResolver>,
    /// Extra HTTP headers attached to every request (sensitive headers redacted in `Debug`).
    pub extra_headers: Vec<(String, String)>,
    /// TCP connect timeout (default: `10 s`).
    pub connect_timeout: Duration,
    /// Overall response header/body idle read timeout (default: `60 s`).
    pub read_timeout: Duration,
    /// Number of `16 kHz` samples delivered per `on_chunk` callback (default: `1_600` = `100 ms`).
    pub chunk_samples_16khz: usize,
}

impl Default for ElevenLabsTtsConfig {
    fn default() -> Self {
        Self {
            api_base: ELEVENLABS_API_BASE.to_owned(),
            voice_id: DEFAULT_ELEVENLABS_VOICE_ID.to_owned(),
            model_id: DEFAULT_ELEVENLABS_MODEL.to_owned(),
            output_format: ElevenLabsOutputFormat::Pcm16000,
            api_key: None,
            bearer_resolver: None,
            extra_headers: Vec::new(),
            connect_timeout: Duration::from_secs(10),
            read_timeout: Duration::from_secs(60),
            chunk_samples_16khz: DEFAULT_CLOUD_TTS_CHUNK_SAMPLES_16KHZ,
        }
    }
}

impl fmt::Debug for ElevenLabsTtsConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ElevenLabsTtsConfig")
            .field("api_base", &self.api_base)
            .field("voice_id", &self.voice_id)
            .field("model_id", &self.model_id)
            .field("output_format", &self.output_format)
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
            .field("chunk_samples_16khz", &self.chunk_samples_16khz)
            .finish()
    }
}

impl ElevenLabsTtsConfig {
    /// Construct a configuration for `voice_id` using default `ElevenLabs` base URL and model.
    #[must_use]
    pub fn for_voice(voice_id: impl Into<String>) -> Self {
        Self {
            voice_id: voice_id.into(),
            ..Self::default()
        }
    }

    /// Override the `ElevenLabs` API base URL.
    #[must_use]
    pub fn with_api_base(mut self, api_base: impl Into<String>) -> Self {
        self.api_base = api_base.into();
        self
    }

    /// Override the `ElevenLabs` model identifier.
    #[must_use]
    pub fn with_model_id(mut self, model_id: impl Into<String>) -> Self {
        self.model_id = model_id.into();
        self
    }

    /// Select the raw PCM output format (`Pcm16000` or `Pcm24000`).
    #[must_use]
    pub const fn with_output_format(mut self, format: ElevenLabsOutputFormat) -> Self {
        self.output_format = format;
        self
    }

    /// Attach a static `ElevenLabs` API key (sent strictly via `xi-api-key` header).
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

    /// Override the `16 kHz` output chunk size in samples.
    #[must_use]
    pub const fn with_chunk_samples(mut self, samples: usize) -> Self {
        self.chunk_samples_16khz = samples;
        self
    }
}

/// Streaming cloud TTS client targeting `ElevenLabs` `/v1/text-to-speech/<voice_id>/stream`.
#[derive(Debug, Clone)]
pub struct ElevenLabsTts {
    config: ElevenLabsTtsConfig,
}

impl ElevenLabsTts {
    /// Construct a new [`ElevenLabsTts`] client from `config`.
    #[must_use]
    pub const fn new(config: ElevenLabsTtsConfig) -> Self {
        Self { config }
    }

    /// Active client configuration.
    #[must_use]
    pub const fn config(&self) -> &ElevenLabsTtsConfig {
        &self.config
    }
}

impl TtsEngine for ElevenLabsTts {
    fn synthesize_16khz(
        &mut self,
        text: &str,
        cancel: &CancelToken,
        on_chunk: &mut dyn FnMut(&[f32]) -> Result<(), VoiceError>,
    ) -> Result<(), VoiceError> {
        cancel.check()?;
        let cleaned = sanitize_tts_text(text);
        if cleaned.is_empty() {
            return Ok(());
        }

        if self.config.model_id.trim().is_empty() {
            return Err(VoiceError::InvalidInput(
                "ElevenLabs model_id cannot be empty".to_owned(),
            ));
        }

        let url = build_elevenlabs_stream_url(
            &self.config.api_base,
            &self.config.voice_id,
            self.config.output_format,
        )?;

        let resolved_key = resolve_credential(
            self.config.bearer_resolver.as_ref(),
            self.config.api_key.as_deref(),
        )?;
        let secrets = collect_secrets(
            resolved_key.as_deref(),
            self.config.api_key.as_deref(),
            &self.config.extra_headers,
        );

        let body_json = json!({
            "text": cleaned,
            "model_id": self.config.model_id,
        })
        .to_string();

        let mut headers = Vec::with_capacity(3 + self.config.extra_headers.len());
        headers.push(("Content-Type".to_owned(), "application/json".to_owned()));
        headers.push(("Accept".to_owned(), "application/octet-stream".to_owned()));
        if let Some(key) = resolved_key.as_deref() {
            headers.push(("xi-api-key".to_owned(), key.to_owned()));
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
            HttpErrorKind::Tts,
        )?;

        let mut decoder = Pcm16StreamDecoder::new(
            self.config.output_format.sample_rate_hz(),
            self.config.chunk_samples_16khz,
        )?;
        let mut last_activity = Instant::now();
        while let Some(chunk) = stream.next_chunk_cancellable(
            cancel,
            &mut last_activity,
            self.config.read_timeout,
            &secrets,
            HttpErrorKind::Tts,
        )? {
            decoder.push_bytes(&chunk, cancel, on_chunk)?;
        }
        decoder.finish(cancel, on_chunk)
    }
}

/// Normalize a base URL or full endpoint into `<base>/v1/tts` for xAI text-to-speech.
///
/// Accepts:
/// - `https://api.x.ai` -> `https://api.x.ai/v1/tts`
/// - `https://api.x.ai/v1` -> `https://api.x.ai/v1/tts`
/// - `https://api.x.ai/v1/tts` -> unchanged
/// - `http://127.0.0.1:8080` -> `http://127.0.0.1:8080/v1/tts`
#[must_use]
pub fn normalize_xai_tts_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.ends_with("/v1/tts") {
        trimmed.to_owned()
    } else if trimmed.ends_with("/v1") {
        format!("{trimmed}/tts")
    } else {
        format!("{trimmed}/v1/tts")
    }
}

/// Validate a cloud TTS voice or language identifier (non-empty and free of control chars).
///
/// # Errors
///
/// Returns a descriptive error string when `value` is empty or contains control characters.
pub fn validate_tts_identifier(label: &str, value: &str) -> Result<(), String> {
    if value.chars().any(char::is_control) {
        return Err(format!(
            "{label} cannot contain CR, LF, or control characters"
        ));
    }
    if value.trim().is_empty() {
        return Err(format!("{label} cannot be empty"));
    }
    Ok(())
}

/// Configuration for [`XaiTts`] targeting `POST https://api.x.ai/v1/tts`.
#[derive(Clone)]
pub struct XaiTtsConfig {
    /// Full xAI TTS endpoint URL (default: `"https://api.x.ai/v1/tts"`).
    pub endpoint: String,
    /// xAI voice identifier (`"eve"`, `"ara"`, `"rex"`, `"sal"`, `"leo"`, etc.; default: `"eve"`).
    pub voice_id: String,
    /// BCP-47 language code or `"auto"` (default: `"auto"`).
    pub language: String,
    /// Output PCM sample rate in Hz (default: `16_000`; supports `24_000` via `StreamingResampler`).
    pub sample_rate_hz: u32,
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
    /// Number of `16 kHz` samples delivered per `on_chunk` callback (default: `1_600` = `100 ms`).
    pub chunk_samples_16khz: usize,
}

impl Default for XaiTtsConfig {
    fn default() -> Self {
        Self {
            endpoint: normalize_xai_tts_url(XAI_API_BASE),
            voice_id: DEFAULT_XAI_TTS_VOICE.to_owned(),
            language: DEFAULT_XAI_TTS_LANGUAGE.to_owned(),
            sample_rate_hz: DEFAULT_XAI_TTS_SAMPLE_RATE_HZ,
            api_key: None,
            bearer_resolver: None,
            extra_headers: Vec::new(),
            connect_timeout: Duration::from_secs(10),
            read_timeout: Duration::from_secs(60),
            chunk_samples_16khz: DEFAULT_CLOUD_TTS_CHUNK_SAMPLES_16KHZ,
        }
    }
}

impl fmt::Debug for XaiTtsConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("XaiTtsConfig")
            .field("endpoint", &self.endpoint)
            .field("voice_id", &self.voice_id)
            .field("language", &self.language)
            .field("sample_rate_hz", &self.sample_rate_hz)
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
            .field("chunk_samples_16khz", &self.chunk_samples_16khz)
            .finish()
    }
}

impl XaiTtsConfig {
    /// Construct an xAI TTS config pointing at `endpoint` (base URL or `/v1/tts` URL).
    #[must_use]
    pub fn for_endpoint(endpoint: impl AsRef<str>) -> Self {
        Self {
            endpoint: normalize_xai_tts_url(endpoint.as_ref()),
            ..Self::default()
        }
    }

    /// Override the xAI `voice_id`.
    #[must_use]
    pub fn with_voice_id(mut self, voice_id: impl Into<String>) -> Self {
        self.voice_id = voice_id.into();
        self
    }

    /// Override the xAI `language` (`"auto"` or BCP-47 code like `"en"`).
    #[must_use]
    pub fn with_language(mut self, language: impl Into<String>) -> Self {
        self.language = language.into();
        self
    }

    /// Override the requested PCM sample rate (`16_000` Hz default; `24_000` Hz resampled).
    #[must_use]
    pub const fn with_sample_rate_hz(mut self, sample_rate_hz: u32) -> Self {
        self.sample_rate_hz = sample_rate_hz;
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

    /// Override the `16 kHz` output chunk size in samples.
    #[must_use]
    pub const fn with_chunk_samples(mut self, samples: usize) -> Self {
        self.chunk_samples_16khz = samples;
        self
    }
}

/// Build the JSON request body for xAI `POST /v1/tts`.
#[must_use]
pub fn build_xai_tts_request_json(config: &XaiTtsConfig, text: &str) -> Value {
    json!({
        "text": text,
        "voice_id": config.voice_id.trim(),
        "language": config.language.trim(),
        "output_format": {
            "codec": "pcm",
            "sample_rate": config.sample_rate_hz
        }
    })
}

/// Streaming cloud TTS client targeting xAI's native `POST https://api.x.ai/v1/tts` endpoint.
#[derive(Debug, Clone)]
pub struct XaiTts {
    config: XaiTtsConfig,
}

impl XaiTts {
    /// Construct a new [`XaiTts`] client from `config`.
    #[must_use]
    pub const fn new(config: XaiTtsConfig) -> Self {
        Self { config }
    }

    /// Active client configuration.
    #[must_use]
    pub const fn config(&self) -> &XaiTtsConfig {
        &self.config
    }
}

impl TtsEngine for XaiTts {
    fn synthesize_16khz(
        &mut self,
        text: &str,
        cancel: &CancelToken,
        on_chunk: &mut dyn FnMut(&[f32]) -> Result<(), VoiceError>,
    ) -> Result<(), VoiceError> {
        cancel.check()?;
        let cleaned = sanitize_tts_text(text);
        if cleaned.is_empty() {
            return Ok(());
        }

        validate_tts_identifier("xAI TTS voice_id", &self.config.voice_id)
            .map_err(VoiceError::InvalidInput)?;
        validate_tts_identifier("xAI TTS language", &self.config.language)
            .map_err(VoiceError::InvalidInput)?;
        if self.config.sample_rate_hz == 0 {
            return Err(VoiceError::InvalidInput(
                "xAI TTS sample_rate_hz must be non-zero".to_owned(),
            ));
        }

        let resolved_key = resolve_credential(
            self.config.bearer_resolver.as_ref(),
            self.config.api_key.as_deref(),
        )?;
        let secrets = collect_secrets(
            resolved_key.as_deref(),
            self.config.api_key.as_deref(),
            &self.config.extra_headers,
        );

        let body_json = build_xai_tts_request_json(&self.config, &cleaned).to_string();
        let mut headers = Vec::with_capacity(3 + self.config.extra_headers.len());
        headers.push(("Content-Type".to_owned(), "application/json".to_owned()));
        headers.push(("Accept".to_owned(), "application/octet-stream".to_owned()));
        if let Some(token) = resolved_key.as_deref() {
            headers.push(("Authorization".to_owned(), format!("Bearer {token}")));
        }
        headers.extend(self.config.extra_headers.iter().cloned());

        cancel.check()?;
        let mut stream = post_stream_cancellable(
            &self.config.endpoint,
            &headers,
            body_json.as_bytes(),
            &secrets,
            self.config.connect_timeout,
            self.config.read_timeout,
            cancel,
            HttpErrorKind::Tts,
        )?;

        let mut decoder =
            Pcm16StreamDecoder::new(self.config.sample_rate_hz, self.config.chunk_samples_16khz)?;
        let mut last_activity = Instant::now();
        while let Some(chunk) = stream.next_chunk_cancellable(
            cancel,
            &mut last_activity,
            self.config.read_timeout,
            &secrets,
            HttpErrorKind::Tts,
        )? {
            decoder.push_bytes(&chunk, cancel, on_chunk)?;
        }
        decoder.finish(cancel, on_chunk)
    }
}

/// Build the validated Google Gemini streaming TTS URL (`:streamGenerateContent?alt=sse`).
///
/// Never places API keys in the query string.
///
/// # Errors
///
/// Returns [`VoiceError::InvalidInput`] if `api_base` is empty or `model` fails
/// [`crate::vision::validate_gemini_model_id`].
pub fn build_gemini_tts_stream_url(api_base: &str, model: &str) -> Result<String, VoiceError> {
    build_gemini_stream_url(api_base, model)
}

/// Validate a Google Gemini prebuilt voice name (rejects empty/blank strings and control chars).
///
/// # Errors
///
/// Returns a descriptive error string when `voice` is empty or contains control characters.
pub fn validate_gemini_tts_voice(voice: &str) -> Result<(), String> {
    validate_tts_identifier("Gemini TTS voice", voice)
}

/// Parse `rate=<Hz>` from a Gemini audio `mimeType` such as `audio/L16;codec=pcm;rate=24000`.
///
/// Falls back to [`GEMINI_TTS_DEFAULT_PCM_RATE_HZ`] (`24_000`) when absent or unparseable.
#[must_use]
pub fn parse_pcm_sample_rate_from_mime(mime_type: &str) -> u32 {
    for param in mime_type.split(';').skip(1) {
        if let Some((k, v)) = param.split_once('=')
            && k.trim().eq_ignore_ascii_case("rate")
            && let Ok(rate) = v.trim().trim_matches('"').parse::<u32>()
            && (8_000..=96_000).contains(&rate)
        {
            return rate;
        }
    }
    GEMINI_TTS_DEFAULT_PCM_RATE_HZ
}

/// Build the JSON request payload for Google Gemini TTS (`responseModalities: ["AUDIO"]`).
#[must_use]
pub fn build_gemini_tts_request_json(voice_name: &str, text: &str) -> Value {
    json!({
        "contents": [{ "parts": [{ "text": text }] }],
        "generationConfig": {
            "responseModalities": ["AUDIO"],
            "speechConfig": {
                "voiceConfig": {
                    "prebuiltVoiceConfig": {
                        "voiceName": voice_name.trim()
                    }
                }
            }
        }
    })
}

/// Configuration for [`GeminiTts`] targeting Google Gemini `:streamGenerateContent?alt=sse`.
#[derive(Clone)]
pub struct GeminiTtsConfig {
    /// Gemini API base URL (default: `"https://generativelanguage.googleapis.com"`).
    pub api_base: String,
    /// Gemini TTS model identifier (default: `"gemini-3.8-flash-tts"`).
    pub model: String,
    /// Prebuilt Gemini voice name (default: `"Kore"`; e.g. `Kore`, `Puck`, `Aoede`, `Fenrir`, `Orus`, `Charon`, `Leda`, `Zephyr`).
    pub voice_name: String,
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
    /// Number of `16 kHz` samples delivered per `on_chunk` callback (default: `1_600` = `100 ms`).
    pub chunk_samples_16khz: usize,
}

impl Default for GeminiTtsConfig {
    fn default() -> Self {
        Self {
            api_base: GEMINI_API_BASE.to_owned(),
            model: DEFAULT_GEMINI_TTS_MODEL.to_owned(),
            voice_name: DEFAULT_GEMINI_TTS_VOICE.to_owned(),
            api_key: None,
            bearer_resolver: None,
            extra_headers: Vec::new(),
            connect_timeout: Duration::from_secs(10),
            read_timeout: Duration::from_secs(60),
            chunk_samples_16khz: DEFAULT_CLOUD_TTS_CHUNK_SAMPLES_16KHZ,
        }
    }
}

impl fmt::Debug for GeminiTtsConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("GeminiTtsConfig")
            .field("api_base", &self.api_base)
            .field("model", &self.model)
            .field("voice_name", &self.voice_name)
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
            .field("chunk_samples_16khz", &self.chunk_samples_16khz)
            .finish()
    }
}

impl GeminiTtsConfig {
    /// Construct a Gemini TTS config targeting `api_base`.
    #[must_use]
    pub fn for_base(api_base: impl Into<String>) -> Self {
        Self {
            api_base: api_base.into(),
            ..Self::default()
        }
    }

    /// Override the Gemini TTS model identifier.
    #[must_use]
    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = model.into();
        self
    }

    /// Override the Gemini prebuilt voice name.
    #[must_use]
    pub fn with_voice_name(mut self, voice_name: impl Into<String>) -> Self {
        self.voice_name = voice_name.into();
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

    /// Override the `16 kHz` output chunk size in samples.
    #[must_use]
    pub const fn with_chunk_samples(mut self, samples: usize) -> Self {
        self.chunk_samples_16khz = samples;
        self
    }
}

fn process_gemini_tts_frame(
    value: &Value,
    decoder: &mut Option<(u32, Pcm16StreamDecoder)>,
    chunk_samples_16khz: usize,
    cancel: &CancelToken,
    secrets: &[&str],
    on_chunk: &mut dyn FnMut(&[f32]) -> Result<(), VoiceError>,
) -> Result<(), VoiceError> {
    if let Some(err_obj) = value.get("error") {
        let msg = err_obj
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown Gemini TTS stream error");
        let safe_msg = redact_secrets(msg, secrets);
        return Err(VoiceError::Tts(format!("Gemini TTS error: {safe_msg}")));
    }

    let Some(parts) = value
        .get("candidates")
        .and_then(Value::as_array)
        .and_then(|cands| cands.first())
        .and_then(|cand| cand.get("content"))
        .and_then(|content| content.get("parts"))
        .and_then(Value::as_array)
    else {
        return Ok(());
    };

    for part in parts {
        cancel.check()?;
        if part.get("thought").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let Some(inline) = part.get("inlineData").or_else(|| part.get("inline_data")) else {
            continue;
        };
        let Some(b64) = inline.get("data").and_then(Value::as_str) else {
            continue;
        };
        let trimmed_b64 = b64.trim();
        if trimmed_b64.is_empty() {
            continue;
        }
        let mime = inline
            .get("mimeType")
            .or_else(|| inline.get("mime_type"))
            .and_then(Value::as_str)
            .unwrap_or("audio/L16;codec=pcm;rate=24000");
        let rate_hz = parse_pcm_sample_rate_from_mime(mime);

        let pcm_bytes = BASE64_STANDARD.decode(trimmed_b64).map_err(|err| {
            VoiceError::Tts(format!("Gemini TTS returned invalid base64 audio: {err}"))
        })?;
        if pcm_bytes.is_empty() {
            continue;
        }

        let needs_new_decoder = decoder.as_ref().is_none_or(|(rate, _)| *rate != rate_hz);
        if needs_new_decoder {
            if let Some((_, mut prev)) = decoder.take() {
                prev.finish(cancel, on_chunk)?;
            }
            *decoder = Some((
                rate_hz,
                Pcm16StreamDecoder::new(rate_hz, chunk_samples_16khz)?,
            ));
        }

        if let Some((_, active_dec)) = decoder.as_mut() {
            active_dec.push_bytes(&pcm_bytes, cancel, on_chunk)?;
        }
    }

    Ok(())
}

/// Streaming cloud TTS client targeting Google Gemini `:streamGenerateContent?alt=sse`.
#[derive(Debug, Clone)]
pub struct GeminiTts {
    config: GeminiTtsConfig,
}

impl GeminiTts {
    /// Construct a new [`GeminiTts`] client from `config`.
    #[must_use]
    pub const fn new(config: GeminiTtsConfig) -> Self {
        Self { config }
    }

    /// Active client configuration.
    #[must_use]
    pub const fn config(&self) -> &GeminiTtsConfig {
        &self.config
    }
}

impl TtsEngine for GeminiTts {
    #[allow(clippy::too_many_lines)]
    fn synthesize_16khz(
        &mut self,
        text: &str,
        cancel: &CancelToken,
        on_chunk: &mut dyn FnMut(&[f32]) -> Result<(), VoiceError>,
    ) -> Result<(), VoiceError> {
        cancel.check()?;
        let cleaned = sanitize_tts_text(text);
        if cleaned.is_empty() {
            return Ok(());
        }

        let url = build_gemini_tts_stream_url(&self.config.api_base, &self.config.model)?;
        validate_gemini_tts_voice(&self.config.voice_name).map_err(VoiceError::InvalidInput)?;

        let resolved_key = resolve_credential(
            self.config.bearer_resolver.as_ref(),
            self.config.api_key.as_deref(),
        )?;
        let secrets = collect_secrets(
            resolved_key.as_deref(),
            self.config.api_key.as_deref(),
            &self.config.extra_headers,
        );

        let body_json =
            build_gemini_tts_request_json(&self.config.voice_name, &cleaned).to_string();

        let mut headers = Vec::with_capacity(3 + self.config.extra_headers.len());
        headers.push(("Content-Type".to_owned(), "application/json".to_owned()));
        headers.push(("Accept".to_owned(), "text/event-stream".to_owned()));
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
            HttpErrorKind::Tts,
        )?;

        let is_plain_json = stream
            .content_type()
            .is_some_and(|ct| ct.to_ascii_lowercase().contains("application/json"));

        let mut decoder: Option<(u32, Pcm16StreamDecoder)> = None;

        if is_plain_json {
            let raw_body = stream.read_bounded_body_cancellable(
                GEMINI_TTS_MAX_JSON_RESPONSE_BYTES,
                cancel,
                self.config.read_timeout,
                &secrets,
                HttpErrorKind::Tts,
            )?;
            let value: Value = serde_json::from_slice(&raw_body).map_err(|err| {
                VoiceError::Tts(format!("Gemini TTS returned invalid JSON: {err}"))
            })?;
            if let Some(items) = value.as_array() {
                for item in items {
                    process_gemini_tts_frame(
                        item,
                        &mut decoder,
                        self.config.chunk_samples_16khz,
                        cancel,
                        &secrets,
                        on_chunk,
                    )?;
                }
            } else {
                process_gemini_tts_frame(
                    &value,
                    &mut decoder,
                    self.config.chunk_samples_16khz,
                    cancel,
                    &secrets,
                    on_chunk,
                )?;
            }
        } else {
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            let mut last_activity = Instant::now();

            loop {
                cancel.check()?;
                let got_line = read_line_cancellable_for(
                    &mut reader,
                    &mut line,
                    cancel,
                    &mut last_activity,
                    self.config.read_timeout,
                    &secrets,
                    HttpErrorKind::Tts,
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
                    let safe_data = redact_secrets(data, &secrets);
                    VoiceError::Tts(format!(
                        "malformed Gemini TTS SSE JSON chunk ({err}): {safe_data}"
                    ))
                })?;

                process_gemini_tts_frame(
                    &value,
                    &mut decoder,
                    self.config.chunk_samples_16khz,
                    cancel,
                    &secrets,
                    on_chunk,
                )?;
            }
        }

        cancel.check()?;
        if let Some((_, mut dec)) = decoder {
            dec.finish(cancel, on_chunk)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::f32::consts::PI;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex, mpsc};
    use std::thread;
    use std::time::{Duration, Instant};

    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
    use serde_json::{Value, json};
    use softwake_audio::StreamingResampler;

    use super::{
        DEFAULT_GEMINI_TTS_MODEL, DEFAULT_GEMINI_TTS_VOICE, ElevenLabsOutputFormat, ElevenLabsTts,
        ElevenLabsTtsConfig, GeminiTts, GeminiTtsConfig, OpenAiCompatTts, OpenAiCompatTtsConfig,
        XaiTts, XaiTtsConfig, build_elevenlabs_stream_url, build_gemini_tts_stream_url,
        normalize_audio_speech_url, normalize_xai_tts_url, parse_pcm_sample_rate_from_mime,
        validate_elevenlabs_voice_id, validate_gemini_tts_voice,
    };
    use crate::llm_http::install_worker_exit_hook;
    use crate::traits::{CancelToken, VoiceError};
    use crate::tts::TtsEngine;
    use crate::xai_s2s::{f32_to_pcm16_samples, pcm16_le_bytes};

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

    fn write_http_chunk(stream: &mut std::net::TcpStream, payload: &[u8]) {
        let _ = write!(stream, "{:x}\r\n", payload.len());
        let _ = stream.write_all(payload);
        let _ = stream.write_all(b"\r\n");
        let _ = stream.flush();
    }

    #[allow(clippy::cast_precision_loss)]
    fn sine_pcm16_bytes(
        sample_rate_hz: u32,
        num_samples: usize,
        freq_hz: f32,
    ) -> (Vec<i16>, Vec<u8>) {
        let floats: Vec<f32> = (0..num_samples)
            .map(|i| 0.5 * (2.0 * PI * freq_hz * (i as f32) / (sample_rate_hz as f32)).sin())
            .collect();
        let samples = f32_to_pcm16_samples(&floats);
        let bytes = pcm16_le_bytes(&samples);
        (samples, bytes)
    }

    #[test]
    fn url_normalization_and_elevenlabs_voice_id_validation() {
        assert_eq!(
            normalize_audio_speech_url("https://api.openai.com/v1"),
            "https://api.openai.com/v1/audio/speech"
        );
        assert_eq!(
            normalize_audio_speech_url("https://api.openai.com/v1/audio/speech/"),
            "https://api.openai.com/v1/audio/speech"
        );
        assert_eq!(
            normalize_audio_speech_url("http://127.0.0.1:9000"),
            "http://127.0.0.1:9000/v1/audio/speech"
        );

        assert_eq!(
            build_elevenlabs_stream_url(
                "https://api.elevenlabs.io",
                "JBFqnCBsd6RMkjVDRZzb",
                ElevenLabsOutputFormat::Pcm16000
            )
            .expect("valid url"),
            "https://api.elevenlabs.io/v1/text-to-speech/JBFqnCBsd6RMkjVDRZzb/stream?output_format=pcm_16000"
        );
        assert_eq!(
            build_elevenlabs_stream_url(
                "https://api.elevenlabs.io/v1",
                "voice_test-1.0",
                ElevenLabsOutputFormat::Pcm24000
            )
            .expect("valid 24k url"),
            "https://api.elevenlabs.io/v1/text-to-speech/voice_test-1.0/stream?output_format=pcm_24000"
        );

        for bad in [
            "",
            "   ",
            "voice/../../evil",
            "voice\\evil",
            "voice?xi-api-key=leak",
            "voice#frag",
            "voice..id",
            "voice id",
            "voice\nid",
            "voice\rid",
        ] {
            assert!(
                validate_elevenlabs_voice_id(bad).is_err(),
                "must reject voice_id `{bad}`"
            );
            let mut tts = ElevenLabsTts::new(
                ElevenLabsTtsConfig::for_voice(bad)
                    .with_api_base("http://127.0.0.1:1")
                    .with_api_key("xi-secret"),
            );
            let err = tts
                .synthesize_16khz("hello", &CancelToken::new(), &mut |_| Ok(()))
                .expect_err("invalid voice_id must fail pre-flight");
            assert!(matches!(err, VoiceError::InvalidInput(_)));
        }
    }

    #[test]
    fn openai_tts_streams_24khz_pcm_incrementally_before_eof_and_sends_expected_request() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let captured = Arc::new(Mutex::new(Vec::<u8>::new()));
        let captured_srv = Arc::clone(&captured);

        // Channel barrier proving client delivers chunk 1 to `on_chunk` BEFORE server sends chunk 2 or EOF!
        let (first_chunk_delivered_tx, first_chunk_delivered_rx) = mpsc::channel::<()>();

        // 4_800 samples @ 24 kHz = 200 ms -> 3_200 samples @ 16 kHz = two 1_600-sample chunks.
        let (_, pcm24_bytes) = sine_pcm16_bytes(24_000, 4_800, 440.0);
        let half = pcm24_bytes.len() / 2;
        let part1 = pcm24_bytes[..half].to_vec();
        let part2 = pcm24_bytes[half..].to_vec();

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
            let req = read_full_http_request(&mut stream);
            *captured_srv.lock().expect("lock") = req;

            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            );
            let _ = stream.flush();

            // Send first half (2_400 samples @ 24 kHz -> 1_600 samples @ 16 kHz) and WAIT!
            write_http_chunk(&mut stream, &part1);
            first_chunk_delivered_rx
                .recv_timeout(Duration::from_secs(3))
                .expect("client must emit first PCM chunk BEFORE server sends second chunk or EOF");

            // Now send second half and terminate chunked stream.
            write_http_chunk(&mut stream, &part2);
            let _ = stream.write_all(b"0\r\n\r\n");
            let _ = stream.flush();
        });

        let cfg = OpenAiCompatTtsConfig::for_endpoint(format!("http://{addr}/v1"))
            .with_model("gpt-4o-mini-tts")
            .with_voice("nova")
            .with_speed(1.1)
            .with_instructions("Warm and concise")
            .with_api_key("sk-tts-secret-value")
            .with_chunk_samples(1_600);

        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("sk-tts-secret-value"));
        assert!(dbg.contains("<redacted>"));

        let mut tts = OpenAiCompatTts::new(cfg);
        let cancel = CancelToken::new();

        // Whitespace-only text -> zero network I/O.
        let mut empty_chunks = 0usize;
        tts.synthesize_16khz("   \n\t  ", &cancel, &mut |_| {
            empty_chunks += 1;
            Ok(())
        })
        .expect("empty text skipped");
        assert_eq!(empty_chunks, 0);

        let mut received = Vec::new();
        let mut chunk_count = 0usize;
        let mut signalled = false;

        tts.synthesize_16khz("Hello streaming world!", &cancel, &mut |pcm| {
            chunk_count += 1;
            received.extend_from_slice(pcm);
            if !signalled {
                signalled = true;
                let _ = first_chunk_delivered_tx.send(());
            }
            Ok(())
        })
        .expect("streaming openai tts succeeds");
        server.join().expect("server");

        assert!(
            chunk_count >= 2,
            "expected multiple incremental chunks, got {chunk_count}"
        );
        assert_eq!(
            received.len(),
            3_200,
            "4800 @ 24kHz must resample to 3200 @ 16kHz"
        );

        // Verify request headers & JSON payload.
        let raw = captured.lock().expect("lock");
        let header_end = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("header end");
        let headers = String::from_utf8_lossy(&raw[..header_end]);
        let body: Value = serde_json::from_slice(&raw[header_end + 4..]).expect("json body");

        assert!(headers.starts_with("POST /v1/audio/speech HTTP/1.1\r\n"));
        assert!(
            headers
                .lines()
                .any(|line| line.eq_ignore_ascii_case("authorization: bearer sk-tts-secret-value")),
            "missing Authorization header in:\n{headers}"
        );
        assert_eq!(body["model"], "gpt-4o-mini-tts");
        assert_eq!(body["input"], "Hello streaming world!");
        assert_eq!(body["voice"], "nova");
        assert_eq!(body["response_format"], "pcm");
        assert_eq!(body["instructions"], "Warm and concise");
        assert!((body["speed"].as_f64().expect("speed") - 1.1).abs() < 1e-4);
    }

    #[test]
    fn openai_tts_odd_byte_tcp_chunk_splits_produce_exact_lossless_resampled_output() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");

        let (samples_24k, pcm_bytes) = sine_pcm16_bytes(24_000, 600, 660.0);
        let reference_24k_f32: Vec<f32> = samples_24k
            .iter()
            .map(|&s| f32::from(s) / 32_768.0)
            .collect();
        let mut ref_resampler = StreamingResampler::new(24_000, 16_000).expect("resampler");
        let expected_16k = ref_resampler.process_vec(&reference_24k_f32);

        let wire_bytes = pcm_bytes.clone();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let _ = read_full_http_request(&mut stream);
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            );
            // Intentionally slice PCM bytes with odd chunk lengths: 1, 3, 1, 5, 3, 1, 7...
            let split_pattern = [1usize, 3, 1, 5, 3, 1, 7, 1, 3];
            let mut pos = 0usize;
            let mut step = 0usize;
            while pos < wire_bytes.len() {
                let len = split_pattern[step % split_pattern.len()].min(wire_bytes.len() - pos);
                write_http_chunk(&mut stream, &wire_bytes[pos..pos + len]);
                pos += len;
                step += 1;
            }
            let _ = stream.write_all(b"0\r\n\r\n");
            let _ = stream.flush();
        });

        let mut tts = OpenAiCompatTts::new(
            OpenAiCompatTtsConfig::for_endpoint(format!("http://{addr}")).with_chunk_samples(160),
        );
        let mut actual_16k = Vec::new();
        tts.synthesize_16khz("odd byte alignment", &CancelToken::new(), &mut |pcm| {
            actual_16k.extend_from_slice(pcm);
            Ok(())
        })
        .expect("odd-byte stream must decode losslessly");
        server.join().expect("server");

        assert_eq!(actual_16k.len(), expected_16k.len());
        for (idx, (got, want)) in actual_16k.iter().zip(expected_16k.iter()).enumerate() {
            assert!(
                (got - want).abs() < 1e-6,
                "sample {idx} diverged under odd-byte splitting: got={got}, want={want}"
            );
        }
    }

    #[test]
    fn elevenlabs_tts_sends_xi_api_key_header_and_streams_pcm16000_losslessly_before_eof() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let captured = Arc::new(Mutex::new(Vec::<u8>::new()));
        let captured_srv = Arc::clone(&captured);

        let (first_chunk_tx, first_chunk_rx) = mpsc::channel::<()>();
        let (samples_16k, pcm16_bytes) = sine_pcm16_bytes(16_000, 3_200, 520.0);
        let expected_f32: Vec<f32> = samples_16k
            .iter()
            .map(|&s| f32::from(s) / 32_768.0)
            .collect();

        // Split right across an odd byte boundary in the middle of the stream!
        let split_at = 3_201; // 1_600 samples + 1 trailing odd byte!
        let part1 = pcm16_bytes[..split_at].to_vec();
        let part2 = pcm16_bytes[split_at..].to_vec();

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
            let req = read_full_http_request(&mut stream);
            *captured_srv.lock().expect("lock") = req;

            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            );
            write_http_chunk(&mut stream, &part1);
            first_chunk_rx
                .recv_timeout(Duration::from_secs(3))
                .expect("ElevenLabs pcm_16000 must emit first chunk BEFORE EOF");
            // Feed remaining bytes in tiny odd slices (1 and 3 bytes) to verify carry alignment.
            let mut pos = 0usize;
            let mut toggle = true;
            while pos < part2.len() {
                let step = if toggle { 1 } else { 3 };
                let len = step.min(part2.len() - pos);
                write_http_chunk(&mut stream, &part2[pos..pos + len]);
                pos += len;
                toggle = !toggle;
            }
            let _ = stream.write_all(b"0\r\n\r\n");
            let _ = stream.flush();
        });

        let cfg = ElevenLabsTtsConfig::for_voice("JBFqnCBsd6RMkjVDRZzb")
            .with_api_base(format!("http://{addr}"))
            .with_model_id("eleven_flash_v2_5")
            .with_output_format(ElevenLabsOutputFormat::Pcm16000)
            .with_api_key("xi-super-secret-key-42")
            .with_chunk_samples(1_600);

        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("xi-super-secret-key-42"));
        assert!(dbg.contains("<redacted>"));

        let mut tts = ElevenLabsTts::new(cfg);
        let mut received = Vec::new();
        let mut signalled = false;

        tts.synthesize_16khz(
            "Testing ElevenLabs streaming.",
            &CancelToken::new(),
            &mut |pcm| {
                received.extend_from_slice(pcm);
                if !signalled {
                    signalled = true;
                    let _ = first_chunk_tx.send(());
                }
                Ok(())
            },
        )
        .expect("elevenlabs pcm_16000 succeeds");
        server.join().expect("server");

        // Zero resampling => bit-for-bit exact reconstruction of all 3_200 samples!
        assert_eq!(received, expected_f32);

        let raw = captured.lock().expect("lock");
        let header_end = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("header end");
        let headers = String::from_utf8_lossy(&raw[..header_end]);
        let body: Value = serde_json::from_slice(&raw[header_end + 4..]).expect("json body");

        assert!(headers.starts_with(
            "POST /v1/text-to-speech/JBFqnCBsd6RMkjVDRZzb/stream?output_format=pcm_16000 HTTP/1.1\r\n"
        ));
        assert!(
            headers
                .lines()
                .any(|line| line.eq_ignore_ascii_case("xi-api-key: xi-super-secret-key-42")),
            "missing xi-api-key header in:\n{headers}"
        );
        assert!(!headers.contains("?xi-api-key=") && !headers.contains("&xi-api-key="));
        assert_eq!(body["text"], "Testing ElevenLabs streaming.");
        assert_eq!(body["model_id"], "eleven_flash_v2_5");
    }

    #[test]
    fn elevenlabs_tts_supports_pcm24000_resampling() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (_, pcm24_bytes) = sine_pcm16_bytes(24_000, 2_400, 440.0);

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let req = read_full_http_request(&mut stream);
            let req_str = String::from_utf8_lossy(&req);
            assert!(req_str.contains("output_format=pcm_24000"));
            let resp_head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                pcm24_bytes.len()
            );
            let _ = stream.write_all(resp_head.as_bytes());
            let _ = stream.write_all(&pcm24_bytes);
        });

        let mut tts = ElevenLabsTts::new(
            ElevenLabsTtsConfig::for_voice("JBFqnCBsd6RMkjVDRZzb")
                .with_api_base(format!("http://{addr}"))
                .with_output_format(ElevenLabsOutputFormat::Pcm24000)
                .with_api_key("xi-24k-key"),
        );

        let mut received = Vec::new();
        tts.synthesize_16khz("Twenty four kilohertz.", &CancelToken::new(), &mut |pcm| {
            received.extend_from_slice(pcm);
            Ok(())
        })
        .expect("pcm_24000 succeeds");
        server.join().expect("server");

        assert_eq!(received.len(), 1_600);
    }

    #[test]
    fn tts_rejects_redirects_and_redacts_401_for_both_clients() {
        for use_elevenlabs in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
            let addr = listener.local_addr().expect("addr");
            let server = thread::spawn(move || {
                let (mut stream, _) = listener.accept().expect("accept");
                let _ = read_full_http_request(&mut stream);
                let _ = stream.write_all(
                    b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            });

            let err = if use_elevenlabs {
                let mut tts = ElevenLabsTts::new(
                    ElevenLabsTtsConfig::for_voice("JBFqnCBsd6RMkjVDRZzb")
                        .with_api_base(format!("http://{addr}"))
                        .with_api_key("xi-redirect-secret"),
                );
                tts.synthesize_16khz("hi", &CancelToken::new(), &mut |_| Ok(()))
                    .expect_err("redirect must fail")
            } else {
                let mut tts = OpenAiCompatTts::new(
                    OpenAiCompatTtsConfig::for_endpoint(format!("http://{addr}"))
                        .with_api_key("sk-redirect-secret"),
                );
                tts.synthesize_16khz("hi", &CancelToken::new(), &mut |_| Ok(()))
                    .expect_err("redirect must fail")
            };
            server.join().expect("server");
            let msg = err.to_string();
            assert!(matches!(err, VoiceError::Tts(_)));
            assert!(msg.contains("302") && msg.contains("redirect"));
            assert!(!msg.contains("redirect-secret"));
        }

        // 401 secret redaction
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let _ = read_full_http_request(&mut stream);
            let body = r#"{"detail":"invalid key xi-401-secret"}"#;
            let resp = format!(
                "HTTP/1.1 401 Unauthorized\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        });
        let mut tts = ElevenLabsTts::new(
            ElevenLabsTtsConfig::for_voice("JBFqnCBsd6RMkjVDRZzb")
                .with_api_base(format!("http://{addr}"))
                .with_api_key("xi-401-secret"),
        );
        let err = tts
            .synthesize_16khz("hi", &CancelToken::new(), &mut |_| Ok(()))
            .expect_err("401 must fail");
        server.join().expect("server");
        let msg = err.to_string();
        assert!(msg.contains("401"));
        assert!(!msg.contains("xi-401-secret"));
        assert!(!msg.contains("invalid key"));
    }

    #[test]
    fn tts_stalled_body_cancel_exits_worker_under_500ms_for_both_clients() {
        for use_elevenlabs in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
            let addr = listener.local_addr().expect("addr");
            let release_server = Arc::new(AtomicBool::new(false));
            let release_srv = Arc::clone(&release_server);

            let (_, first_chunk_pcm) = if use_elevenlabs {
                sine_pcm16_bytes(16_000, 1_600, 440.0)
            } else {
                sine_pcm16_bytes(24_000, 2_400, 440.0)
            };

            let server = thread::spawn(move || {
                let (mut stream, _) = listener.accept().expect("accept");
                let _ = read_full_http_request(&mut stream);
                let _ = stream.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
                );
                write_http_chunk(&mut stream, &first_chunk_pcm);
                // Hold TCP socket open without sending chunk 2 or EOF.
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
            let cancel_at_cb = Arc::clone(&cancel_at);
            let mut chunks_seen = 0usize;

            let mut on_chunk = |pcm: &[f32]| -> Result<(), VoiceError> {
                assert!(!pcm.is_empty(), "TTS chunk must be non-empty");
                chunks_seen += 1;
                if chunks_seen == 1 {
                    let trigger = cancel_trigger.clone();
                    let ts = Arc::clone(&cancel_at_cb);
                    thread::spawn(move || {
                        thread::sleep(Duration::from_millis(60));
                        *ts.lock().expect("lock") = Some(Instant::now());
                        trigger.cancel();
                    });
                }
                Ok(())
            };

            let err = if use_elevenlabs {
                let mut tts = ElevenLabsTts::new(
                    ElevenLabsTtsConfig::for_voice("JBFqnCBsd6RMkjVDRZzb")
                        .with_api_base(format!("http://{addr}"))
                        .with_api_key("xi-key")
                        .with_chunk_samples(1_600),
                );
                tts.synthesize_16khz("cancel me mid stream", &cancel, &mut on_chunk)
                    .expect_err("elevenlabs stalled body must cancel")
            } else {
                let mut tts = OpenAiCompatTts::new(
                    OpenAiCompatTtsConfig::for_endpoint(format!("http://{addr}"))
                        .with_api_key("sk-key")
                        .with_chunk_samples(1_600),
                );
                tts.synthesize_16khz("cancel me mid stream", &cancel, &mut on_chunk)
                    .expect_err("openai stalled body must cancel")
            };

            let cancelled_at = cancel_at
                .lock()
                .expect("lock")
                .expect("cancel timestamp recorded");
            assert_eq!(chunks_seen, 1);
            assert!(matches!(err, VoiceError::Cancelled), "got {err:?}");
            assert!(
                cancelled_at.elapsed() < Duration::from_millis(500),
                "TTS cancel took {:?}",
                cancelled_at.elapsed()
            );
            assert!(
                exit_rx.recv_timeout(Duration::from_millis(500)).is_ok(),
                "TTS worker thread remained alive after stalled-body cancel"
            );

            release_server.store(true, Ordering::Release);
            server.join().expect("server");
        }
    }

    #[test]
    fn tts_on_chunk_error_aborts_stream_and_exits_worker_promptly() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let release_server = Arc::new(AtomicBool::new(false));
        let release_srv = Arc::clone(&release_server);

        let (_, first_chunk_pcm) = sine_pcm16_bytes(16_000, 1_600, 440.0);
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let _ = read_full_http_request(&mut stream);
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            );
            write_http_chunk(&mut stream, &first_chunk_pcm);
            let deadline = Instant::now() + Duration::from_secs(10);
            while !release_srv.load(Ordering::Acquire) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            drop(stream);
        });

        let exit_rx = install_worker_exit_hook();
        let mut tts = ElevenLabsTts::new(
            ElevenLabsTtsConfig::for_voice("JBFqnCBsd6RMkjVDRZzb")
                .with_api_base(format!("http://{addr}"))
                .with_api_key("xi-key")
                .with_chunk_samples(1_600),
        );
        let started = Instant::now();
        let err = tts
            .synthesize_16khz("stop on sink err", &CancelToken::new(), &mut |_| {
                Err(VoiceError::AudioSink("sink closed".to_owned()))
            })
            .expect_err("on_chunk error must abort stream");
        assert!(matches!(err, VoiceError::AudioSink(msg) if msg == "sink closed"));
        assert!(
            exit_rx.recv_timeout(Duration::from_millis(500)).is_ok(),
            "worker must exit promptly after on_chunk error"
        );
        assert!(started.elapsed() < Duration::from_secs(2));

        release_server.store(true, Ordering::Release);
        server.join().expect("server");
    }

    #[cfg(not(feature = "https"))]
    #[test]
    fn cloud_tts_https_guard_returns_actionable_error_without_https_feature() {
        let cancel = CancelToken::new();

        let mut openai =
            OpenAiCompatTts::new(OpenAiCompatTtsConfig::default().with_api_key("sk-never-leak"));
        let err_oai = openai
            .synthesize_16khz("hello", &cancel, &mut |_| Ok(()))
            .expect_err("https without feature must fail");
        let msg_oai = err_oai.to_string();
        assert!(matches!(err_oai, VoiceError::Tts(_)));
        assert!(msg_oai.contains("--features https"));
        assert!(!msg_oai.contains("sk-never-leak"));

        let mut el =
            ElevenLabsTts::new(ElevenLabsTtsConfig::default().with_api_key("xi-never-leak"));
        let err_el = el
            .synthesize_16khz("hello", &cancel, &mut |_| Ok(()))
            .expect_err("https without feature must fail");
        let msg_el = err_el.to_string();
        assert!(matches!(err_el, VoiceError::Tts(_)));
        assert!(msg_el.contains("--features https"));
        assert!(!msg_el.contains("xi-never-leak"));

        let mut xai = XaiTts::new(XaiTtsConfig::default().with_api_key("xai-never-leak"));
        let xai_err = xai
            .synthesize_16khz("hello", &cancel, &mut |_| Ok(()))
            .expect_err("https without feature must fail");
        let xai_msg = xai_err.to_string();
        assert!(matches!(xai_err, VoiceError::Tts(_)));
        assert!(xai_msg.contains("--features https"));
        assert!(!xai_msg.contains("xai-never-leak"));

        let mut gem = GeminiTts::new(GeminiTtsConfig::default().with_api_key("gem-never-leak"));
        let err_gem = gem
            .synthesize_16khz("hello", &cancel, &mut |_| Ok(()))
            .expect_err("https without feature must fail");
        let msg_gem = err_gem.to_string();
        assert!(matches!(err_gem, VoiceError::Tts(_)));
        assert!(msg_gem.contains("--features https"));
        assert!(!msg_gem.contains("gem-never-leak"));
    }

    #[test]
    fn xai_tts_url_normalization_schema_and_streaming_pcm_contract() {
        assert_eq!(
            normalize_xai_tts_url("https://api.x.ai"),
            "https://api.x.ai/v1/tts"
        );
        assert_eq!(
            normalize_xai_tts_url("https://api.x.ai/v1"),
            "https://api.x.ai/v1/tts"
        );
        assert_eq!(
            normalize_xai_tts_url("https://api.x.ai/v1/tts/"),
            "https://api.x.ai/v1/tts"
        );
        assert_eq!(
            normalize_xai_tts_url("http://127.0.0.1:8080"),
            "http://127.0.0.1:8080/v1/tts"
        );

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let captured = Arc::new(Mutex::new(Vec::<u8>::new()));
        let captured_srv = Arc::clone(&captured);

        let (first_chunk_tx, first_chunk_rx) = mpsc::channel::<()>();
        let (samples_16k, pcm16_bytes) = sine_pcm16_bytes(16_000, 3_200, 480.0);
        let expected_f32: Vec<f32> = samples_16k
            .iter()
            .map(|&s| f32::from(s) / 32_768.0)
            .collect();
        let half = pcm16_bytes.len() / 2;
        let part1 = pcm16_bytes[..half].to_vec();
        let part2 = pcm16_bytes[half..].to_vec();

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
            *captured_srv.lock().expect("lock") = read_full_http_request(&mut stream);
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            );
            write_http_chunk(&mut stream, &part1);
            first_chunk_rx
                .recv_timeout(Duration::from_secs(3))
                .expect("xAI TTS must emit first PCM chunk BEFORE EOF");
            write_http_chunk(&mut stream, &part2);
            let _ = stream.write_all(b"0\r\n\r\n");
            let _ = stream.flush();
        });

        let cfg = XaiTtsConfig::for_endpoint(format!("http://{addr}/v1"))
            .with_voice_id("eve")
            .with_language("auto")
            .with_api_key("xai-static-ignored")
            .with_bearer_resolver(Arc::new(|| Ok(Some("xai-tts-oauth-bearer".to_owned()))))
            .with_chunk_samples(1_600);
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("xai-static-ignored"));
        assert!(dbg.contains("<redacted>"));

        let mut tts = XaiTts::new(cfg);
        let mut received = Vec::new();
        let mut signalled = false;
        tts.synthesize_16khz("Hello from xAI TTS.", &CancelToken::new(), &mut |pcm| {
            received.extend_from_slice(pcm);
            if !signalled {
                signalled = true;
                let _ = first_chunk_tx.send(());
            }
            Ok(())
        })
        .expect("xai tts succeeds");
        server.join().expect("server");

        assert_eq!(received, expected_f32);

        let raw = captured.lock().expect("lock");
        let header_end = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("header end");
        let headers = String::from_utf8_lossy(&raw[..header_end]);
        let body: Value = serde_json::from_slice(&raw[header_end + 4..]).expect("json body");

        assert!(
            headers.starts_with("POST /v1/tts HTTP/1.1\r\n"),
            "{headers}"
        );
        assert!(
            headers
                .lines()
                .any(|line| line.eq_ignore_ascii_case("authorization: bearer xai-tts-oauth-bearer")),
            "missing Bearer auth in:\n{headers}"
        );
        assert_eq!(body["text"], "Hello from xAI TTS.");
        assert_eq!(body["voice_id"], "eve");
        assert_eq!(body["language"], "auto");
        assert_eq!(body["output_format"]["codec"], "pcm");
        assert_eq!(body["output_format"]["sample_rate"], 16_000);
    }

    #[test]
    fn xai_tts_supports_24khz_resampling() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (_, pcm24_bytes) = sine_pcm16_bytes(24_000, 2_400, 440.0);

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let req = read_full_http_request(&mut stream);
            let header_end = req
                .windows(4)
                .position(|w| w == b"\r\n\r\n")
                .expect("header end");
            let body: Value = serde_json::from_slice(&req[header_end + 4..]).expect("json");
            assert_eq!(body["output_format"]["sample_rate"], 24_000);
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                pcm24_bytes.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(&pcm24_bytes);
        });

        let mut tts = XaiTts::new(
            XaiTtsConfig::for_endpoint(format!("http://{addr}"))
                .with_voice_id("ara")
                .with_language("en")
                .with_sample_rate_hz(24_000)
                .with_api_key("xai-24k"),
        );
        let mut received = Vec::new();
        tts.synthesize_16khz("Resampled xAI.", &CancelToken::new(), &mut |pcm| {
            received.extend_from_slice(pcm);
            Ok(())
        })
        .expect("xai 24k succeeds");
        server.join().expect("server");
        assert_eq!(received.len(), 1_600);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn gemini_tts_streams_sse_24khz_pcm_before_eof_skips_thought_and_supports_json_fallback() {
        assert_eq!(DEFAULT_GEMINI_TTS_MODEL, "gemini-3.8-flash-tts");
        assert_eq!(DEFAULT_GEMINI_TTS_VOICE, "Kore");
        assert_eq!(
            build_gemini_tts_stream_url(
                "https://generativelanguage.googleapis.com",
                DEFAULT_GEMINI_TTS_MODEL
            )
            .expect("valid url"),
            "https://generativelanguage.googleapis.com/v1beta/models/gemini-3.8-flash-tts:streamGenerateContent?alt=sse"
        );
        assert_eq!(
            parse_pcm_sample_rate_from_mime("audio/L16;codec=pcm;rate=24000"),
            24_000
        );
        assert_eq!(
            parse_pcm_sample_rate_from_mime("audio/L16; codec=pcm; rate=16000"),
            16_000
        );
        assert_eq!(parse_pcm_sample_rate_from_mime("audio/L16"), 24_000);
        assert!(validate_gemini_tts_voice("Kore").is_ok());
        assert!(validate_gemini_tts_voice("").is_err());
        assert!(validate_gemini_tts_voice("Kore\nBad").is_err());

        // 1. Streaming SSE response: 4_800 samples @ 24 kHz split across 2 SSE frames.
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let captured = Arc::new(Mutex::new(Vec::<u8>::new()));
        let captured_srv = Arc::clone(&captured);

        let (first_chunk_tx, first_chunk_rx) = mpsc::channel::<()>();
        let (_, pcm24_bytes) = sine_pcm16_bytes(24_000, 4_800, 440.0);
        let half = pcm24_bytes.len() / 2;
        let b64_part1 = BASE64_STANDARD.encode(&pcm24_bytes[..half]);
        let b64_part2 = BASE64_STANDARD.encode(&pcm24_bytes[half..]);

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
            *captured_srv.lock().expect("lock") = read_full_http_request(&mut stream);
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            );
            let frame1 = json!({
                "candidates": [{
                    "content": {
                        "parts": [
                            { "thought": true, "text": "internal thought ignored" },
                            { "inlineData": { "mimeType": "audio/L16;codec=pcm;rate=24000", "data": b64_part1 } }
                        ]
                    }
                }]
            });
            let sse1 = format!("data: {frame1}\n\n");
            write_http_chunk(&mut stream, sse1.as_bytes());
            first_chunk_rx
                .recv_timeout(Duration::from_secs(3))
                .expect("Gemini TTS must emit first PCM chunk BEFORE second SSE frame or EOF");

            let frame2 = json!({
                "candidates": [{
                    "content": {
                        "parts": [
                            { "inlineData": { "mimeType": "audio/L16;codec=pcm;rate=24000", "data": b64_part2 } }
                        ]
                    }
                }]
            });
            let sse2 = format!("data: {frame2}\n\n");
            write_http_chunk(&mut stream, sse2.as_bytes());
            let _ = stream.write_all(b"0\r\n\r\n");
            let _ = stream.flush();
        });

        let cfg = GeminiTtsConfig::for_base(format!("http://{addr}"))
            .with_model(DEFAULT_GEMINI_TTS_MODEL)
            .with_voice_name("Puck")
            .with_api_key("gem-tts-secret-42")
            .with_chunk_samples(1_600);
        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("gem-tts-secret-42"));
        assert!(dbg.contains("<redacted>"));

        let mut tts = GeminiTts::new(cfg);
        let mut received = Vec::new();
        let mut chunk_count = 0usize;
        let mut signalled = false;
        tts.synthesize_16khz(
            "Hello from Gemini streaming TTS.",
            &CancelToken::new(),
            &mut |pcm| {
                chunk_count += 1;
                received.extend_from_slice(pcm);
                if !signalled {
                    signalled = true;
                    let _ = first_chunk_tx.send(());
                }
                Ok(())
            },
        )
        .expect("gemini sse tts succeeds");
        server.join().expect("server");

        assert!(chunk_count >= 2);
        assert_eq!(received.len(), 3_200);

        let raw = captured.lock().expect("lock");
        let header_end = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("header end");
        let headers = String::from_utf8_lossy(&raw[..header_end]);
        let body: Value = serde_json::from_slice(&raw[header_end + 4..]).expect("json body");

        assert!(
            headers.starts_with(
                "POST /v1beta/models/gemini-3.8-flash-tts:streamGenerateContent?alt=sse HTTP/1.1\r\n"
            ),
            "{headers}"
        );
        assert!(
            !headers.contains("?key=") && !headers.contains("&key="),
            "must never place Gemini API key in URL"
        );
        assert!(
            headers
                .lines()
                .any(|line| line.eq_ignore_ascii_case("x-goog-api-key: gem-tts-secret-42")),
            "missing x-goog-api-key header in:\n{headers}"
        );
        assert_eq!(
            body["contents"][0]["parts"][0]["text"],
            "Hello from Gemini streaming TTS."
        );
        assert_eq!(
            body["generationConfig"]["responseModalities"],
            json!(["AUDIO"])
        );
        assert_eq!(
            body["generationConfig"]["speechConfig"]["voiceConfig"]["prebuiltVoiceConfig"]["voiceName"],
            "Puck"
        );

        // 2. Plain `application/json` single-response fallback also decodes cleanly.
        let listener2 = TcpListener::bind("127.0.0.1:0").expect("bind2");
        let addr2 = listener2.local_addr().expect("addr2");
        let (_, pcm24_single) = sine_pcm16_bytes(24_000, 2_400, 520.0);
        let b64_single = BASE64_STANDARD.encode(&pcm24_single);
        let server2 = thread::spawn(move || {
            let (mut stream, _) = listener2.accept().expect("accept2");
            let _ = read_full_http_request(&mut stream);
            let payload = json!({
                "candidates": [{
                    "content": {
                        "parts": [
                            { "inlineData": { "mimeType": "audio/L16;codec=pcm;rate=24000", "data": b64_single } }
                        ]
                    }
                }]
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                payload.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        });

        let mut tts2 = GeminiTts::new(
            GeminiTtsConfig::for_base(format!("http://{addr2}")).with_api_key("gem-json-key"),
        );
        let mut received2 = Vec::new();
        tts2.synthesize_16khz("Single JSON fallback.", &CancelToken::new(), &mut |pcm| {
            received2.extend_from_slice(pcm);
            Ok(())
        })
        .expect("gemini json fallback succeeds");
        server2.join().expect("server2");
        assert_eq!(received2.len(), 1_600);
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn xai_and_gemini_tts_reject_redirects_redact_401_and_cancel_under_500ms() {
        for use_gemini in [false, true] {
            // Redirect rejected
            {
                let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
                let addr = listener.local_addr().expect("addr");
                let server = thread::spawn(move || {
                    let (mut stream, _) = listener.accept().expect("accept");
                    let _ = read_full_http_request(&mut stream);
                    let _ = stream.write_all(
                        b"HTTP/1.1 307 Temporary Redirect\r\nLocation: http://127.0.0.1:1/steal\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                });
                let err = if use_gemini {
                    let mut tts = GeminiTts::new(
                        GeminiTtsConfig::for_base(format!("http://{addr}"))
                            .with_api_key("gem-tts-redir-secret"),
                    );
                    tts.synthesize_16khz("hi", &CancelToken::new(), &mut |_| Ok(()))
                        .expect_err("redirect")
                } else {
                    let mut tts = XaiTts::new(
                        XaiTtsConfig::for_endpoint(format!("http://{addr}"))
                            .with_api_key("xai-tts-redir-secret"),
                    );
                    tts.synthesize_16khz("hi", &CancelToken::new(), &mut |_| Ok(()))
                        .expect_err("redirect")
                };
                server.join().expect("server");
                let msg = err.to_string();
                assert!(matches!(err, VoiceError::Tts(_)));
                assert!(msg.contains("307") && msg.contains("redirect"));
                assert!(!msg.contains("redir-secret"));
            }

            // 401 secret redaction + dropped body
            {
                let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
                let addr = listener.local_addr().expect("addr");
                let server = thread::spawn(move || {
                    let (mut stream, _) = listener.accept().expect("accept");
                    let _ = read_full_http_request(&mut stream);
                    let body = r#"{"error":"unauthorized tts-401-secret"}"#;
                    let resp = format!(
                        "HTTP/1.1 401 Unauthorized\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                });
                let err = if use_gemini {
                    let mut tts = GeminiTts::new(
                        GeminiTtsConfig::for_base(format!("http://{addr}"))
                            .with_api_key("tts-401-secret"),
                    );
                    tts.synthesize_16khz("hi", &CancelToken::new(), &mut |_| Ok(()))
                        .expect_err("401")
                } else {
                    let mut tts = XaiTts::new(
                        XaiTtsConfig::for_endpoint(format!("http://{addr}"))
                            .with_api_key("tts-401-secret"),
                    );
                    tts.synthesize_16khz("hi", &CancelToken::new(), &mut |_| Ok(()))
                        .expect_err("401")
                };
                server.join().expect("server");
                let msg = err.to_string();
                assert!(msg.contains("401"));
                assert!(!msg.contains("tts-401-secret"));
                assert!(!msg.contains("unauthorized"));
            }

            // Stalled-body cancel exits worker under 500 ms.
            {
                let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
                let addr = listener.local_addr().expect("addr");
                let release_server = Arc::new(AtomicBool::new(false));
                let release_srv = Arc::clone(&release_server);

                let (_, pcm16_part) = sine_pcm16_bytes(16_000, 1_600, 440.0);
                let (_, pcm24_part) = sine_pcm16_bytes(24_000, 2_400, 440.0);
                let b64_24 = BASE64_STANDARD.encode(&pcm24_part);

                let server = thread::spawn(move || {
                    let (mut stream, _) = listener.accept().expect("accept");
                    let _ = read_full_http_request(&mut stream);
                    if use_gemini {
                        let _ = stream.write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
                        );
                        let frame = json!({
                            "candidates": [{
                                "content": {
                                    "parts": [
                                        { "inlineData": { "mimeType": "audio/L16;codec=pcm;rate=24000", "data": b64_24 } }
                                    ]
                                }
                            }]
                        });
                        let sse = format!("data: {frame}\n\n");
                        write_http_chunk(&mut stream, sse.as_bytes());
                    } else {
                        let _ = stream.write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
                        );
                        write_http_chunk(&mut stream, &pcm16_part);
                    }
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
                let cancel_at_cb = Arc::clone(&cancel_at);
                let mut chunks_seen = 0usize;

                let mut on_chunk = |pcm: &[f32]| -> Result<(), VoiceError> {
                    assert!(!pcm.is_empty(), "TTS chunk must be non-empty");
                    chunks_seen += 1;
                    if chunks_seen == 1 {
                        let trigger = cancel_trigger.clone();
                        let ts = Arc::clone(&cancel_at_cb);
                        thread::spawn(move || {
                            thread::sleep(Duration::from_millis(60));
                            *ts.lock().expect("lock") = Some(Instant::now());
                            trigger.cancel();
                        });
                    }
                    Ok(())
                };

                let err = if use_gemini {
                    let mut tts = GeminiTts::new(
                        GeminiTtsConfig::for_base(format!("http://{addr}"))
                            .with_api_key("gem-key")
                            .with_chunk_samples(1_600),
                    );
                    tts.synthesize_16khz("cancel gemini stream", &cancel, &mut on_chunk)
                        .expect_err("gemini cancel")
                } else {
                    let mut tts = XaiTts::new(
                        XaiTtsConfig::for_endpoint(format!("http://{addr}"))
                            .with_api_key("xai-key")
                            .with_chunk_samples(1_600),
                    );
                    tts.synthesize_16khz("cancel xai stream", &cancel, &mut on_chunk)
                        .expect_err("xai cancel")
                };

                let cancelled_at = cancel_at.lock().expect("lock").expect("ts");
                assert_eq!(chunks_seen, 1);
                assert!(matches!(err, VoiceError::Cancelled), "got {err:?}");
                assert!(cancelled_at.elapsed() < Duration::from_millis(500));
                assert!(exit_rx.recv_timeout(Duration::from_millis(500)).is_ok());

                release_server.store(true, Ordering::Release);
                server.join().expect("server");
            }
        }
    }
}
