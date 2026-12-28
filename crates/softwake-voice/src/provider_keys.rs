//! Atomic `0600` local API key store (`provider-keys.json`) and credential
//! resolution helpers for cloud LLM, STT, TTS, and Vision providers.
//!
//! Stores keys in `<state_dir>/softwake/provider-keys.json`:
//! - Unix: `$XDG_STATE_HOME/softwake/provider-keys.json` (fallback `$HOME/.local/state/softwake/provider-keys.json`)
//! - Windows: `%LOCALAPPDATA%\softwake\provider-keys.json`
//!
//! Security invariants:
//! - Parent directory is created with mode `0700` on Unix.
//! - Temporary files are created in the same directory with `create_new(true)` and
//!   mode `0600` BEFORE any secret bytes are written (never chmod-after-write), synced
//!   with `sync_all()`, and atomically renamed into place.
//! - Symlink destination targets are explicitly rejected before writing.
//! - [`ProviderKeyStatus`] and all `Debug` / error outputs NEVER expose raw keys,
//!   prefixes, suffixes, or masked key fragments.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};

use crate::llm::BearerResolver;
use crate::traits::VoiceError;
use crate::xai_oauth::{UreqXaiTransport, XaiTransport, now_unix_ms, resolve_valid_bearer};
use crate::xai_secrets::{load_xai_tokens, softwake_state_dir, xai_auth_path};

/// Injectable environment variable lookup hook for [`bearer_resolver_with_hooks`].
pub type EnvLookup = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Default filename storing cloud provider API keys under Softwake's state directory.
pub const PROVIDER_KEYS_FILENAME: &str = "provider-keys.json";

/// Environment variable storing the `OpenAI` API key.
pub const OPENAI_API_KEY_ENV: &str = "OPENAI_API_KEY";

/// Environment variable storing the Anthropic API key.
pub const ANTHROPIC_API_KEY_ENV: &str = "ANTHROPIC_API_KEY";

/// Environment variable storing the Google Gemini API key.
pub const GEMINI_API_KEY_ENV: &str = "GEMINI_API_KEY";

/// Environment variable storing the `OpenRouter` API key.
pub const OPENROUTER_API_KEY_ENV: &str = "OPENROUTER_API_KEY";

/// Environment variable storing the xAI API key.
pub const XAI_API_KEY_ENV: &str = "XAI_API_KEY";

/// Environment variable storing the Groq API key.
pub const GROQ_API_KEY_ENV: &str = "GROQ_API_KEY";

/// Environment variable storing the Deepgram API key.
pub const DEEPGRAM_API_KEY_ENV: &str = "DEEPGRAM_API_KEY";

/// Environment variable storing the `ElevenLabs` API key.
pub const ELEVENLABS_API_KEY_ENV: &str = "ELEVENLABS_API_KEY";

/// Cloud provider identifiers supported by `provider-keys.json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ProviderKeyId {
    /// `OpenAI` (`"openai"`, `OPENAI_API_KEY`).
    #[serde(rename = "openai")]
    OpenAi,
    /// Anthropic (`"anthropic"`, `ANTHROPIC_API_KEY`).
    Anthropic,
    /// Google Gemini (`"gemini"`, `GEMINI_API_KEY`).
    Gemini,
    /// `OpenRouter` (`"openrouter"`, `OPENROUTER_API_KEY`).
    #[serde(rename = "openrouter")]
    OpenRouter,
    /// xAI (`"xai"`, `XAI_API_KEY`).
    Xai,
    /// Groq (`"groq"`, `GROQ_API_KEY`).
    Groq,
    /// Deepgram (`"deepgram"`, `DEEPGRAM_API_KEY`).
    Deepgram,
    /// `ElevenLabs` (`"elevenlabs"`, `ELEVENLABS_API_KEY`).
    #[serde(rename = "elevenlabs")]
    ElevenLabs,
}

impl ProviderKeyId {
    /// All supported cloud providers in canonical display order.
    pub const ALL: &'static [Self] = &[
        Self::OpenAi,
        Self::Anthropic,
        Self::Gemini,
        Self::OpenRouter,
        Self::Xai,
        Self::Groq,
        Self::Deepgram,
        Self::ElevenLabs,
    ];

    /// Canonical wire/storage identifier for this provider.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::Anthropic => "anthropic",
            Self::Gemini => "gemini",
            Self::OpenRouter => "openrouter",
            Self::Xai => "xai",
            Self::Groq => "groq",
            Self::Deepgram => "deepgram",
            Self::ElevenLabs => "elevenlabs",
        }
    }

    /// Standard environment variable name checked as a fallback for this provider.
    #[must_use]
    pub const fn env_var(self) -> &'static str {
        match self {
            Self::OpenAi => OPENAI_API_KEY_ENV,
            Self::Anthropic => ANTHROPIC_API_KEY_ENV,
            Self::Gemini => GEMINI_API_KEY_ENV,
            Self::OpenRouter => OPENROUTER_API_KEY_ENV,
            Self::Xai => XAI_API_KEY_ENV,
            Self::Groq => GROQ_API_KEY_ENV,
            Self::Deepgram => DEEPGRAM_API_KEY_ENV,
            Self::ElevenLabs => ELEVENLABS_API_KEY_ENV,
        }
    }

    /// Read this provider's environment variable from the current process if set and non-empty.
    #[must_use]
    pub fn env_value(self) -> Option<String> {
        system_env_lookup(self.env_var())
    }
}

