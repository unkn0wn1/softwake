//! Modular cascaded voice pipeline assembly, lazy-cached local ONNX handles,
//! provider key store configuration, and actionable credential validation.
//!
//! Preserves all PR 3 invariants:
//! - Local `SherpaStt` and `SherpaKokoroTts` handles are lazily initialized once
//!   and cached across live `Local <-> Cascaded <-> XaiS2s` hot-swaps.
//! - Cloud LLM stages (`xai`, `gemini`, `anthropic`, `openai`, `openrouter`,
//!   `custom-openai`) NEVER instantiate or spawn `LlamaServerManager` (`llama-server`).
//! - Constructing cloud STT/LLM/TTS clients performs strictly zero network I/O;
//!   all HTTP calls happen only during `Awake` turns and respect `CancelToken`.
//! - Zero secrets ever appear in `Debug`, `ProviderKeyStatusDto`, logs, or errors.

use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use softwake_ipc::{ProviderKeyStatusDto, VoiceBackend};
use softwake_voice::{
    ANTHROPIC_API_BASE, AnthropicLlmClient, AnthropicLlmConfig, AudioSink, BearerResolver,
    CancelToken, ConversationEngineConfig, DEEPGRAM_API_BASE, DEFAULT_ANTHROPIC_MODEL,
    DEFAULT_DEEPGRAM_STT_MODEL, DEFAULT_ELEVENLABS_MODEL, DEFAULT_ELEVENLABS_VOICE_ID,
    DEFAULT_GEMINI_LLM_MODEL, DEFAULT_GEMINI_STT_MODEL, DEFAULT_GEMINI_TTS_MODEL,
    DEFAULT_GEMINI_TTS_VOICE, DEFAULT_GROQ_STT_MODEL, DEFAULT_OPENAI_STT_MODEL,
    DEFAULT_OPENAI_TTS_MODEL, DEFAULT_OPENAI_TTS_VOICE, DEFAULT_XAI_STT_MODEL,
    DEFAULT_XAI_TTS_VOICE, DeepgramStt, DeepgramSttConfig, ELEVENLABS_API_BASE, ElevenLabsTts,
    ElevenLabsTtsConfig, EnvLookup, GEMINI_API_BASE, GROQ_STT_API_BASE, GeminiLlmClient,
    GeminiLlmConfig, GeminiStt, GeminiSttConfig, GeminiTts, GeminiTtsConfig, OPENAI_STT_API_BASE,
    OPENAI_TTS_API_BASE, OpenAiCompatLlmClient, OpenAiCompatLlmConfig, OpenAiCompatStt,
    OpenAiCompatSttConfig, OpenAiCompatTts, OpenAiCompatTtsConfig, ProviderKeyId,
    ProviderKeySource, ProviderKeyStatus, SttEngine, ToolTurnDispatcher, TtsEngine, TurnEvent,
    TurnOutcome, UreqXaiTransport, VoiceError, XAI_API_BASE, XaiStt, XaiSttConfig, XaiTts,
    XaiTtsConfig, all_provider_key_statuses, bearer_resolver_with_hooks, provider_key_status,
    provider_keys_path, system_env_lookup, xai_auth_path,
};

use crate::config::PersistedCascadedConfig;
use crate::worker::{
    BoxLlm, BoxStt, BoxTts, ConfirmationTranscriber, DaemonConversationEngine, LocalEngineAdapter,
};

/// Default `OpenAI` Chat Completions API base URL.
pub const OPENAI_LLM_API_BASE: &str = "https://api.openai.com/v1";

/// Default `OpenRouter` API base URL.
pub const OPENROUTER_API_BASE: &str = "https://openrouter.ai/api/v1";

/// Default xAI chat model used when `llm_provider == "xai"` and `llm_model` is unset.
pub const DEFAULT_XAI_LLM_MODEL: &str = "grok-3-mini-fast";

/// Default `OpenAI` chat model used when `llm_provider == "openai"` and `llm_model` is unset.
pub const DEFAULT_OPENAI_LLM_MODEL: &str = "gpt-4o-mini";

/// Default `OpenRouter` chat model used when `llm_provider == "openrouter"` and `llm_model` is unset.
pub const DEFAULT_OPENROUTER_LLM_MODEL: &str = "openai/gpt-4o-mini";

/// Paths and environment lookup hook backing `provider-keys.json` and `xai-auth.json`.
///
/// Production uses [`ProviderKeyStoreConfig::default`] (platform state dir + host env).
/// Unit and integration tests construct [`ProviderKeyStoreConfig::isolated`] with
/// temp paths and an injected env lookup so tests remain 100% hermetic under
/// `unsafe_code = "deny"`.
#[derive(Clone)]
pub struct ProviderKeyStoreConfig {
    /// Path to `provider-keys.json`.
    pub keys_path: PathBuf,
    /// Path to `xai-auth.json`.
    pub xai_auth_path: PathBuf,
    /// Environment variable lookup closure.
    pub env_lookup: EnvLookup,
}

impl Default for ProviderKeyStoreConfig {
    fn default() -> Self {
        Self {
            keys_path: provider_keys_path(),
            xai_auth_path: xai_auth_path(),
            env_lookup: Arc::new(system_env_lookup),
        }
    }
}

impl fmt::Debug for ProviderKeyStoreConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProviderKeyStoreConfig")
            .field("keys_path", &self.keys_path)
            .field("xai_auth_path", &self.xai_auth_path)
            .field("env_lookup", &"<env_lookup>")
            .finish()
    }
}

