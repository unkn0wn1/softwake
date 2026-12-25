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
pub mod models;
mod pcm_wav;
pub mod sentence;
pub mod smart_turn;
pub mod stt;
pub mod traits;
pub mod tts;
pub mod turn;
mod xdg;

pub use engine::{ConversationEngineConfig, LocalConversationEngine, MockConversationEngine};
pub use llama_server::{
    GpuBackend, LlamaServerConfig, LlamaServerManager, LlamaServerMode, ManagedLlmBackend,
};
pub use llm::{
    ChatMessage, ChatRole, LlmBackend, LocalLlmClient, LocalLlmConfig, MockLlm,
    normalize_chat_completions_url,
};
pub use models::{
    KOKORO_EN_V0_19, KOKORO_MULTI_LANG_V1_0, MOONSHINE_BASE_EN, MOONSHINE_TINY_EN, ModelFile,
    ModelKind, ModelSpec, PARAKEET_TDT_0_6B_INT8, PHASE1_MODELS, QWEN2_5_3B_INSTRUCT_Q4_K_M,
    QWEN3_4B_Q4_K_M, SMART_TURN_V3_2_CPU, all_models, model_by_id, models_by_kind,
    recommended_models,
};
pub use pcm_wav::{TALK_MAX_SAMPLES, TALK_MIN_SAMPLES, TalkBuffer, wav_from_pcm16};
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
pub use traits::{
    AudioSink, CancelToken, ConversationEngine, MockAudioSink, TurnEvent, TurnOutcome,
    VOICE_SAMPLE_RATE_HZ, VoiceError,
};
#[cfg(feature = "sherpa-local")]
pub use tts::SherpaKokoroTts;
pub use tts::{KokoroTtsConfig, MockTts, TTS_OUTPUT_SAMPLE_RATE_HZ, TtsEngine, resample_to_16khz};
pub use turn::{TurnDecision, TurnDetector, VadSilenceConfig, VadSilenceTurnDetector};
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