impl fmt::Display for ProviderKeyId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for ProviderKeyId {
    type Err = VoiceError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "openai" => Ok(Self::OpenAi),
            "anthropic" => Ok(Self::Anthropic),
            "gemini" => Ok(Self::Gemini),
            "openrouter" => Ok(Self::OpenRouter),
            "xai" => Ok(Self::Xai),
            "groq" => Ok(Self::Groq),
            "deepgram" => Ok(Self::Deepgram),
            "elevenlabs" => Ok(Self::ElevenLabs),
            other => Err(VoiceError::InvalidInput(format!(
                "unknown provider key id `{other}` (expected one of: openai, anthropic, gemini, openrouter, xai, groq, deepgram, elevenlabs)"
            ))),
        }
    }
}

/// Source from which a provider's active credential is resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderKeySource {
    /// Device-code OAuth token from `xai-auth.json` (xAI only).
    #[serde(rename = "oauth")]
    OAuth,
    /// Saved API key in `provider-keys.json`.
    File,
    /// Process environment variable (e.g. `OPENAI_API_KEY`).
    Env,
    /// No credential configured.
    None,
}

/// Read-only status DTO for one provider's credential configuration.
///
/// Strictly omits secret values, prefixes, suffixes, and masked fragments.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderKeyStatus {
    /// Provider identifier.
    pub provider: ProviderKeyId,
    /// Whether any credential source is configured for this provider.
    pub configured: bool,
    /// Winning credential source (or [`ProviderKeySource::None`] if unconfigured).
    pub source: ProviderKeySource,
}

impl ProviderKeyStatus {
    /// Construct a status entry for `provider` from `source`.
    #[must_use]
    pub const fn from_source(provider: ProviderKeyId, source: ProviderKeySource) -> Self {
        Self {
            provider,
            configured: !matches!(source, ProviderKeySource::None),
            source,
        }
    }
}

/// Internal serialized representation of `provider-keys.json` with redacted `Debug`.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
struct ProviderKeyMap {
    keys: BTreeMap<ProviderKeyId, String>,
}

impl fmt::Debug for ProviderKeyMap {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut map = formatter.debug_map();
        for provider in self.keys.keys() {
            map.entry(provider, &"<redacted>");
        }
        map.finish()
    }
}

/// Default path to `provider-keys.json` inside [`softwake_state_dir`].
#[must_use]
pub fn provider_keys_path() -> PathBuf {
    softwake_state_dir().join(PROVIDER_KEYS_FILENAME)
}

/// Read an environment variable from the current process, trimming whitespace and
/// returning `None` when unset or blank.
#[must_use]
pub fn system_env_lookup(var_name: &str) -> Option<String> {
    std::env::var(var_name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// Validate and trim a raw API key prior to persistence.
///
/// Rejects empty keys and any ASCII/Unicode control characters (including `\r`, `\n`,
/// `\0`, and `\t`) without echoing the raw secret in error messages.
///
/// # Errors
///
/// Returns [`VoiceError::InvalidInput`] if the key is empty or contains control characters.
pub fn validate_api_key(raw_key: &str) -> Result<String, VoiceError> {
    let trimmed = raw_key.trim();
    if trimmed.is_empty() {
        return Err(VoiceError::InvalidInput(
            "provider API key cannot be empty".to_owned(),
        ));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(VoiceError::InvalidInput(
            "provider API key cannot contain control characters, CR, or LF".to_owned(),
        ));
    }
    Ok(trimmed.to_owned())
}

fn reject_if_symlink(path: &Path) -> Result<(), VoiceError> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(VoiceError::InvalidInput(format!(
            "refusing to write provider keys through symlink at {}",
            path.display()
        ))),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(VoiceError::Io(err)),
    }
}

fn load_key_map(path: &Path) -> Result<ProviderKeyMap, VoiceError> {
    match fs::read_to_string(path) {
        Ok(raw) => {
            let parsed: ProviderKeyMap = serde_json::from_str(&raw)?;
            Ok(parsed)
        }
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(ProviderKeyMap::default()),
        Err(err) => Err(VoiceError::Io(err)),
    }
}

/// Process-wide mutex serializing in-process read-modify-write mutations on `provider-keys.json`.
static KEY_STORE_PROCESS_MUTEX: Mutex<()> = Mutex::new(());

/// Maximum wall-clock duration spent waiting to acquire the exclusive `.lock` file.
const LOCK_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(5);

/// Initial retry backoff while waiting on a contended `.lock` file.
const INITIAL_LOCK_BACKOFF: Duration = Duration::from_millis(5);

/// Maximum retry backoff while waiting on a contended `.lock` file.
const MAX_LOCK_BACKOFF: Duration = Duration::from_millis(25);

/// Age threshold after which an abandoned `.lock` file is treated as stale and reclaimed.
const STALE_LOCK_AGE: Duration = Duration::from_secs(30);

fn lock_path_for(path: &Path) -> PathBuf {
    let mut name = path.file_name().map_or_else(
        || std::ffi::OsString::from(PROVIDER_KEYS_FILENAME),
        ToOwned::to_owned,
    );
    name.push(".lock");
    path.with_file_name(name)
}

/// RAII exclusive cross-process lock guard backed by `<path>.lock` created with `create_new(true)`.
struct ProviderKeysLockGuard {
    lock_path: PathBuf,
}

