//! Atomic `0600` local credential storage for xAI device-code OAuth tokens.
//!
//! Stores tokens in `<state_dir>/softwake/xai-auth.json`:
//! - Unix: `$XDG_STATE_HOME/softwake/xai-auth.json` (fallback `$HOME/.local/state/softwake/xai-auth.json`)
//! - Windows: `%LOCALAPPDATA%\softwake\xai-auth.json`
//!
//! [`OAuthTokenSet`] implements a custom [`std::fmt::Debug`] that always redacts
//! both `access_token` and `refresh_token`.

use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::VoiceError;

/// Default filename storing xAI OAuth tokens under Softwake's state directory.
pub const XAI_AUTH_FILENAME: &str = "xai-auth.json";

/// Environment variable checked as a fallback when no OAuth token file is saved.
pub const XAI_API_KEY_ENV: &str = "XAI_API_KEY";

/// Tokens returned by the xAI device-code or refresh grant.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OAuthTokenSet {
    /// Access token used as an `Authorization: Bearer` credential.
    pub access_token: String,
    /// Refresh token. May be empty when a refresh response omitted it prior to merging.
    pub refresh_token: String,
    /// Unix milliseconds when `access_token` expires (`0` if unknown).
    pub expires_at_ms: u64,
    /// Token type, typically `"Bearer"`.
    pub token_type: String,
}

impl fmt::Debug for OAuthTokenSet {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("OAuthTokenSet")
            .field("access_token", &"<redacted>")
            .field("refresh_token", &"<redacted>")
            .field("expires_at_ms", &self.expires_at_ms)
            .field("token_type", &self.token_type)
            .finish()
    }
}

/// High-level xAI credential status reported by `doctor` and `auth status`.
///
/// Never contains raw tokens or keys.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum XaiAuthStatus {
    /// OAuth token file is present and contains a non-empty access token.
    SignedInOAuth {
        /// Access token expiry timestamp in Unix milliseconds (`0` if unknown).
        expires_at_ms: u64,
        /// `true` when the access token is already expired or within the refresh window.
        needs_refresh: bool,
        /// `true` when a refresh token is stored for automatic renewal on wake.
        has_refresh_token: bool,
    },
    /// No OAuth token file, but `XAI_API_KEY` environment variable is set.
    ApiKeyEnv,
    /// Neither OAuth credentials nor `XAI_API_KEY` are configured.
    NotSignedIn,
}

impl XaiAuthStatus {
    /// Whether any xAI credential (OAuth or `XAI_API_KEY`) is configured.
    #[must_use]
    pub const fn is_signed_in(&self) -> bool {
        !matches!(self, Self::NotSignedIn)
    }
}

/// Root Softwake local state directory.
///
/// - Unix: `$XDG_STATE_HOME/softwake`, fallback `$HOME/.local/state/softwake`
/// - Windows: `%LOCALAPPDATA%\softwake`
#[must_use]
pub fn softwake_state_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            if !local.trim().is_empty() {
                return PathBuf::from(local).join("softwake");
            }
        }
    }
    if let Ok(xdg) = std::env::var("XDG_STATE_HOME") {
        if !xdg.trim().is_empty() {
            return PathBuf::from(xdg).join("softwake");
        }
    }
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| ".".to_owned());
    PathBuf::from(home)
        .join(".local")
        .join("state")
        .join("softwake")
}

/// Default path to `xai-auth.json` inside [`softwake_state_dir`].
#[must_use]
pub fn xai_auth_path() -> PathBuf {
    softwake_state_dir().join(XAI_AUTH_FILENAME)
}

/// Read `XAI_API_KEY` from the process environment if set and non-empty.
#[must_use]
pub fn env_xai_api_key() -> Option<String> {
    std::env::var(XAI_API_KEY_ENV)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

/// Atomically persist `tokens` to `path` via `.tmp` + `sync_all()` + `rename()`.
///
/// On Unix, ensures the parent directory is mode `0700` (when created) and the
/// token file is mode `0600`.
///
/// # Errors
///
/// Returns [`VoiceError::Io`] or [`VoiceError::Json`] if serialization or atomic
/// file replacement fails.
pub fn save_xai_tokens(path: &Path, tokens: &OAuthTokenSet) -> Result<(), VoiceError> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        let existed = parent.exists();
        fs::create_dir_all(parent)?;
        #[cfg(unix)]
        if !existed {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
        }
        #[cfg(not(unix))]
        let _ = existed;
    }

    let encoded = serde_json::to_vec_pretty(tokens)?;
    let tmp_path = temp_auth_path(path);

    let write_res = (|| -> Result<(), std::io::Error> {
        let mut opts = OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600))?;
        }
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

/// Load persisted OAuth tokens from `path`, returning `Ok(None)` if absent.
///
/// # Errors
///
/// Returns [`VoiceError::Io`] on unreadable files or [`VoiceError::Json`] on
/// malformed JSON.
pub fn load_xai_tokens(path: &Path) -> Result<Option<OAuthTokenSet>, VoiceError> {
    match fs::read_to_string(path) {
        Ok(raw) => {
            let parsed: OAuthTokenSet = serde_json::from_str(&raw)?;
            Ok(Some(parsed))
        }
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(VoiceError::Io(err)),
    }
}