impl ProviderKeyStoreConfig {
    /// Construct an isolated store targeting explicit temp paths with an empty
    /// environment lookup (no host env vars leaked into tests).
    #[must_use]
    pub fn isolated(keys_path: PathBuf, xai_auth_path: PathBuf) -> Self {
        Self {
            keys_path,
            xai_auth_path,
            env_lookup: Arc::new(|_| None),
        }
    }

    /// Override the environment variable lookup hook.
    #[must_use]
    pub fn with_env_lookup(mut self, env_lookup: EnvLookup) -> Self {
        self.env_lookup = env_lookup;
        self
    }

    /// Inspect read-only status for one provider (zero network I/O, zero secrets).
    #[must_use]
    pub fn status(&self, provider: ProviderKeyId) -> ProviderKeyStatus {
        provider_key_status(&self.keys_path, &self.xai_auth_path, provider, |var| {
            (self.env_lookup)(var)
        })
    }

    /// Inspect read-only statuses for all 8 supported providers (zero network I/O).
    #[must_use]
    pub fn all_statuses(&self) -> Vec<ProviderKeyStatus> {
        all_provider_key_statuses(&self.keys_path, &self.xai_auth_path, |var| {
            (self.env_lookup)(var)
        })
    }

    /// Convert all 8 provider statuses to wire [`ProviderKeyStatusDto`]s (zero secrets).
    #[must_use]
    pub fn all_status_dtos(&self) -> Vec<ProviderKeyStatusDto> {
        self.all_statuses()
            .into_iter()
            .map(provider_key_status_to_dto)
            .collect()
    }

    /// Return whether `provider` currently has any configured credential source.
    #[must_use]
    pub fn is_configured(&self, provider: ProviderKeyId) -> bool {
        self.status(provider).configured
    }

    /// Build a dynamic per-request [`BearerResolver`] for `provider` (zero network I/O on construction).
    #[must_use]
    pub fn bearer_resolver(&self, provider: ProviderKeyId) -> BearerResolver {
        bearer_resolver_with_hooks(
            provider,
            self.keys_path.clone(),
            self.xai_auth_path.clone(),
            Arc::new(UreqXaiTransport::new()),
            Arc::clone(&self.env_lookup),
        )
    }
}

/// Convert [`ProviderKeySource`] to its canonical wire spelling (`"oauth"`, `"file"`, `"env"`, `"none"`).
#[must_use]
pub const fn provider_key_source_str(source: ProviderKeySource) -> &'static str {
    match source {
        ProviderKeySource::OAuth => "oauth",
        ProviderKeySource::File => "file",
        ProviderKeySource::Env => "env",
        ProviderKeySource::None => "none",
    }
}

/// Convert a [`ProviderKeyStatus`] to wire [`ProviderKeyStatusDto`] (zero secrets).
#[must_use]
pub fn provider_key_status_to_dto(status: ProviderKeyStatus) -> ProviderKeyStatusDto {
    ProviderKeyStatusDto {
        provider: status.provider.as_str().to_owned(),
        configured: status.configured,
        source: provider_key_source_str(status.source).to_owned(),
    }
}

/// Map a Listen (`stt_provider`) identifier to its required cloud [`ProviderKeyId`], if any.
#[must_use]
pub fn required_stt_provider_key(stt_provider: &str) -> Option<ProviderKeyId> {
    match stt_provider.trim().to_ascii_lowercase().as_str() {
        "openai" => Some(ProviderKeyId::OpenAi),
        "xai" => Some(ProviderKeyId::Xai),
        "gemini" => Some(ProviderKeyId::Gemini),
        "groq" => Some(ProviderKeyId::Groq),
        "deepgram" => Some(ProviderKeyId::Deepgram),
        _ => None,
    }
}

/// Map a Think (`llm_provider`) identifier to its required cloud [`ProviderKeyId`], if any.
#[must_use]
pub fn required_llm_provider_key(llm_provider: &str) -> Option<ProviderKeyId> {
    match llm_provider.trim().to_ascii_lowercase().as_str() {
        "xai" => Some(ProviderKeyId::Xai),
        "gemini" => Some(ProviderKeyId::Gemini),
        "anthropic" => Some(ProviderKeyId::Anthropic),
        "openai" => Some(ProviderKeyId::OpenAi),
        "openrouter" => Some(ProviderKeyId::OpenRouter),
        _ => None,
    }
}

/// Map a Speak (`tts_provider`) identifier to its required cloud [`ProviderKeyId`], if any.
#[must_use]
pub fn required_tts_provider_key(tts_provider: &str) -> Option<ProviderKeyId> {
    match tts_provider.trim().to_ascii_lowercase().as_str() {
        "openai" => Some(ProviderKeyId::OpenAi),
        "xai" => Some(ProviderKeyId::Xai),
        "gemini" => Some(ProviderKeyId::Gemini),
        "elevenlabs" => Some(ProviderKeyId::ElevenLabs),
        _ => None,
    }
}

const fn provider_article_and_name(provider: ProviderKeyId) -> (&'static str, &'static str) {
    match provider {
        ProviderKeyId::OpenAi => ("an", "OpenAI"),
        ProviderKeyId::Anthropic => ("an", "Anthropic"),
        ProviderKeyId::Gemini => ("a", "Gemini"),
        ProviderKeyId::OpenRouter => ("an", "OpenRouter"),
        ProviderKeyId::Xai => ("an", "xAI"),
        ProviderKeyId::Groq => ("a", "Groq"),
        ProviderKeyId::Deepgram => ("a", "Deepgram"),
        ProviderKeyId::ElevenLabs => ("an", "ElevenLabs"),
    }
}