impl ProviderKeysLockGuard {
    fn acquire(path: &Path) -> Result<Self, VoiceError> {
        ensure_private_parent_dir(path)?;
        let lock_path = lock_path_for(path);
        let deadline = Instant::now() + LOCK_ACQUIRE_TIMEOUT;
        let mut backoff = INITIAL_LOCK_BACKOFF;

        loop {
            reject_if_symlink(&lock_path)?;
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            match opts.open(&lock_path) {
                Ok(mut file) => {
                    let _ = writeln!(file, "pid={}", std::process::id());
                    let _ = file.flush();
                    return Ok(Self { lock_path });
                }
                Err(err) if err.kind() == ErrorKind::AlreadyExists => {
                    reject_if_symlink(&lock_path)?;
                    if let Ok(meta) = fs::symlink_metadata(&lock_path) {
                        if let Ok(modified) = meta.modified() {
                            if SystemTime::now()
                                .duration_since(modified)
                                .is_ok_and(|age| age >= STALE_LOCK_AGE)
                            {
                                let _ = fs::remove_file(&lock_path);
                                continue;
                            }
                        }
                    }
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(VoiceError::Io(io::Error::new(
                            ErrorKind::TimedOut,
                            format!(
                                "timed out waiting for provider keys lock at {}",
                                lock_path.display()
                            ),
                        )));
                    }
                    thread::sleep(backoff.min(remaining));
                    backoff = backoff.saturating_mul(2).min(MAX_LOCK_BACKOFF);
                }
                Err(err) => return Err(VoiceError::Io(err)),
            }
        }
    }
}

impl Drop for ProviderKeysLockGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.lock_path);
    }
}

fn ensure_private_parent_dir(path: &Path) -> Result<(), VoiceError> {
    let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return Ok(());
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        if !parent.exists() {
            let mut builder = fs::DirBuilder::new();
            builder.recursive(true).mode(0o700);
            builder.create(parent)?;
        }
        // Always enforce 0700 on the state directory, including pre-existing permissive dirs.
        fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(parent)?;
    }
    Ok(())
}

fn unique_temp_path(path: &Path) -> PathBuf {
    static NEXT_NONCE: AtomicU64 = AtomicU64::new(1);
    let nonce = NEXT_NONCE.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let mut name = path.file_name().map_or_else(
        || std::ffi::OsString::from(PROVIDER_KEYS_FILENAME),
        ToOwned::to_owned,
    );
    name.push(format!(".{pid}.{nonce}.tmp"));
    path.with_file_name(name)
}

fn save_key_map_atomic(path: &Path, map: &ProviderKeyMap) -> Result<(), VoiceError> {
    reject_if_symlink(path)?;
    ensure_private_parent_dir(path)?;

    let encoded = serde_json::to_vec_pretty(map)?;
    let tmp_path = unique_temp_path(path);

    let write_res = (|| -> Result<(), std::io::Error> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp_path)?;
        file.write_all(&encoded)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(VoiceError::Io(err));
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(VoiceError::Io(err));
    }
    Ok(())
}

/// Validate, trim, and atomically store `raw_key` for `provider` in `path` (`0600` on Unix).
///
/// Leaves all other providers stored in `path` intact and returns a read-only
/// [`ProviderKeyStatus`] without any secret material.
///
/// # Errors
///
/// Returns [`VoiceError::InvalidInput`] if `raw_key` is empty, contains control/CR/LF
/// characters, or `path` is a symlink; or [`VoiceError::Io`] / [`VoiceError::Json`] on
/// persistence failure.
pub fn set_key(
    path: &Path,
    provider: ProviderKeyId,
    raw_key: &str,
) -> Result<ProviderKeyStatus, VoiceError> {
    let cleaned = validate_api_key(raw_key)?;
    let _proc_guard = KEY_STORE_PROCESS_MUTEX
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    reject_if_symlink(path)?;
    let _file_lock = ProviderKeysLockGuard::acquire(path)?;
    reject_if_symlink(path)?;
    let mut map = load_key_map(path)?;
    map.keys.insert(provider, cleaned);
    save_key_map_atomic(path, &map)?;
    Ok(ProviderKeyStatus::from_source(
        provider,
        ProviderKeySource::File,
    ))
}

/// Remove only `provider`'s saved entry from `path`, preserving all other providers.
///
/// Returns `Ok(true)` if an entry was removed, or `Ok(false)` if `path` or `provider`
/// was absent. Removes `path` cleanly when the last saved provider key is deleted.
///
/// # Errors
///
/// Returns [`VoiceError::InvalidInput`] if `path` is a symlink, or [`VoiceError::Io`] /
/// [`VoiceError::Json`] on filesystem or parse failure.
pub fn remove_key(path: &Path, provider: ProviderKeyId) -> Result<bool, VoiceError> {
    let _proc_guard = KEY_STORE_PROCESS_MUTEX
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    reject_if_symlink(path)?;
    let parent_exists = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .is_none_or(Path::exists);
    if !parent_exists && !path.exists() {
        return Ok(false);
    }
    let _file_lock = ProviderKeysLockGuard::acquire(path)?;
    reject_if_symlink(path)?;
    let mut map = load_key_map(path)?;
    if map.keys.remove(&provider).is_none() {
        return Ok(false);
    }
    if map.keys.is_empty() {
        reject_if_symlink(path)?;
        match fs::remove_file(path) {
            Ok(()) => {}
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(VoiceError::Io(err)),
        }
    } else {
        save_key_map_atomic(path, &map)?;
    }
    Ok(true)
}

