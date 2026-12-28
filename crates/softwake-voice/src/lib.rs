//! Modular, 100% local Phase-1 awake conversation engine (`softwake-voice`).
//!
//! Designed for consumer hardware (including Intel Arc Vulkan, Apple Metal, and
//! CPU-only setups) with zero CUDA requirement, zero external media-player
//! subprocesses, and instant barge-in / `Sleep` cancellation:
//!
//! - **Turn detection ([`turn`], [`smart_turn`]):** Pure-Rust 80-bin Whisper
//!   log-mel feature extractor (`[1, 80, 800]`), optional ONNX Runtime
//!   [`SmartTurnOnnx`] (`smart-turn` feature), and snappy deterministic
//!   [`VadSilenceTurnDetector`] fallback (`550 ms`).
//! - **Local STT ([`stt`]):** [`SttEngine`] trait, CI-safe [`MockStt`], and
//!   `sherpa-onnx` Moonshine / Parakeet TDT ([`SherpaStt`] under `sherpa-local`).
//! - **Local LLM ([`llm`], [`llama_server`]):** [`LlmBackend`] trait,
//!   [`LocalLlmClient`] OpenAI-compatible HTTP SSE streaming client, cross-platform
//!   [`LlamaServerManager`] (Vulkan / Metal / CPU + external endpoint mode), and
//!   [`ManagedLlmBackend`].
//! - **Streaming TTS ([`sentence`], [`tts`]):** [`SentenceChunker`] with markdown
//!   stripping, [`TtsEngine`] trait, pure-Rust 16 kHz resampler, CI-safe [`MockTts`],
//!   and `sherpa-onnx` Kokoro-82M ([`SherpaKokoroTts`] under `sherpa-local`).
//! - **Orchestration & Manifest ([`engine`], [`models`]):** [`LocalConversationEngine`],
//!   [`MockConversationEngine`], and canonical [`ModelSpec`] metadata for `softwaked setup`.

pub mod engine;
pub mod llama_server;
pub mod llm;
pub mod llm_anthropic;
pub mod llm_gemini;
mod llm_http;
pub mod models;
mod pcm_wav;
pub mod provider_keys;
pub mod sentence;
pub mod smart_turn;
pub mod stt;
pub mod stt_cloud;
pub mod traits;
pub mod tts;
pub mod tts_cloud;
pub mod turn;
pub mod vision;
pub mod xai_oauth;
pub mod xai_s2s;
pub mod xai_secrets;
mod xdg;