fn missing_stage_credential_message(
    stage_label: &str,
    local_fallback: &str,
    provider: ProviderKeyId,
) -> String {
    let (article, display) = provider_article_and_name(provider);
    if provider == ProviderKeyId::Xai {
        format!(
            "{stage_label} needs {article} {display} key (or xAI sign-in). Paste one above, or switch {stage_label} to {local_fallback}."
        )
    } else {
        format!(
            "{stage_label} needs {article} {display} key. Paste one above, or switch {stage_label} to {local_fallback}."
        )
    }
}

/// Verify that every cloud stage selected in `cfg` has a configured credential in
/// `key_store` (`xai-auth.json` OAuth / `provider-keys.json` / env) with zero network I/O.
///
/// # Errors
///
/// Returns an actionable operator-facing error naming the missing stage and provider.
pub fn validate_cascaded_credentials(
    cfg: &PersistedCascadedConfig,
    key_store: &ProviderKeyStoreConfig,
) -> Result<(), String> {
    if let Some(provider) = required_stt_provider_key(&cfg.stt_provider)
        && !key_store.is_configured(provider)
    {
        return Err(missing_stage_credential_message(
            "Listen", "Local", provider,
        ));
    }
    if let Some(provider) = required_llm_provider_key(&cfg.llm_provider)
        && !key_store.is_configured(provider)
    {
        return Err(missing_stage_credential_message(
            "Think",
            "Local Llama",
            provider,
        ));
    }
    if let Some(provider) = required_tts_provider_key(&cfg.tts_provider)
        && !key_store.is_configured(provider)
    {
        return Err(missing_stage_credential_message("Speak", "Local", provider));
    }
    Ok(())
}

struct LazySttSlot {
    instance: Option<BoxStt>,
    loader: Box<dyn FnMut() -> BoxStt + Send>,
}

/// Thread-safe lazily-initialized local [`SttEngine`] handle cached across
/// `Local <-> Cascaded <-> XaiS2s` hot-swaps so ONNX weights load at most once.
#[derive(Clone)]
pub struct LazySharedStt {
    inner: Arc<Mutex<LazySttSlot>>,
}

impl LazySharedStt {
    /// Construct a lazily-loaded shared local STT handle.
    #[must_use]
    pub fn new<F>(loader: F) -> Self
    where
        F: FnMut() -> BoxStt + Send + 'static,
    {
        Self {
            inner: Arc::new(Mutex::new(LazySttSlot {
                instance: None,
                loader: Box::new(loader),
            })),
        }
    }

    /// Construct an already-initialized shared local STT handle.
    #[must_use]
    pub fn from_ready(stt: BoxStt) -> Self {
        Self {
            inner: Arc::new(Mutex::new(LazySttSlot {
                instance: Some(stt),
                loader: Box::new(|| {
                    BoxStt(Box::new(crate::worker::MissingStt {
                        detail: "uninitialized".to_owned(),
                    }))
                }),
            })),
        }
    }
}

impl SttEngine for LazySharedStt {
    fn transcribe(
        &mut self,
        pcm_16khz: &[f32],
        cancel: &CancelToken,
    ) -> Result<String, VoiceError> {
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let slot = &mut *guard;
        let stt = slot.instance.get_or_insert_with(|| (slot.loader)());
        stt.transcribe(pcm_16khz, cancel)
    }
}

struct LazyTtsSlot {
    instance: Option<BoxTts>,
    loader: Box<dyn FnMut() -> BoxTts + Send>,
}

/// Thread-safe lazily-initialized local [`TtsEngine`] handle cached across
/// `Local <-> Cascaded <-> XaiS2s` hot-swaps so Kokoro-82M weights load at most once.
#[derive(Clone)]
pub struct LazySharedTts {
    inner: Arc<Mutex<LazyTtsSlot>>,
}

impl LazySharedTts {
    /// Construct a lazily-loaded shared local TTS handle.
    #[must_use]
    pub fn new<F>(loader: F) -> Self
    where
        F: FnMut() -> BoxTts + Send + 'static,
    {
        Self {
            inner: Arc::new(Mutex::new(LazyTtsSlot {
                instance: None,
                loader: Box::new(loader),
            })),
        }
    }

    /// Construct an already-initialized shared local TTS handle.
    #[must_use]
    pub fn from_ready(tts: BoxTts) -> Self {
        Self {
            inner: Arc::new(Mutex::new(LazyTtsSlot {
                instance: Some(tts),
                loader: Box::new(|| BoxTts(Box::new(crate::worker::SilentTts))),
            })),
        }
    }
}

impl TtsEngine for LazySharedTts {
    fn synthesize_16khz(
        &mut self,
        text: &str,
        cancel: &CancelToken,
        on_chunk: &mut dyn FnMut(&[f32]) -> Result<(), VoiceError>,
    ) -> Result<(), VoiceError> {
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let slot = &mut *guard;
        let tts = slot.instance.get_or_insert_with(|| (slot.loader)());
        tts.synthesize_16khz(text, cancel, on_chunk)
    }
}

/// Factory creating a local [`BoxLlm`] (`ManagedLlmBackend` or external `llama-server`)
/// ONLY when `VoiceBackend::Local` or `Cascaded(llm_provider == "local-llama")` is selected.
pub type LocalLlmFactory = Box<dyn FnMut(Option<&str>, Option<&str>) -> BoxLlm + Send>;