/// Remove persisted OAuth tokens at `path`.
///
/// Returns `Ok(true)` if a file was removed, or `Ok(false)` if it did not exist.
///
/// # Errors
///
/// Returns [`VoiceError::Io`] on permission or filesystem failure.
pub fn delete_xai_tokens(path: &Path) -> Result<bool, VoiceError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(err) => Err(VoiceError::Io(err)),
    }
}

/// Inspect local xAI credential status without making any network calls.
#[must_use]
pub fn xai_auth_status(auth_path: &Path, env_api_key: Option<&str>, now_ms: u64) -> XaiAuthStatus {
    if let Ok(Some(tokens)) = load_xai_tokens(auth_path) {
        if !tokens.access_token.trim().is_empty() {
            return XaiAuthStatus::SignedInOAuth {
                expires_at_ms: tokens.expires_at_ms,
                needs_refresh: crate::xai_oauth::access_needs_refresh(&tokens, now_ms),
                has_refresh_token: !tokens.refresh_token.trim().is_empty(),
            };
        }
    }
    if env_api_key.is_some_and(|key| !key.trim().is_empty()) {
        return XaiAuthStatus::ApiKeyEnv;
    }
    XaiAuthStatus::NotSignedIn
}

/// Inspect xAI credential status using the default `xai-auth.json` path and `XAI_API_KEY`.
#[must_use]
pub fn current_xai_auth_status() -> XaiAuthStatus {
    let path = xai_auth_path();
    let env_key = env_xai_api_key();
    xai_auth_status(&path, env_key.as_deref(), crate::xai_oauth::now_unix_ms())
}

fn temp_auth_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().map_or_else(
        || std::ffi::OsString::from(XAI_AUTH_FILENAME),
        ToOwned::to_owned,
    );
    name.push(".tmp");
    path.with_file_name(name)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::{
        OAuthTokenSet, XaiAuthStatus, delete_xai_tokens, load_xai_tokens, save_xai_tokens,
        xai_auth_status,
    };

    fn temp_auth_file(tag: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("softwake-xai-sec-{tag}-{}-{n}", std::process::id()));
        let file = dir.join("nested").join("xai-auth.json");
        (dir, file)
    }

    #[test]
    fn debug_redacts_access_and_refresh_tokens() {
        let set = OAuthTokenSet {
            access_token: "super-secret-access-token".to_owned(),
            refresh_token: "super-secret-refresh-token".to_owned(),
            expires_at_ms: 1_700_000_000_000,
            token_type: "Bearer".to_owned(),
        };
        let rendered = format!("{set:?}");
        assert!(!rendered.contains("super-secret-access-token"));
        assert!(!rendered.contains("super-secret-refresh-token"));
        assert!(rendered.contains("<redacted>"));
        assert!(rendered.contains("1700000000000"));
    }

    #[test]
    fn atomic_save_load_delete_and_unix_permissions() {
        let (root, path) = temp_auth_file("roundtrip");
        assert_eq!(load_xai_tokens(&path).expect("missing load"), None);
        assert!(!delete_xai_tokens(&path).expect("missing delete"));

        let tokens = OAuthTokenSet {
            access_token: "tok-access-123".to_owned(),
            refresh_token: "tok-refresh-456".to_owned(),
            expires_at_ms: 9_000_000,
            token_type: "Bearer".to_owned(),
        };
        save_xai_tokens(&path, &tokens).expect("save");

        // Temp file must not linger after atomic rename.
        assert!(!path.with_file_name("xai-auth.json.tmp").exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file_mode = fs::metadata(&path).expect("meta").permissions().mode() & 0o777;
            assert_eq!(file_mode, 0o600, "xai-auth.json must be mode 0600");
            let dir_mode = fs::metadata(path.parent().expect("parent"))
                .expect("dir meta")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dir_mode, 0o700, "state dir must be mode 0700");
        }

        let loaded = load_xai_tokens(&path).expect("load").expect("present");
        assert_eq!(loaded, tokens);

        assert_eq!(
            xai_auth_status(&path, None, 1_000),
            XaiAuthStatus::SignedInOAuth {
                expires_at_ms: 9_000_000,
                needs_refresh: false,
                has_refresh_token: true,
            }
        );

        assert!(delete_xai_tokens(&path).expect("delete"));
        assert_eq!(load_xai_tokens(&path).expect("after delete"), None);
        assert_eq!(
            xai_auth_status(&path, Some("xai-env-key"), 1_000),
            XaiAuthStatus::ApiKeyEnv
        );
        assert_eq!(
            xai_auth_status(&path, None, 1_000),
            XaiAuthStatus::NotSignedIn
        );

        let _ = fs::remove_dir_all(&root);
    }
}