pub use engine::{
    ConversationEngineConfig, DEFAULT_MAX_TOOL_STEPS, DEFAULT_TTS_QUEUE_CAPACITY,
    LocalConversationEngine, MAX_TOOL_STEPS, MIN_TOOL_STEPS, MockConversationEngine,
};
pub use llama_server::{
    GpuBackend, LlamaServerConfig, LlamaServerManager, LlamaServerMode, ManagedLlmBackend,
};
pub use llm::{
    BearerResolver, ChatMessage, ChatRole, LlmBackend, LlmStepOutput, LocalLlmClient,
    LocalLlmConfig, MockLlm, MockLlmStep, OpenAiCompatLlmClient, OpenAiCompatLlmConfig,
    OpenAiToolCall, OpenAiToolCallFunction, ToolCall, ToolChoice, ToolDefinition,
    normalize_chat_completions_url,
};
pub use llm_anthropic::{
    ANTHROPIC_API_BASE, ANTHROPIC_API_VERSION, AnthropicLlmClient, AnthropicLlmConfig,
    DEFAULT_ANTHROPIC_MAX_TOKENS, DEFAULT_ANTHROPIC_MODEL, build_anthropic_request_json,
    build_anthropic_request_json_with_tool_choice, normalize_anthropic_messages_url,
};
pub use llm_gemini::{
    DEFAULT_GEMINI_LLM_MODEL, DEFAULT_GEMINI_MAX_OUTPUT_TOKENS, GeminiLlmClient, GeminiLlmConfig,
    build_gemini_request_json, build_gemini_request_json_with_tool_choice, build_gemini_stream_url,
};
pub use models::{
    KOKORO_EN_V0_19, KOKORO_MULTI_LANG_V1_0, MOONSHINE_BASE_EN, MOONSHINE_TINY_EN, ModelFile,
    ModelKind, ModelSpec, PARAKEET_TDT_0_6B_INT8, PHASE1_MODELS, QWEN2_5_3B_INSTRUCT_Q4_K_M,
    QWEN3_4B_Q4_K_M, SMART_TURN_V3_2_CPU, all_models, model_by_id, models_by_kind,
    recommended_models,
};
pub use pcm_wav::{TALK_MAX_SAMPLES, TALK_MIN_SAMPLES, TalkBuffer, wav_from_pcm16};
pub use provider_keys::{
    ANTHROPIC_API_KEY_ENV, DEEPGRAM_API_KEY_ENV, ELEVENLABS_API_KEY_ENV, EnvLookup,
    GROQ_API_KEY_ENV, OPENAI_API_KEY_ENV, OPENROUTER_API_KEY_ENV, PROVIDER_KEYS_FILENAME,
    ProviderKeyId, ProviderKeySource, ProviderKeyStatus, all_provider_key_statuses,
    bearer_resolver_for_provider, bearer_resolver_with_hooks, current_provider_key_statuses,
    default_bearer_resolver, load_saved_key, provider_key_status, provider_keys_path, remove_key,
    resolve_key, resolve_xai_key, set_key, system_env_lookup, validate_api_key,
};
pub use sentence::{SentenceChunker, SentenceChunkerConfig, sanitize_for_speech};
#[cfg(feature = "smart-turn")]
pub use smart_turn::SmartTurnOnnx;
pub use smart_turn::{
    ORT_REQUIRED_VERSION, SMART_TURN_DEFAULT_THRESHOLD, SMART_TURN_FEATURE_LEN,
    SMART_TURN_SAMPLE_RATE, SMART_TURN_WINDOW_SAMPLES, SMART_TURN_WINDOW_SECS, SmartTurnConfig,
    WHISPER_HOP_LENGTH, WHISPER_N_FFT, WHISPER_N_FRAMES, WHISPER_N_MELS, WhisperLogMelExtractor,
    discover_ort_dylib, extract_whisper_log_mel_80x800, managed_ort_dylib_path, ort_dylib_filename,
    prepare_smart_turn_window,
};
#[cfg(feature = "sherpa-local")]
pub use stt::SherpaStt;
pub use stt::{MockStt, SherpaSttConfig, SttEngine, SttModelKind};
pub use stt_cloud::{
    DEEPGRAM_API_BASE, DEFAULT_DEEPGRAM_STT_MODEL, DEFAULT_GEMINI_STT_MAX_OUTPUT_TOKENS,
    DEFAULT_GEMINI_STT_MODEL, DEFAULT_GROQ_STT_MODEL, DEFAULT_OPENAI_STT_MODEL,
    DEFAULT_XAI_STT_MODEL, DeepgramStt, DeepgramSttConfig, GROQ_STT_API_BASE, GeminiStt,
    GeminiSttConfig, MAX_STT_RESPONSE_BYTES, OPENAI_STT_API_BASE, OpenAiCompatStt,
    OpenAiCompatSttConfig, XaiStt, XaiSttConfig, build_deepgram_listen_url,
    build_gemini_stt_request_json, build_gemini_stt_url, build_multipart_transcription_body,
    build_xai_multipart_stt_body, normalize_audio_transcriptions_url, normalize_xai_stt_url,
    parse_deepgram_stt_response, parse_gemini_stt_response, parse_openai_stt_response,
    percent_encode_query_value, validate_deepgram_param, validate_openai_stt_field,
};
pub use traits::{
    AudioSink, CancelToken, ConversationEngine, MockAudioSink, ToolTurnDispatcher, TurnEvent,
    TurnOutcome, VOICE_SAMPLE_RATE_HZ, VoiceError,
};
#[cfg(feature = "sherpa-local")]
pub use tts::SherpaKokoroTts;
pub use tts::{KokoroTtsConfig, MockTts, TTS_OUTPUT_SAMPLE_RATE_HZ, TtsEngine, resample_to_16khz};
pub use tts_cloud::{
    DEFAULT_CLOUD_TTS_CHUNK_SAMPLES_16KHZ, DEFAULT_ELEVENLABS_MODEL, DEFAULT_ELEVENLABS_VOICE_ID,
    DEFAULT_GEMINI_TTS_MODEL, DEFAULT_GEMINI_TTS_VOICE, DEFAULT_OPENAI_TTS_MODEL,
    DEFAULT_OPENAI_TTS_VOICE, DEFAULT_XAI_TTS_LANGUAGE, DEFAULT_XAI_TTS_SAMPLE_RATE_HZ,
    DEFAULT_XAI_TTS_VOICE, ELEVENLABS_API_BASE, ElevenLabsOutputFormat, ElevenLabsTts,
    ElevenLabsTtsConfig, GEMINI_TTS_DEFAULT_PCM_RATE_HZ, GEMINI_TTS_MAX_JSON_RESPONSE_BYTES,
    GeminiTts, GeminiTtsConfig, OPENAI_TTS_API_BASE, OPENAI_TTS_PCM_RATE_HZ, OpenAiCompatTts,
    OpenAiCompatTtsConfig, XaiTts, XaiTtsConfig, build_elevenlabs_stream_url,
    build_gemini_tts_request_json, build_gemini_tts_stream_url, build_openai_tts_request_json,
    build_xai_tts_request_json, normalize_audio_speech_url, normalize_xai_tts_url,
    parse_pcm_sample_rate_from_mime, validate_elevenlabs_voice_id, validate_gemini_tts_voice,
    validate_tts_identifier,
};
pub use turn::{TurnDecision, TurnDetector, VadSilenceConfig, VadSilenceTurnDetector};
pub use vision::{
    DEFAULT_GEMINI_VISION_MAX_TOKENS, DEFAULT_GEMINI_VISION_MODEL, DEFAULT_VISION_MAX_TOKENS,
    DEFAULT_XAI_VISION_MODEL, GEMINI_API_BASE, GEMINI_API_KEY_ENV, GeminiVisionConfig,
    LocalVisionConfig, OpenAiVisionClient, UreqVisionTransport, VISION_CONNECT_TIMEOUT,
    VISION_READ_TIMEOUT, VisionAuthHeader, VisionBackendConfig, VisionHttpResponse,
    VisionHttpTransport, XaiVisionConfig, build_gemini_vision_request_json,
    build_vision_request_json, env_gemini_api_key, has_gemini_credentials, has_xai_credentials,
    is_gemini_model_id, is_xai_model_id, parse_gemini_vision_response_text,
    parse_vision_response_text, validate_gemini_model_id,
};
pub use xai_oauth::{
    DeviceCodeStart, DevicePoll, UreqXaiTransport, XAI_API_BASE, XAI_OAUTH_CLIENT_ID,
    XAI_OAUTH_DEVICE_URL, XAI_OAUTH_GRANT_DEVICE, XAI_OAUTH_ISSUER, XAI_OAUTH_SCOPE,
    XAI_OAUTH_TOKEN_URL, XAI_REFRESH_SKEW_MS, XaiHttpResponse, XaiTransport, access_needs_refresh,
    device_code_body, merge_refresh, now_unix_ms, parse_device_poll, parse_device_start,
    parse_token_response, poll_device_token, refresh_access_token, refresh_body,
    resolve_valid_bearer, start_device_auth, token_poll_body, validate_xai_verification_url,
};
pub use xai_s2s::{
    RealtimeToolDef, S2sConnector, S2sFrame, S2sSocket, VoiceAgentEvent, XAI_S2S_DEFAULT_SPEED,
    XAI_S2S_DEFAULT_VOICE, XAI_S2S_INPUT_RATE_HZ, XAI_S2S_INSTRUCTIONS_MAX_CHARS,
    XAI_S2S_MAX_SPEED, XAI_S2S_MIN_SPEED, XAI_S2S_MODEL_DEFAULT, XAI_S2S_OUTPUT_RATE_HZ,
    XAI_S2S_READ_TIMEOUT_MS, XAI_S2S_VOICES, XaiS2sClient, XaiS2sSession, append_audio_json,
    clamp_s2s_speed, clip_s2s_instructions, encode_pcm16_base64, f32_to_pcm16_samples,
    function_call_output_item_json, is_benign_cancel_error, parse_voice_agent_event,
    pcm16_le_bytes, pcm16_le_to_f32, response_cancel_json, response_create_json,
    session_update_json, session_update_json_with_tools, text_turn_item_json, validate_xai_voice,
    xai_realtime_url,
};
pub use xai_secrets::{
    OAuthTokenSet, XAI_API_KEY_ENV, XAI_AUTH_FILENAME, XaiAuthStatus, current_xai_auth_status,
    delete_xai_tokens, env_xai_api_key, load_xai_tokens, save_xai_tokens, softwake_state_dir,
    xai_auth_path, xai_auth_status,
};
pub use xdg::{asr_model_dir, llm_model_dir, softwake_data_dir, tts_model_dir, turn_model_dir};

#[cfg(test)]
mod tests {
    use super::{asr_model_dir, llm_model_dir, tts_model_dir, turn_model_dir};

    #[test]
    fn xdg_model_dirs_end_with_turn_asr_llm_and_tts() {
        let turn = turn_model_dir();
        let asr = asr_model_dir();
        let llm = llm_model_dir();
        let tts = tts_model_dir();
        assert!(turn.ends_with("softwake/turn") || turn.ends_with("softwake\\turn"));
        assert!(asr.ends_with("softwake/asr") || asr.ends_with("softwake\\asr"));
        assert!(llm.ends_with("softwake/llm") || llm.ends_with("softwake\\llm"));
        assert!(tts.ends_with("softwake/tts") || tts.ends_with("softwake\\tts"));
    }
}