/// Hot-swappable [`DaemonConversationEngine`] supporting live switching across
/// `VoiceBackend::Local`, any `VoiceBackend::Cascaded` (STT/LLM/TTS combination),
/// and `VoiceBackend::XaiS2s` without restarting `softwaked`.
///
/// Guarantees:
/// - Local STT (`SherpaStt`) and local TTS (`SherpaKokoroTts`) are lazily loaded
///   at most once and reused across every hot-swap.
/// - Cloud LLM providers NEVER invoke `local_llm_factory` (zero `llama-server`
///   process / zero local LLM VRAM).
/// - `VoiceBackend::Cascaded` enables `record_interrupted_turns = true`.
/// - `confirmation_transcriber()` always tracks the currently active STT handle
///   (falling back to cached `local_stt` when in `XaiS2s`), keeping spoken Tier 2
///   confirmations working uninterrupted across hot-swaps.
pub struct SwappableConversationEngine {
    local_stt: LazySharedStt,
    local_tts: LazySharedTts,
    local_llm_factory: LocalLlmFactory,
    key_store: ProviderKeyStoreConfig,
    active_backend: VoiceBackend,
    active_cascaded: PersistedCascadedConfig,
    active_engine: Option<LocalEngineAdapter<BoxStt, BoxLlm, BoxTts>>,
    active_confirm_stt: Arc<Mutex<Option<ConfirmationTranscriber>>>,
    max_tool_steps: usize,
}

impl SwappableConversationEngine {
    /// Construct a swappable conversation engine configured for `initial_backend`
    /// and `initial_cascaded` (strictly zero network I/O and zero `llama-server`
    /// spawn on construction).
    #[must_use]
    pub fn new(
        initial_backend: VoiceBackend,
        initial_cascaded: &PersistedCascadedConfig,
        local_stt: LazySharedStt,
        local_tts: LazySharedTts,
        local_llm_factory: LocalLlmFactory,
        key_store: ProviderKeyStoreConfig,
    ) -> Self {
        let mut engine = Self {
            local_stt,
            local_tts,
            local_llm_factory,
            key_store,
            active_backend: initial_backend,
            active_cascaded: initial_cascaded.clone(),
            active_engine: None,
            active_confirm_stt: Arc::new(Mutex::new(None)),
            max_tool_steps: softwake_voice::DEFAULT_MAX_TOOL_STEPS,
        };
        if let Err(err) = engine.rebuild_active(initial_backend, initial_cascaded) {
            tracing::warn!(
                backend = %initial_backend,
                error = %err,
                "initial conversation engine build failed; will retry on reconfigure"
            );
        }
        engine
    }