/// Load a single provider's saved key directly from `path` (without checking env vars).
///
/// # Errors
///
/// Returns [`VoiceError::Io`] on unreadable files or [`VoiceError::Json`] on malformed JSON.
pub fn load_saved_key(path: &Path, provider: ProviderKeyId) -> Result<Option<String>, VoiceError> {
    let map = load_key_map(path)?;
    Ok(map
        .keys
        .get(&provider)
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty()))
}

/// Resolve a provider's API key from `provider-keys.json` (`File`) falling back to
/// `env_lookup(provider.env_var())` (`Env`).
///
/// For xAI with OAuth token precedence (`xai-auth.json` -> `provider-keys.json` -> `XAI_API_KEY`),
/// use [`resolve_xai_key`].
///
/// # Errors
///
/// Returns [`VoiceError::Io`] or [`VoiceError::Json`] if `path` exists but cannot be parsed.
pub fn resolve_key<F>(
    path: &Path,
    provider: ProviderKeyId,
    env_lookup: F,
) -> Result<Option<(String, ProviderKeySource)>, VoiceError>
where
    F: Fn(&str) -> Option<String>,
{
    if let Some(saved) = load_saved_key(path, provider)? {
        return Ok(Some((saved, ProviderKeySource::File)));
    }
    if let Some(env_val) = env_lookup(provider.env_var())
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
    {
        return Ok(Some((env_val, ProviderKeySource::Env)));
    }
    Ok(None)
}

/// Resolve an xAI credential with strict precedence:
/// 1. `xai-auth.json` OAuth token via [`resolve_valid_bearer`] (auto-refreshing if expiring)
/// 2. `provider-keys.json` saved [`ProviderKeyId::Xai`] key (`File`)
/// 3. `env_api_key` (`XAI_API_KEY`, `Env`)
/// 4. `None`
///
/// # Errors
///
/// Returns [`VoiceError::Auth`] if an expiring OAuth token fails to refresh, or
/// [`VoiceError::Io`] / [`VoiceError::Json`] on unreadable credential files.
pub fn resolve_xai_key<T: XaiTransport + ?Sized>(
    transport: &T,
    xai_auth_file: &Path,
    keys_path: &Path,
    env_api_key: Option<&str>,
    now_ms: u64,
) -> Result<Option<(String, ProviderKeySource)>, VoiceError> {
    match load_xai_tokens(xai_auth_file) {
        Ok(Some(tokens)) if !tokens.access_token.trim().is_empty() => {
            let bearer = resolve_valid_bearer(transport, xai_auth_file, None, now_ms)?;
            return Ok(Some((bearer, ProviderKeySource::OAuth)));
        }
        Ok(_) => {}
        Err(err) => {
            tracing::warn!(
                path = %xai_auth_file.display(),
                error = %err,
                "failed to load xai-auth.json; falling back to provider-keys.json and XAI_API_KEY"
            );
        }
    }

    if let Some(saved) = load_saved_key(keys_path, ProviderKeyId::Xai)? {
        return Ok(Some((saved, ProviderKeySource::File)));
    }

    if let Some(env_val) = env_api_key.map(str::trim).filter(|value| !value.is_empty()) {
        return Ok(Some((env_val.to_owned(), ProviderKeySource::Env)));
    }

    Ok(None)
}

/// Inspect a single provider's read-only credential status without any network calls.
#[must_use]
pub fn provider_key_status<F>(
    keys_path: &Path,
    xai_auth_file: &Path,
    provider: ProviderKeyId,
    env_lookup: F,
) -> ProviderKeyStatus
where
    F: Fn(&str) -> Option<String>,
{
    if provider == ProviderKeyId::Xai {
        if let Ok(Some(tokens)) = load_xai_tokens(xai_auth_file) {
            if !tokens.access_token.trim().is_empty() {
                return ProviderKeyStatus::from_source(provider, ProviderKeySource::OAuth);
            }
        }
    }

    if let Ok(Some(_)) = load_saved_key(keys_path, provider) {
        return ProviderKeyStatus::from_source(provider, ProviderKeySource::File);
    }

    if env_lookup(provider.env_var())
        .as_deref()
        .map(str::trim)
        .is_some_and(|value| !value.is_empty())
    {
        return ProviderKeyStatus::from_source(provider, ProviderKeySource::Env);
    }

    ProviderKeyStatus::from_source(provider, ProviderKeySource::None)
}

/// Inspect read-only credential status for all 8 supported providers without network calls.
#[must_use]
pub fn all_provider_key_statuses<F>(
    keys_path: &Path,
    xai_auth_file: &Path,
    env_lookup: F,
) -> Vec<ProviderKeyStatus>
where
    F: Fn(&str) -> Option<String>,
{
    ProviderKeyId::ALL
        .iter()
        .copied()
        .map(|provider| provider_key_status(keys_path, xai_auth_file, provider, &env_lookup))
        .collect()
}

/// Inspect read-only credential status for all 8 providers using default state paths and process env.
#[must_use]
pub fn current_provider_key_statuses() -> Vec<ProviderKeyStatus> {
    let keys = provider_keys_path();
    let xai_auth = xai_auth_path();
    all_provider_key_statuses(&keys, &xai_auth, system_env_lookup)
}