    fn rebuild_active(
        &mut self,
        backend: VoiceBackend,
        cascaded: &PersistedCascadedConfig,
    ) -> Result<(), String> {
        if let Some(prev) = self.active_engine.as_mut() {
            prev.shutdown();
        }
        self.active_engine = None;
        self.active_backend = backend;
        self.active_cascaded = cascaded.clone();

        match backend {
            VoiceBackend::XaiS2s => {
                *self
                    .active_confirm_stt
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = None;
                Ok(())
            }
            VoiceBackend::Local => {
                let stt = BoxStt(Box::new(self.local_stt.clone()));
                let llm = (self.local_llm_factory)(None, None);
                let tts = BoxTts(Box::new(self.local_tts.clone()));
                let mut adapter = LocalEngineAdapter::with_config(
                    stt,
                    llm,
                    tts,
                    ConversationEngineConfig::default(),
                );
                adapter.set_max_tool_steps(self.max_tool_steps);
                *self
                    .active_confirm_stt
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = adapter.confirmation_transcriber();
                self.active_engine = Some(adapter);
                Ok(())
            }
            VoiceBackend::Cascaded => {
                let stt = self.build_cascaded_stt(cascaded)?;
                let llm = self.build_cascaded_llm(cascaded)?;
                let tts = self.build_cascaded_tts(cascaded)?;
                let cfg = ConversationEngineConfig {
                    record_interrupted_turns: true,
                    ..ConversationEngineConfig::default()
                };
                let mut adapter = LocalEngineAdapter::with_config(stt, llm, tts, cfg);
                adapter.set_max_tool_steps(self.max_tool_steps);
                *self
                    .active_confirm_stt
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner) = adapter.confirmation_transcriber();
                self.active_engine = Some(adapter);
                Ok(())
            }
        }
    }

    fn build_cascaded_stt(&self, cfg: &PersistedCascadedConfig) -> Result<BoxStt, String> {
        let provider = cfg.stt_provider.trim().to_ascii_lowercase();
        match provider.as_str() {
            "local-moonshine" => Ok(BoxStt(Box::new(self.local_stt.clone()))),
            "openai" => {
                let base = cfg.stt_base_url.as_deref().unwrap_or(OPENAI_STT_API_BASE);
                let model = cfg.stt_model.as_deref().unwrap_or(DEFAULT_OPENAI_STT_MODEL);
                let mut stt_cfg = OpenAiCompatSttConfig::for_endpoint(base)
                    .with_model(model)
                    .with_bearer_resolver(self.key_store.bearer_resolver(ProviderKeyId::OpenAi));
                if let Some(lang) = cfg.stt_language.as_deref() {
                    stt_cfg = stt_cfg.with_language(lang);
                }
                Ok(BoxStt(Box::new(OpenAiCompatStt::new(stt_cfg))))
            }
            "xai" => {
                let base = cfg.stt_base_url.as_deref().unwrap_or(XAI_API_BASE);
                let model = cfg.stt_model.as_deref().unwrap_or(DEFAULT_XAI_STT_MODEL);
                let mut stt_cfg = XaiSttConfig::for_endpoint(base)
                    .with_model(model)
                    .with_bearer_resolver(self.key_store.bearer_resolver(ProviderKeyId::Xai));
                if let Some(lang) = cfg.stt_language.as_deref() {
                    stt_cfg = stt_cfg.with_language(lang);
                }
                Ok(BoxStt(Box::new(XaiStt::new(stt_cfg))))
            }
            "gemini" => {
                let base = cfg.stt_base_url.as_deref().unwrap_or(GEMINI_API_BASE);
                let model = cfg.stt_model.as_deref().unwrap_or(DEFAULT_GEMINI_STT_MODEL);
                let mut stt_cfg = GeminiSttConfig::for_base(base)
                    .with_model(model)
                    .with_bearer_resolver(self.key_store.bearer_resolver(ProviderKeyId::Gemini));
                if let Some(lang) = cfg.stt_language.as_deref() {
                    stt_cfg = stt_cfg.with_language(lang);
                }
                Ok(BoxStt(Box::new(GeminiStt::new(stt_cfg))))
            }
            "groq" => {
                let base = cfg.stt_base_url.as_deref().unwrap_or(GROQ_STT_API_BASE);
                let model = cfg.stt_model.as_deref().unwrap_or(DEFAULT_GROQ_STT_MODEL);
                let mut stt_cfg = OpenAiCompatSttConfig::for_endpoint(base)
                    .with_model(model)
                    .with_bearer_resolver(self.key_store.bearer_resolver(ProviderKeyId::Groq));
                if let Some(lang) = cfg.stt_language.as_deref() {
                    stt_cfg = stt_cfg.with_language(lang);
                }
                Ok(BoxStt(Box::new(OpenAiCompatStt::new(stt_cfg))))
            }
            "deepgram" => {
                let base = cfg.stt_base_url.as_deref().unwrap_or(DEEPGRAM_API_BASE);
                let model = cfg
                    .stt_model
                    .as_deref()
                    .unwrap_or(DEFAULT_DEEPGRAM_STT_MODEL);
                let mut stt_cfg = DeepgramSttConfig::for_base(base)
                    .with_model(model)
                    .with_bearer_resolver(self.key_store.bearer_resolver(ProviderKeyId::Deepgram));
                if let Some(lang) = cfg.stt_language.as_deref() {
                    stt_cfg = stt_cfg.with_language(lang);
                }
                Ok(BoxStt(Box::new(DeepgramStt::new(stt_cfg))))
            }
            "custom-openai" => {
                let Some(base) = cfg.stt_base_url.as_deref() else {
                    return Err("custom-openai STT requires stt_base_url".to_owned());
                };
                let model = cfg.stt_model.as_deref().unwrap_or(DEFAULT_OPENAI_STT_MODEL);
                let mut stt_cfg = OpenAiCompatSttConfig::for_endpoint(base).with_model(model);
                if let Some(lang) = cfg.stt_language.as_deref() {
                    stt_cfg = stt_cfg.with_language(lang);
                }
                Ok(BoxStt(Box::new(OpenAiCompatStt::new(stt_cfg))))
            }
            other => Err(format!("unsupported cascaded stt_provider `{other}`")),
        }
    }

    fn build_cascaded_llm(&mut self, cfg: &PersistedCascadedConfig) -> Result<BoxLlm, String> {
        let provider = cfg.llm_provider.trim().to_ascii_lowercase();
        match provider.as_str() {
            "local-llama" => Ok((self.local_llm_factory)(
                cfg.llm_base_url.as_deref(),
                cfg.llm_model.as_deref(),
            )),
            "xai" => {
                let base = cfg.llm_base_url.as_deref().unwrap_or(XAI_API_BASE);
                let model = cfg.llm_model.as_deref().unwrap_or(DEFAULT_XAI_LLM_MODEL);
                let mut llm_cfg = OpenAiCompatLlmConfig::for_endpoint(base);
                model.clone_into(&mut llm_cfg.model);
                llm_cfg.bearer_resolver = Some(self.key_store.bearer_resolver(ProviderKeyId::Xai));
                Ok(BoxLlm(Box::new(OpenAiCompatLlmClient::new(llm_cfg))))
            }
            "gemini" => {
                let base = cfg.llm_base_url.as_deref().unwrap_or(GEMINI_API_BASE);
                let model = cfg.llm_model.as_deref().unwrap_or(DEFAULT_GEMINI_LLM_MODEL);
                let llm_cfg = GeminiLlmConfig::for_base(base, model)
                    .with_bearer_resolver(self.key_store.bearer_resolver(ProviderKeyId::Gemini));
                Ok(BoxLlm(Box::new(GeminiLlmClient::new(llm_cfg))))
            }
            "anthropic" => {
                let base = cfg.llm_base_url.as_deref().unwrap_or(ANTHROPIC_API_BASE);
                let model = cfg.llm_model.as_deref().unwrap_or(DEFAULT_ANTHROPIC_MODEL);
                let llm_cfg = AnthropicLlmConfig::for_endpoint(base)
                    .with_model(model)
                    .with_bearer_resolver(self.key_store.bearer_resolver(ProviderKeyId::Anthropic));
                Ok(BoxLlm(Box::new(AnthropicLlmClient::new(llm_cfg))))
            }
            "openai" => {
                let base = cfg.llm_base_url.as_deref().unwrap_or(OPENAI_LLM_API_BASE);
                let model = cfg.llm_model.as_deref().unwrap_or(DEFAULT_OPENAI_LLM_MODEL);
                let mut llm_cfg = OpenAiCompatLlmConfig::for_endpoint(base);
                model.clone_into(&mut llm_cfg.model);
                llm_cfg.bearer_resolver =
                    Some(self.key_store.bearer_resolver(ProviderKeyId::OpenAi));
                Ok(BoxLlm(Box::new(OpenAiCompatLlmClient::new(llm_cfg))))
            }
            "openrouter" => {
                let base = cfg.llm_base_url.as_deref().unwrap_or(OPENROUTER_API_BASE);
                let model = cfg
                    .llm_model
                    .as_deref()
                    .unwrap_or(DEFAULT_OPENROUTER_LLM_MODEL);
                let mut llm_cfg = OpenAiCompatLlmConfig::for_endpoint(base);
                model.clone_into(&mut llm_cfg.model);
                llm_cfg.bearer_resolver =
                    Some(self.key_store.bearer_resolver(ProviderKeyId::OpenRouter));
                llm_cfg
                    .extra_headers
                    .push(("HTTP-Referer".to_owned(), "https://softwake.app".to_owned()));
                llm_cfg
                    .extra_headers
                    .push(("X-Title".to_owned(), "Softwake".to_owned()));
                Ok(BoxLlm(Box::new(OpenAiCompatLlmClient::new(llm_cfg))))
            }
            "custom-openai" => {
                let Some(base) = cfg.llm_base_url.as_deref() else {
                    return Err("custom-openai LLM requires llm_base_url".to_owned());
                };
                let model = cfg.llm_model.as_deref().unwrap_or("local-model");
                let mut llm_cfg = OpenAiCompatLlmConfig::for_endpoint(base);
                model.clone_into(&mut llm_cfg.model);
                Ok(BoxLlm(Box::new(OpenAiCompatLlmClient::new(llm_cfg))))
            }
            other => Err(format!("unsupported cascaded llm_provider `{other}`")),
        }
    }

    fn build_cascaded_tts(&self, cfg: &PersistedCascadedConfig) -> Result<BoxTts, String> {
        let provider = cfg.tts_provider.trim().to_ascii_lowercase();
        match provider.as_str() {
            "local-kokoro" => Ok(BoxTts(Box::new(self.local_tts.clone()))),
            "openai" => {
                let base = cfg.tts_base_url.as_deref().unwrap_or(OPENAI_TTS_API_BASE);
                let model = cfg.tts_model.as_deref().unwrap_or(DEFAULT_OPENAI_TTS_MODEL);
                let voice = cfg.tts_voice.as_deref().unwrap_or(DEFAULT_OPENAI_TTS_VOICE);
                let tts_cfg = OpenAiCompatTtsConfig::for_endpoint(base)
                    .with_model(model)
                    .with_voice(voice)
                    .with_bearer_resolver(self.key_store.bearer_resolver(ProviderKeyId::OpenAi));
                Ok(BoxTts(Box::new(OpenAiCompatTts::new(tts_cfg))))
            }
            "xai" => {
                let base = cfg.tts_base_url.as_deref().unwrap_or(XAI_API_BASE);
                let voice = cfg.tts_voice.as_deref().unwrap_or(DEFAULT_XAI_TTS_VOICE);
                let tts_cfg = XaiTtsConfig::for_endpoint(base)
                    .with_voice_id(voice)
                    .with_bearer_resolver(self.key_store.bearer_resolver(ProviderKeyId::Xai));
                Ok(BoxTts(Box::new(XaiTts::new(tts_cfg))))
            }
            "gemini" => {
                let base = cfg.tts_base_url.as_deref().unwrap_or(GEMINI_API_BASE);
                let model = cfg.tts_model.as_deref().unwrap_or(DEFAULT_GEMINI_TTS_MODEL);
                let voice = cfg.tts_voice.as_deref().unwrap_or(DEFAULT_GEMINI_TTS_VOICE);
                let tts_cfg = GeminiTtsConfig::for_base(base)
                    .with_model(model)
                    .with_voice_name(voice)
                    .with_bearer_resolver(self.key_store.bearer_resolver(ProviderKeyId::Gemini));
                Ok(BoxTts(Box::new(GeminiTts::new(tts_cfg))))
            }
            "elevenlabs" => {
                let base = cfg.tts_base_url.as_deref().unwrap_or(ELEVENLABS_API_BASE);
                let model = cfg.tts_model.as_deref().unwrap_or(DEFAULT_ELEVENLABS_MODEL);
                let voice = cfg
                    .tts_voice
                    .as_deref()
                    .unwrap_or(DEFAULT_ELEVENLABS_VOICE_ID);
                let tts_cfg = ElevenLabsTtsConfig::for_voice(voice)
                    .with_api_base(base)
                    .with_model_id(model)
                    .with_bearer_resolver(
                        self.key_store.bearer_resolver(ProviderKeyId::ElevenLabs),
                    );
                Ok(BoxTts(Box::new(ElevenLabsTts::new(tts_cfg))))
            }
            "custom-openai" => {
                let Some(base) = cfg.tts_base_url.as_deref() else {
                    return Err("custom-openai TTS requires tts_base_url".to_owned());
                };
                let model = cfg.tts_model.as_deref().unwrap_or(DEFAULT_OPENAI_TTS_MODEL);
                let voice = cfg.tts_voice.as_deref().unwrap_or(DEFAULT_OPENAI_TTS_VOICE);
                let tts_cfg = OpenAiCompatTtsConfig::for_endpoint(base)
                    .with_model(model)
                    .with_voice(voice);
                Ok(BoxTts(Box::new(OpenAiCompatTts::new(tts_cfg))))
            }
            other => Err(format!("unsupported cascaded tts_provider `{other}`")),
        }
    }
}

impl DaemonConversationEngine for SwappableConversationEngine {
    fn reconfigure_backend(
        &mut self,
        backend: VoiceBackend,
        cascaded: &PersistedCascadedConfig,
    ) -> Result<(), String> {
        self.rebuild_active(backend, cascaded)
    }

    fn set_tool_dispatcher(
        &mut self,
        dispatcher: Option<Box<dyn ToolTurnDispatcher>>,
        max_tool_steps: usize,
    ) {
        self.max_tool_steps = max_tool_steps;
        if let Some(engine) = self.active_engine.as_mut() {
            engine.set_tool_dispatcher(dispatcher, max_tool_steps);
        }
    }

    fn set_max_tool_steps(&mut self, max_tool_steps: usize) {
        self.max_tool_steps = max_tool_steps;
        if let Some(engine) = self.active_engine.as_mut() {
            engine.set_max_tool_steps(max_tool_steps);
        }
    }

    fn confirmation_transcriber(&self) -> Option<ConfirmationTranscriber> {
        let active = Arc::clone(&self.active_confirm_stt);
        let fallback_local = self.local_stt.clone();
        Some(Arc::new(move |pcm, cancel| {
            let maybe = active
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            if let Some(transcribe) = maybe {
                transcribe(pcm, cancel)
            } else {
                let mut local = fallback_local.clone();
                local.transcribe(pcm, cancel)
            }
        }))
    }