/// Build a dynamic [`BearerResolver`] for `provider` using default state paths and process env.
///
/// Re-reads `provider-keys.json` (and `xai-auth.json` with automatic OAuth refresh for xAI)
/// on each request so key updates take effect immediately without restarting the daemon.
#[must_use]
pub fn default_bearer_resolver(provider: ProviderKeyId) -> BearerResolver {
    bearer_resolver_for_provider(provider, provider_keys_path(), Some(xai_auth_path()))
}

/// Build a dynamic [`BearerResolver`] for `provider` targeting explicit `keys_path` and
/// optional `xai_auth_file`, falling back to the current process environment.
#[must_use]
pub fn bearer_resolver_for_provider(
    provider: ProviderKeyId,
    keys_path: PathBuf,
    xai_auth_file: Option<PathBuf>,
) -> BearerResolver {
    bearer_resolver_with_hooks(
        provider,
        keys_path,
        xai_auth_file.unwrap_or_else(xai_auth_path),
        Arc::new(UreqXaiTransport::new()),
        Arc::new(system_env_lookup),
    )
}

/// Build a dynamic [`BearerResolver`] with injectable xAI OAuth transport and environment
/// lookup (ideal for deterministic offline tests).
#[must_use]
pub fn bearer_resolver_with_hooks(
    provider: ProviderKeyId,
    keys_path: PathBuf,
    xai_auth_file: PathBuf,
    xai_transport: Arc<dyn XaiTransport + Send + Sync>,
    env_lookup: EnvLookup,
) -> BearerResolver {
    Arc::new(move || match provider {
        ProviderKeyId::Xai => {
            let env_key = env_lookup(ProviderKeyId::Xai.env_var());
            Ok(resolve_xai_key(
                xai_transport.as_ref(),
                &xai_auth_file,
                &keys_path,
                env_key.as_deref(),
                now_unix_ms(),
            )?
            .map(|(key, _source)| key))
        }
        other => {
            Ok(resolve_key(&keys_path, other, |var| env_lookup(var))?.map(|(key, _source)| key))
        }
    })
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, VecDeque};
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    use serde_json::json;

    use super::{
        ProviderKeyId, ProviderKeyMap, ProviderKeySource, ProviderKeyStatus,
        all_provider_key_statuses, bearer_resolver_with_hooks, load_key_map, provider_key_status,
        remove_key, resolve_key, resolve_xai_key, set_key, validate_api_key,
    };
    use crate::traits::VoiceError;
    use crate::xai_oauth::{XaiHttpResponse, XaiTransport, now_unix_ms};
    use crate::xai_secrets::{OAuthTokenSet, save_xai_tokens};

    fn temp_state_paths(tag: &str) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "softwake-provider-keys-{tag}-{}-{n}",
            std::process::id()
        ));
        let state_dir = root.join("nested").join("softwake");
        let keys_path = state_dir.join("provider-keys.json");
        let xai_auth = state_dir.join("xai-auth.json");
        (root, keys_path, xai_auth)
    }

    struct MockOAuthTransport {
        responses: Mutex<VecDeque<XaiHttpResponse>>,
    }

    impl XaiTransport for MockOAuthTransport {
        fn post_form(&self, _url: &str, _form_body: &str) -> Result<XaiHttpResponse, VoiceError> {
            self.responses
                .lock()
                .expect("lock")
                .pop_front()
                .ok_or_else(|| VoiceError::Auth("no mock oauth response".to_owned()))
        }
    }

    #[test]
    fn provider_id_wire_names_env_vars_and_serde_match_spec() {
        let expected = [
            (ProviderKeyId::OpenAi, "openai", "OPENAI_API_KEY"),
            (ProviderKeyId::Anthropic, "anthropic", "ANTHROPIC_API_KEY"),
            (ProviderKeyId::Gemini, "gemini", "GEMINI_API_KEY"),
            (
                ProviderKeyId::OpenRouter,
                "openrouter",
                "OPENROUTER_API_KEY",
            ),
            (ProviderKeyId::Xai, "xai", "XAI_API_KEY"),
            (ProviderKeyId::Groq, "groq", "GROQ_API_KEY"),
            (ProviderKeyId::Deepgram, "deepgram", "DEEPGRAM_API_KEY"),
            (
                ProviderKeyId::ElevenLabs,
                "elevenlabs",
                "ELEVENLABS_API_KEY",
            ),
        ];
        assert_eq!(ProviderKeyId::ALL.len(), 8);
        for (id, wire, env) in expected {
            assert_eq!(id.as_str(), wire);
            assert_eq!(id.env_var(), env);
            assert_eq!(
                serde_json::to_string(&id).expect("ser"),
                format!("\"{wire}\"")
            );
            assert_eq!(
                serde_json::from_str::<ProviderKeyId>(&format!("\"{wire}\"")).expect("de"),
                id
            );
            assert_eq!(wire.parse::<ProviderKeyId>().expect("parse"), id);
        }

        for (src, wire) in [
            (ProviderKeySource::OAuth, "\"oauth\""),
            (ProviderKeySource::File, "\"file\""),
            (ProviderKeySource::Env, "\"env\""),
            (ProviderKeySource::None, "\"none\""),
        ] {
            assert_eq!(serde_json::to_string(&src).expect("ser src"), wire);
            assert_eq!(
                serde_json::from_str::<ProviderKeySource>(wire).expect("de src"),
                src
            );
        }
    }

    #[test]
    fn set_replace_remove_all_eight_providers_and_verify_unix_permissions() {
        let (root, keys_path, xai_auth) = temp_state_paths("all-eight");

        for provider in ProviderKeyId::ALL {
            let raw = format!("  sk-secret-{}-v1  ", provider.as_str());
            let status = set_key(&keys_path, *provider, &raw).expect("set key");
            assert_eq!(
                status,
                ProviderKeyStatus {
                    provider: *provider,
                    configured: true,
                    source: ProviderKeySource::File,
                }
            );
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file_mode = fs::metadata(&keys_path)
                .expect("file meta")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(file_mode, 0o600, "provider-keys.json must be mode 0600");
            let dir_mode = fs::metadata(keys_path.parent().expect("parent"))
                .expect("dir meta")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dir_mode, 0o700, "state dir must be mode 0700");
        }

        // Replace one key and verify trimmed value is stored without clobbering others.
        set_key(&keys_path, ProviderKeyId::Deepgram, "dg-replaced-key").expect("replace");
        assert_eq!(
            resolve_key(&keys_path, ProviderKeyId::Deepgram, |_| None).expect("resolve"),
            Some(("dg-replaced-key".to_owned(), ProviderKeySource::File))
        );
        assert_eq!(
            resolve_key(&keys_path, ProviderKeyId::OpenAi, |_| None).expect("resolve"),
            Some(("sk-secret-openai-v1".to_owned(), ProviderKeySource::File))
        );

        // Remove one provider; all other 6 remain intact.
        assert!(remove_key(&keys_path, ProviderKeyId::OpenRouter).expect("remove openrouter"));
        assert!(!remove_key(&keys_path, ProviderKeyId::OpenRouter).expect("remove again"));
        assert_eq!(
            resolve_key(&keys_path, ProviderKeyId::OpenRouter, |_| None).expect("missing"),
            None
        );
        assert_eq!(
            resolve_key(&keys_path, ProviderKeyId::ElevenLabs, |_| None).expect("intact"),
            Some((
                "sk-secret-elevenlabs-v1".to_owned(),
                ProviderKeySource::File
            ))
        );

        let statuses = all_provider_key_statuses(&keys_path, &xai_auth, |_| None);
        assert_eq!(statuses.len(), 8);
        for st in statuses {
            if st.provider == ProviderKeyId::OpenRouter {
                assert!(!st.configured);
                assert_eq!(st.source, ProviderKeySource::None);
            } else {
                assert!(st.configured);
                assert_eq!(st.source, ProviderKeySource::File);
            }
        }

        // Removing the remaining 6 deletes the file cleanly.
        for provider in ProviderKeyId::ALL {
            if *provider != ProviderKeyId::OpenRouter {
                assert!(remove_key(&keys_path, *provider).expect("remove remaining"));
            }
        }
        assert!(!keys_path.exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn precedence_xai_oauth_over_file_over_env_and_non_xai_file_over_env_over_none() {
        let (root, keys_path, xai_auth) = temp_state_paths("precedence");
        let transport = MockOAuthTransport {
            responses: Mutex::new(VecDeque::new()),
        };

        let env_map: HashMap<&str, String> = HashMap::from([
            ("XAI_API_KEY", "xai-env-secret".to_owned()),
            ("GEMINI_API_KEY", "gemini-env-secret".to_owned()),
        ]);
        let env_fn = |var: &str| env_map.get(var).cloned();

        // 1. Neither file nor OAuth -> falls back to env.
        assert_eq!(
            resolve_xai_key(
                &transport,
                &xai_auth,
                &keys_path,
                Some("xai-env-secret"),
                now_unix_ms()
            )
            .expect("xai env"),
            Some(("xai-env-secret".to_owned(), ProviderKeySource::Env))
        );
        assert_eq!(
            provider_key_status(&keys_path, &xai_auth, ProviderKeyId::Xai, env_fn),
            ProviderKeyStatus::from_source(ProviderKeyId::Xai, ProviderKeySource::Env)
        );
        assert_eq!(
            resolve_key(&keys_path, ProviderKeyId::Gemini, env_fn).expect("gemini env"),
            Some(("gemini-env-secret".to_owned(), ProviderKeySource::Env))
        );
        assert_eq!(
            resolve_key(&keys_path, ProviderKeyId::Anthropic, env_fn).expect("anthropic none"),
            None
        );
        assert_eq!(
            provider_key_status(&keys_path, &xai_auth, ProviderKeyId::Anthropic, env_fn),
            ProviderKeyStatus::from_source(ProviderKeyId::Anthropic, ProviderKeySource::None)
        );

        // 2. Save keys in provider-keys.json -> file overrides env.
        set_key(&keys_path, ProviderKeyId::Xai, "xai-file-secret").expect("set xai");
        set_key(&keys_path, ProviderKeyId::Gemini, "gemini-file-secret").expect("set gemini");

        assert_eq!(
            resolve_xai_key(
                &transport,
                &xai_auth,
                &keys_path,
                Some("xai-env-secret"),
                now_unix_ms()
            )
            .expect("xai file"),
            Some(("xai-file-secret".to_owned(), ProviderKeySource::File))
        );
        assert_eq!(
            provider_key_status(&keys_path, &xai_auth, ProviderKeyId::Xai, env_fn),
            ProviderKeyStatus::from_source(ProviderKeyId::Xai, ProviderKeySource::File)
        );
        assert_eq!(
            resolve_key(&keys_path, ProviderKeyId::Gemini, env_fn).expect("gemini file"),
            Some(("gemini-file-secret".to_owned(), ProviderKeySource::File))
        );

        // 3. Save xai-auth.json OAuth -> OAuth overrides provider-keys.json and env.
        save_xai_tokens(
            &xai_auth,
            &OAuthTokenSet {
                access_token: "xai-oauth-access".to_owned(),
                refresh_token: "xai-oauth-refresh".to_owned(),
                expires_at_ms: now_unix_ms().saturating_add(3_600_000),
                token_type: "Bearer".to_owned(),
            },
        )
        .expect("save oauth");

        assert_eq!(
            resolve_xai_key(
                &transport,
                &xai_auth,
                &keys_path,
                Some("xai-env-secret"),
                now_unix_ms()
            )
            .expect("xai oauth"),
            Some(("xai-oauth-access".to_owned(), ProviderKeySource::OAuth))
        );
        assert_eq!(
            provider_key_status(&keys_path, &xai_auth, ProviderKeyId::Xai, env_fn),
            ProviderKeyStatus::from_source(ProviderKeyId::Xai, ProviderKeySource::OAuth)
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_empty_and_control_char_keys_without_leaking_secrets() {
        let (root, keys_path, _) = temp_state_paths("invalid-keys");
        for bad in [
            "",
            "   \t\n  ",
            "sk-bad\r\nX-Injected: 1",
            "sk-bad\nnewline",
            "sk-bad\rcarriage",
            "sk-bad\0nul",
            "sk-bad\ttab",
        ] {
            let err = validate_api_key(bad).expect_err("must reject invalid key");
            let msg = err.to_string();
            assert!(!msg.contains("sk-bad"), "error leaked secret: {msg}");
            assert!(set_key(&keys_path, ProviderKeyId::OpenAi, bad).is_err());
        }
        assert!(!keys_path.exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn debug_and_status_dtos_never_expose_secret_values() {
        let (root, keys_path, xai_auth) = temp_state_paths("redaction");
        let secret = "sk-ultra-secret-value-99887766";
        let status = set_key(&keys_path, ProviderKeyId::OpenAi, secret).expect("set key");
        let map: ProviderKeyMap = load_key_map(&keys_path).expect("load map");

        let map_debug = format!("{map:?}");
        assert!(!map_debug.contains(secret));
        assert!(!map_debug.contains("sk-ultra"));
        assert!(!map_debug.contains("99887766"));
        assert!(map_debug.contains("<redacted>"));

        let status_debug = format!("{status:?}");
        let status_json = serde_json::to_string(&status).expect("status json");
        for rendered in [&status_debug, &status_json] {
            assert!(!rendered.contains(secret));
            assert!(!rendered.contains("sk-ultra"));
            assert!(!rendered.contains("99887766"));
        }

        let statuses = all_provider_key_statuses(&keys_path, &xai_auth, |_| None);
        let all_json = serde_json::to_string(&statuses).expect("all json");
        assert!(!all_json.contains(secret));
        assert!(!all_json.contains("sk-ultra"));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn bearer_resolver_auto_refreshes_xai_oauth_and_picks_up_live_key_updates() {
        let (root, keys_path, xai_auth) = temp_state_paths("resolver");

        // Expired xAI OAuth token gets refreshed transparently.
        save_xai_tokens(
            &xai_auth,
            &OAuthTokenSet {
                access_token: "stale-access".to_owned(),
                refresh_token: "good-refresh".to_owned(),
                expires_at_ms: 1,
                token_type: "Bearer".to_owned(),
            },
        )
        .expect("save expired oauth");

        let oauth_transport = Arc::new(MockOAuthTransport {
            responses: Mutex::new(VecDeque::from([XaiHttpResponse {
                status: 200,
                body: json!({
                    "access_token": "fresh-oauth-bearer",
                    "expires_in": 3600
                })
                .to_string(),
            }])),
        });

        let xai_resolver = bearer_resolver_with_hooks(
            ProviderKeyId::Xai,
            keys_path.clone(),
            xai_auth.clone(),
            oauth_transport,
            Arc::new(|_| None),
        );
        assert_eq!(
            xai_resolver().expect("resolve xai"),
            Some("fresh-oauth-bearer".to_owned())
        );

        // Non-xAI resolver dynamically observes file writes and env fallback.
        let dg_resolver = bearer_resolver_with_hooks(
            ProviderKeyId::Deepgram,
            keys_path.clone(),
            xai_auth,
            Arc::new(MockOAuthTransport {
                responses: Mutex::new(VecDeque::new()),
            }),
            Arc::new(|var| (var == "DEEPGRAM_API_KEY").then(|| "dg-env-fallback".to_owned())),
        );
        assert_eq!(
            dg_resolver().expect("env fallback"),
            Some("dg-env-fallback".to_owned())
        );
        set_key(&keys_path, ProviderKeyId::Deepgram, "dg-saved-key").expect("save dg");
        assert_eq!(
            dg_resolver().expect("file override"),
            Some("dg-saved-key".to_owned())
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn set_key_refuses_symlink_destination() {
        use std::os::unix::fs::symlink;

        let (root, keys_path, _) = temp_state_paths("symlink");
        fs::create_dir_all(keys_path.parent().expect("parent")).expect("mkdir");
        let victim = root.join("victim.txt");
        fs::write(&victim, "do-not-overwrite").expect("write victim");
        symlink(&victim, &keys_path).expect("create symlink");

        let err = set_key(&keys_path, ProviderKeyId::OpenAi, "sk-test-123")
            .expect_err("must reject symlink target");
        assert!(matches!(err, VoiceError::InvalidInput(_)));
        assert_eq!(
            fs::read_to_string(&victim).expect("read victim"),
            "do-not-overwrite"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn concurrent_set_key_preserves_all_providers_without_lost_updates() {
        use std::sync::Barrier;

        let (root, keys_path, _) = temp_state_paths("concurrent-set");
        set_key(&keys_path, ProviderKeyId::OpenAi, "sk-openai-initial").expect("seed openai");

        let providers = [
            (ProviderKeyId::Deepgram, "dg-concurrent-key"),
            (ProviderKeyId::Gemini, "gm-concurrent-key"),
            (ProviderKeyId::Anthropic, "ant-concurrent-key"),
            (ProviderKeyId::ElevenLabs, "el-concurrent-key"),
            (ProviderKeyId::OpenRouter, "or-concurrent-key"),
            (ProviderKeyId::Xai, "xai-concurrent-key"),
            (ProviderKeyId::Groq, "gsk-concurrent-key"),
        ];
        let barrier = Arc::new(Barrier::new(providers.len()));
        let mut handles = Vec::with_capacity(providers.len());

        for (provider, key) in providers {
            let path = keys_path.clone();
            let b = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                b.wait();
                set_key(&path, provider, key).expect("concurrent set_key must succeed");
            }));
        }
        for handle in handles {
            handle.join().expect("worker thread panicked");
        }

        // Verify ALL 7 providers are present with exact values.
        assert_eq!(
            resolve_key(&keys_path, ProviderKeyId::OpenAi, |_| None).expect("openai"),
            Some(("sk-openai-initial".to_owned(), ProviderKeySource::File))
        );
        for (provider, expected_key) in providers {
            assert_eq!(
                resolve_key(&keys_path, provider, |_| None).expect("resolve provider"),
                Some((expected_key.to_owned(), ProviderKeySource::File)),
                "lost update for provider {provider}"
            );
        }

        // Lock file must be cleaned up on drop.
        assert!(!super::lock_path_for(&keys_path).exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn preexisting_permissive_parent_dir_is_tightened_to_0700() {
        use std::os::unix::fs::PermissionsExt;

        let (root, keys_path, _) = temp_state_paths("tighten-dir");
        let parent = keys_path.parent().expect("parent");
        fs::create_dir_all(parent).expect("create parent");
        fs::set_permissions(parent, fs::Permissions::from_mode(0o755)).expect("set 0755");
        let before = fs::metadata(parent).expect("meta").permissions().mode() & 0o777;
        assert_eq!(before, 0o755);

        set_key(&keys_path, ProviderKeyId::Gemini, "gm-tighten-test").expect("set key");

        let dir_mode = fs::metadata(parent).expect("meta").permissions().mode() & 0o777;
        let file_mode = fs::metadata(&keys_path).expect("meta").permissions().mode() & 0o777;
        assert_eq!(
            dir_mode, 0o700,
            "pre-existing dir must be tightened to 0700"
        );
        assert_eq!(file_mode, 0o600, "provider-keys.json must be mode 0600");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn corrupt_xai_auth_json_falls_back_consistently_in_status_and_resolve() {
        let (root, keys_path, xai_auth) = temp_state_paths("corrupt-xai-auth");
        fs::create_dir_all(xai_auth.parent().expect("parent")).expect("mkdir");
        fs::write(&xai_auth, "{corrupt json").expect("write corrupt xai-auth.json");

        let transport = MockOAuthTransport {
            responses: Mutex::new(VecDeque::new()),
        };

        // 1. Corrupt xai-auth.json + env var only -> both status and resolve agree on Env.
        let env_fn = |var: &str| (var == "XAI_API_KEY").then(|| "xai-env-fallback".to_owned());
        assert_eq!(
            provider_key_status(&keys_path, &xai_auth, ProviderKeyId::Xai, env_fn),
            ProviderKeyStatus::from_source(ProviderKeyId::Xai, ProviderKeySource::Env)
        );
        assert_eq!(
            resolve_xai_key(
                &transport,
                &xai_auth,
                &keys_path,
                Some("xai-env-fallback"),
                now_unix_ms()
            )
            .expect("resolve falls back to env"),
            Some(("xai-env-fallback".to_owned(), ProviderKeySource::Env))
        );

        // 2. Corrupt xai-auth.json + saved provider-keys.json key -> both agree on File.
        set_key(&keys_path, ProviderKeyId::Xai, "xai-file-fallback").expect("set xai key");
        assert_eq!(
            provider_key_status(&keys_path, &xai_auth, ProviderKeyId::Xai, env_fn),
            ProviderKeyStatus::from_source(ProviderKeyId::Xai, ProviderKeySource::File)
        );
        assert_eq!(
            resolve_xai_key(
                &transport,
                &xai_auth,
                &keys_path,
                Some("xai-env-fallback"),
                now_unix_ms()
            )
            .expect("resolve falls back to file"),
            Some(("xai-file-fallback".to_owned(), ProviderKeySource::File))
        );

        let _ = fs::remove_dir_all(&root);
    }
}