    fn run_audio_turn(
        &mut self,
        pcm_16khz: &[f32],
        system_prompt: &str,
        cancel: &CancelToken,
        audio_out: &mut dyn AudioSink,
        on_event: &mut dyn FnMut(TurnEvent),
    ) -> Result<TurnOutcome, VoiceError> {
        let Some(engine) = self.active_engine.as_mut() else {
            return Err(VoiceError::Llm(format!(
                "no conversation pipeline active for backend `{}`",
                self.active_backend
            )));
        };
        engine.run_audio_turn(pcm_16khz, system_prompt, cancel, audio_out, on_event)
    }

    fn run_text_turn(
        &mut self,
        text: &str,
        system_prompt: &str,
        cancel: &CancelToken,
        audio_out: &mut dyn AudioSink,
        on_event: &mut dyn FnMut(TurnEvent),
    ) -> Result<TurnOutcome, VoiceError> {
        let Some(engine) = self.active_engine.as_mut() else {
            return Err(VoiceError::Llm(format!(
                "no conversation pipeline active for backend `{}`",
                self.active_backend
            )));
        };
        engine.run_text_turn(text, system_prompt, cancel, audio_out, on_event)
    }

    fn shutdown(&mut self) {
        if let Some(engine) = self.active_engine.as_mut() {
            engine.shutdown();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    use softwake_ipc::VoiceBackend;
    use softwake_voice::{
        CancelToken, MockAudioSink, MockLlm, MockStt, MockTts, ProviderKeyId, set_key,
    };

    use super::{
        LazySharedStt, LazySharedTts, ProviderKeyStoreConfig, SwappableConversationEngine,
        validate_cascaded_credentials,
    };
    use crate::config::PersistedCascadedConfig;
    use crate::worker::{BoxLlm, BoxStt, BoxTts, DaemonConversationEngine};

    fn temp_store(tag: &str) -> (PathBuf, ProviderKeyStoreConfig) {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "softwake-cascaded-unit-{tag}-{}-{n}",
            std::process::id()
        ));
        let store = ProviderKeyStoreConfig::isolated(
            root.join("provider-keys.json"),
            root.join("xai-auth.json"),
        );
        (root, store)
    }

    use std::path::PathBuf;

    #[test]
    fn lazy_local_handles_load_once_and_cloud_llm_never_spawns_local_llama() {
        let (root, store) = temp_store("lazy-handles");
        let stt_loads = Arc::new(AtomicUsize::new(0));
        let tts_loads = Arc::new(AtomicUsize::new(0));
        let llm_builds = Arc::new(AtomicUsize::new(0));

        let stt_loads_c = Arc::clone(&stt_loads);
        let local_stt = LazySharedStt::new(move || {
            stt_loads_c.fetch_add(1, Ordering::AcqRel);
            BoxStt(Box::new(MockStt::with_fixed("hello")))
        });
        let tts_loads_c = Arc::clone(&tts_loads);
        let local_tts = LazySharedTts::new(move || {
            tts_loads_c.fetch_add(1, Ordering::AcqRel);
            BoxTts(Box::new(MockTts::new(1, 160)))
        });
        let llm_builds_c = Arc::clone(&llm_builds);
        let local_llm_factory = Box::new(move |_url: Option<&str>, _model: Option<&str>| {
            llm_builds_c.fetch_add(1, Ordering::AcqRel);
            BoxLlm(Box::new(MockLlm::with_fixed_deltas(["local reply."])))
        });

        // Boot directly into Cascaded Hybrid (xai LLM) -> ZERO local_llm_factory calls!
        let hybrid = PersistedCascadedConfig::default();
        let mut engine = SwappableConversationEngine::new(
            VoiceBackend::Cascaded,
            &hybrid,
            local_stt,
            local_tts,
            local_llm_factory,
            store,
        );
        assert_eq!(
            llm_builds.load(Ordering::Acquire),
            0,
            "cloud LLM in Cascaded must never instantiate local LlamaServerManager"
        );
        assert_eq!(stt_loads.load(Ordering::Acquire), 0);
        assert_eq!(tts_loads.load(Ordering::Acquire), 0);

        // Hot-swap across all cloud LLMs -> STILL zero local_llm_factory calls.
        for llm_provider in ["gemini", "anthropic", "openai", "openrouter", "xai"] {
            let mut cfg = hybrid.clone();
            cfg.llm_provider = llm_provider.to_owned();
            engine
                .reconfigure_backend(VoiceBackend::Cascaded, &cfg)
                .expect("reconfigure cloud llm");
        }
        assert_eq!(llm_builds.load(Ordering::Acquire), 0);

        // Hot-swap to Local and run a turn -> loads STT once, TTS once, local LLM once.
        engine
            .reconfigure_backend(VoiceBackend::Local, &hybrid)
            .expect("reconfigure local");
        assert_eq!(llm_builds.load(Ordering::Acquire), 1);

        let cancel = CancelToken::new();
        let mut sink = MockAudioSink::default();
        let mut events = Vec::new();
        engine
            .run_audio_turn(&[0.1; 160], "System.", &cancel, &mut sink, &mut |ev| {
                events.push(ev);
            })
            .expect("local turn 1");
        assert_eq!(stt_loads.load(Ordering::Acquire), 1);
        assert_eq!(tts_loads.load(Ordering::Acquire), 1);

        // Switch Local -> Cascaded(Cloud Fast) -> XaiS2s -> Local -> run another turn:
        // cached local STT and TTS handles MUST NOT reload!
        let cloud_fast = PersistedCascadedConfig {
            stt_provider: "deepgram".to_owned(),
            llm_provider: "gemini".to_owned(),
            tts_provider: "elevenlabs".to_owned(),
            ..hybrid.clone()
        };
        engine
            .reconfigure_backend(VoiceBackend::Cascaded, &cloud_fast)
            .expect("cloud fast");
        engine
            .reconfigure_backend(VoiceBackend::XaiS2s, &cloud_fast)
            .expect("xai s2s");
        engine
            .reconfigure_backend(VoiceBackend::Local, &hybrid)
            .expect("back to local");

        engine
            .run_audio_turn(&[0.1; 160], "System.", &cancel, &mut sink, &mut |_| {})
            .expect("local turn 2");
        assert_eq!(
            stt_loads.load(Ordering::Acquire),
            1,
            "local STT must be cached across hot-swaps"
        );
        assert_eq!(
            tts_loads.load(Ordering::Acquire),
            1,
            "local TTS must be cached across hot-swaps"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn validate_cascaded_credentials_reports_actionable_stage_and_provider_errors() {
        let (root, store) = temp_store("creds");

        // Hybrid default needs xAI for Think.
        let hybrid = PersistedCascadedConfig::default();
        let err = validate_cascaded_credentials(&hybrid, &store).expect_err("missing xai");
        assert!(err.contains("Think"), "{err}");
        assert!(err.contains("xAI"), "{err}");

        // Cloud Fast missing Deepgram on Listen first.
        let cloud_fast = PersistedCascadedConfig {
            stt_provider: "deepgram".to_owned(),
            llm_provider: "gemini".to_owned(),
            tts_provider: "elevenlabs".to_owned(),
            ..hybrid.clone()
        };
        let listen_err =
            validate_cascaded_credentials(&cloud_fast, &store).expect_err("missing deepgram");
        assert!(listen_err.contains("Listen"), "{listen_err}");
        assert!(listen_err.contains("Deepgram"), "{listen_err}");

        // Save Deepgram -> now Think fails naming Gemini.
        set_key(&store.keys_path, ProviderKeyId::Deepgram, "dg-key-1").expect("set dg");
        let think_err =
            validate_cascaded_credentials(&cloud_fast, &store).expect_err("missing gemini");
        assert!(think_err.contains("Think"), "{think_err}");
        assert!(think_err.contains("Gemini"), "{think_err}");

        // Save Gemini -> now Speak fails naming ElevenLabs.
        set_key(&store.keys_path, ProviderKeyId::Gemini, "gem-key-1").expect("set gem");
        let speak_err =
            validate_cascaded_credentials(&cloud_fast, &store).expect_err("missing elevenlabs");
        assert!(speak_err.contains("Speak"), "{speak_err}");
        assert!(speak_err.contains("ElevenLabs"), "{speak_err}");

        // Save ElevenLabs -> all three stages pass!
        set_key(&store.keys_path, ProviderKeyId::ElevenLabs, "el-key-1").expect("set el");
        validate_cascaded_credentials(&cloud_fast, &store).expect("all keys configured");

        // Groq STT + Gemini TTS: Groq fails until GROQ_API_KEY is configured; Gemini reuses shared key!
        let groq_gemini = PersistedCascadedConfig {
            stt_provider: "groq".to_owned(),
            llm_provider: "gemini".to_owned(),
            tts_provider: "gemini".to_owned(),
            ..hybrid.clone()
        };
        let groq_err =
            validate_cascaded_credentials(&groq_gemini, &store).expect_err("missing groq");
        assert!(groq_err.contains("Listen"), "{groq_err}");
        assert!(groq_err.contains("Groq"), "{groq_err}");
        set_key(&store.keys_path, ProviderKeyId::Groq, "gsk-key-1").expect("set groq");
        validate_cascaded_credentials(&groq_gemini, &store)
            .expect("groq + shared gemini key passes");

        // Gemini STT + Gemini LLM + Gemini TTS all reuse single Gemini key.
        let all_gemini = PersistedCascadedConfig {
            stt_provider: "gemini".to_owned(),
            llm_provider: "gemini".to_owned(),
            tts_provider: "gemini".to_owned(),
            ..hybrid.clone()
        };
        validate_cascaded_credentials(&all_gemini, &store).expect("all-gemini passes");

        // All-local cascaded + custom-openai require zero cloud keys.
        let all_local = PersistedCascadedConfig {
            stt_provider: "local-moonshine".to_owned(),
            llm_provider: "local-llama".to_owned(),
            tts_provider: "local-kokoro".to_owned(),
            ..hybrid
        };
        validate_cascaded_credentials(&all_local, &store).expect("all local passes");

        let _ = fs::remove_dir_all(&root);
    }
}
