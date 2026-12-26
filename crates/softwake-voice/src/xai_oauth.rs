//! xAI `SuperGrok` Device-Code OAuth (RFC 8628) helpers and HTTP transport boundary.
//!
//! Pure request builders, response parsers, verification URL allowlisting, and
//! [`XaiTransport`] are compiled unconditionally so offline unit tests always run.

use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::Value;

use crate::VoiceError;
use crate::xai_secrets::{OAuthTokenSet, load_xai_tokens, save_xai_tokens};

/// xAI OAuth issuer origin.
pub const XAI_OAUTH_ISSUER: &str = "https://auth.x.ai";

/// Device authorization endpoint (RFC 8628).
pub const XAI_OAUTH_DEVICE_URL: &str = "https://auth.x.ai/oauth2/device/code";

/// Token endpoint (device-code poll and refresh-token exchange).
pub const XAI_OAUTH_TOKEN_URL: &str = "https://auth.x.ai/oauth2/token";

/// Public xAI device-code client ID (no client secret).
pub const XAI_OAUTH_CLIENT_ID: &str = "b1a00492-073a-47ea-816f-4c329264a828";

/// OAuth scope requested for xAI voice & API access.
pub const XAI_OAUTH_SCOPE: &str = "openid profile email offline_access grok-cli:access api:access";

/// RFC 8628 device-code grant type.
pub const XAI_OAUTH_GRANT_DEVICE: &str = "urn:ietf:params:oauth:grant-type:device_code";

/// xAI API base URL (`https://api.x.ai/v1`).
pub const XAI_API_BASE: &str = "https://api.x.ai/v1";

/// Refresh access tokens when within 60 seconds of expiry.
pub const XAI_REFRESH_SKEW_MS: u64 = 60_000;

/// HTTP response returned by [`XaiTransport::post_form`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XaiHttpResponse {
    /// HTTP status code (e.g. `200`, `400`).
    pub status: u16,
    /// UTF-8 response body.
    pub body: String,
}

/// Mockable HTTP POST transport for xAI OAuth endpoints.
pub trait XaiTransport {
    /// Execute an `application/x-www-form-urlencoded` POST request.
    ///
    /// Non-`2xx` HTTP responses should be returned as `Ok(XaiHttpResponse { status, body })`
    /// so OAuth error codes (`authorization_pending`, `slow_down`, etc.) can be parsed.
    ///
    /// # Errors
    ///
    /// Returns [`VoiceError::Auth`] on network/transport failure.
    fn post_form(&self, url: &str, form_body: &str) -> Result<XaiHttpResponse, VoiceError>;
}

/// Live HTTP transport backed by `ureq` (requires `https` / `xai-s2s` feature for TLS).
#[derive(Debug, Clone)]
pub struct UreqXaiTransport {
    timeout: Duration,
}

impl Default for UreqXaiTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl UreqXaiTransport {
    /// Construct a transport with a 20-second request timeout.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            timeout: Duration::from_secs(20),
        }
    }

    /// Override the request timeout.
    #[must_use]
    pub const fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }
}

impl XaiTransport for UreqXaiTransport {
    fn post_form(&self, url: &str, form_body: &str) -> Result<XaiHttpResponse, VoiceError> {
        #[cfg(not(feature = "https"))]
        if url.starts_with("https://") {
            return Err(VoiceError::Auth(
                "xAI OAuth requires TLS support; rebuild with `--features xai-s2s` (or `local-full`)"
                    .to_owned(),
            ));
        }

        let agent = ureq::AgentBuilder::new().timeout(self.timeout).build();
        let result = agent
            .post(url)
            .set("Content-Type", "application/x-www-form-urlencoded")
            .set("Accept", "application/json")
            .send_string(form_body);

        match result {
            Ok(resp) => {
                let status = resp.status();
                let body = resp.into_string().unwrap_or_default();
                Ok(XaiHttpResponse { status, body })
            }
            Err(ureq::Error::Status(status, resp)) => {
                let body = resp.into_string().unwrap_or_default();
                Ok(XaiHttpResponse { status, body })
            }
            Err(ureq::Error::Transport(err)) => {
                Err(VoiceError::Auth(format!("xAI OAuth request failed: {err}")))
            }
        }
    }
}

/// Result of starting RFC 8628 device authorization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceCodeStart {
    /// Opaque device code passed when polling the token endpoint.
    pub device_code: String,
    /// Short human-readable code displayed to the user.
    pub user_code: String,
    /// Validated `https://auth.x.ai` or `https://accounts.x.ai` verification URL (`verification_uri_complete` or `verification_uri`).
    pub verification_url: String,
    /// Poll interval in seconds (default 5).
    pub interval_sec: u64,
    /// Unix milliseconds when this device code expires.
    pub expires_at_ms: u64,
}

/// Outcome of one poll of the device-code token endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DevicePoll {
    /// User has not completed authorization yet.
    Pending {
        /// Seconds to wait before polling again.
        interval_sec: u64,
    },
    /// Server requested backing off the poll interval.
    SlowDown {
        /// New interval in seconds (`previous + 5`).
        interval_sec: u64,
    },
    /// Authorization succeeded and tokens were issued.
    Tokens(OAuthTokenSet),
    /// User denied authorization or an unrecoverable OAuth error occurred.
    Denied {
        /// Safe display message (never contains tokens).
        message: String,
    },
    /// Device code expired before authorization completed.
    Expired {
        /// Safe display message.
        message: String,
    },
}

/// Current wall-clock time as Unix milliseconds.
#[must_use]
pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Strict allowlist check for xAI OAuth verification URLs.
///
/// Accepts strictly `https://auth.x.ai`, `https://auth.x.ai/...`,
/// `https://accounts.x.ai`, or `https://accounts.x.ai/...` with a
/// lowercase host and no port, userinfo, whitespace, backslash, or control
/// characters.
///
/// # Errors
///
/// Returns [`VoiceError::Auth`] if `url` violates the allowlist.
pub fn validate_xai_verification_url(url: &str) -> Result<&str, VoiceError> {
    const ALLOWED_ORIGINS: [&str; 2] = [XAI_OAUTH_ISSUER, "https://accounts.x.ai"];

    if url.is_empty()
        || url
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace() || ch == '\\')
    {
        return Err(VoiceError::Auth(
            "xAI verification URL contains forbidden characters".to_owned(),
        ));
    }
    let Some(rest) = ALLOWED_ORIGINS
        .iter()
        .find_map(|origin| url.strip_prefix(origin))
    else {
        return Err(VoiceError::Auth(
            "xAI verification URL must use https://auth.x.ai or https://accounts.x.ai".to_owned(),
        ));
    };
    if rest.is_empty() || rest.starts_with('/') {
        Ok(url)
    } else {
        Err(VoiceError::Auth(
            "xAI verification URL must not include a port, userinfo, or alternate host".to_owned(),
        ))
    }
}

/// `application/x-www-form-urlencoded` body for starting device-code sign-in.
#[must_use]
pub fn device_code_body() -> String {
    form(&[
        ("client_id", XAI_OAUTH_CLIENT_ID),
        ("scope", XAI_OAUTH_SCOPE),
    ])
}

/// `application/x-www-form-urlencoded` body for polling `device_code`.
#[must_use]
pub fn token_poll_body(device_code: &str) -> String {
    form(&[
        ("grant_type", XAI_OAUTH_GRANT_DEVICE),
        ("device_code", device_code),
        ("client_id", XAI_OAUTH_CLIENT_ID),
    ])
}

/// `application/x-www-form-urlencoded` body for refreshing an access token.
#[must_use]
pub fn refresh_body(refresh_token: &str) -> String {
    form(&[
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token),
        ("client_id", XAI_OAUTH_CLIENT_ID),
    ])
}

/// Parse and validate a successful device-code start JSON payload.
///
/// # Errors
///
/// Returns [`VoiceError::Auth`] when required fields are missing or the
/// verification URL fails [`validate_xai_verification_url`].
pub fn parse_device_start(payload: &Value, now_ms: u64) -> Result<DeviceCodeStart, VoiceError> {
    let device_code = string_field(payload, "device_code").ok_or_else(|| {
        VoiceError::Auth("xAI device auth response missing device_code".to_owned())
    })?;
    let user_code = string_field(payload, "user_code")
        .ok_or_else(|| VoiceError::Auth("xAI device auth response missing user_code".to_owned()))?;
    let verification_url = string_field(payload, "verification_uri_complete")
        .or_else(|| string_field(payload, "verification_uri"))
        .ok_or_else(|| {
            VoiceError::Auth("xAI device auth response missing verification_uri".to_owned())
        })?;
    let _ = validate_xai_verification_url(&verification_url)?;

    let interval_sec = positive_u64(payload.get("interval")).unwrap_or(5);
    let expires_in = positive_u64(payload.get("expires_in")).unwrap_or(600);
    Ok(DeviceCodeStart {
        device_code,
        user_code,
        verification_url,
        interval_sec,
        expires_at_ms: now_ms.saturating_add(expires_in.saturating_mul(1_000)),
    })
}

/// Parse a non-`2xx` token-endpoint error payload during device-code polling.
#[must_use]
pub fn parse_device_poll(payload: &Value, interval_sec: u64) -> DevicePoll {
    match string_field(payload, "error").as_deref() {
        Some("authorization_pending") => DevicePoll::Pending { interval_sec },
        Some("slow_down") => DevicePoll::SlowDown {
            interval_sec: interval_sec.saturating_add(5),
        },
        Some("expired_token") => DevicePoll::Expired {
            message: "The sign-in code expired. Start again.".to_owned(),
        },
        Some("access_denied") => DevicePoll::Denied {
            message: "xAI sign-in was denied.".to_owned(),
        },
        Some(_) => DevicePoll::Denied {
            message: string_field(payload, "error_description")
                .unwrap_or_else(|| "xAI sign-in failed.".to_owned()),
        },
        None => DevicePoll::Denied {
            message: "xAI sign-in returned an unexpected response.".to_owned(),
        },
    }
}

/// Parse a successful `2xx` token response JSON payload.
#[must_use]
pub fn parse_token_response(
    payload: &Value,
    now_ms: u64,
    require_refresh: bool,
) -> Option<OAuthTokenSet> {
    let access_token = string_field(payload, "access_token")?;
    let refresh_token = string_field(payload, "refresh_token").unwrap_or_default();
    if require_refresh && refresh_token.is_empty() {
        return None;
    }
    let expires_in = positive_u64(payload.get("expires_in")).unwrap_or(3_600);
    Some(OAuthTokenSet {
        access_token,
        refresh_token,
        expires_at_ms: now_ms.saturating_add(expires_in.saturating_mul(1_000)),
        token_type: string_field(payload, "token_type").unwrap_or_else(|| "Bearer".to_owned()),
    })
}

/// Whether `tokens` should be refreshed before use (within [`XAI_REFRESH_SKEW_MS`] of expiry).
#[must_use]
pub fn access_needs_refresh(tokens: &OAuthTokenSet, now_ms: u64) -> bool {
    if tokens.expires_at_ms == 0 {
        return false;
    }
    now_ms >= tokens.expires_at_ms.saturating_sub(XAI_REFRESH_SKEW_MS)
}

/// Merge a refresh response with the previous token set, preserving `refresh_token`
/// when the refresh response omits it.
#[must_use]
pub fn merge_refresh(previous: &OAuthTokenSet, next: OAuthTokenSet) -> OAuthTokenSet {
    OAuthTokenSet {
        access_token: next.access_token,
        refresh_token: if next.refresh_token.is_empty() {
            previous.refresh_token.clone()
        } else {
            next.refresh_token
        },
        expires_at_ms: if next.expires_at_ms == 0 {
            previous.expires_at_ms
        } else {
            next.expires_at_ms
        },
        token_type: if next.token_type.is_empty() {
            previous.token_type.clone()
        } else {
            next.token_type
        },
    }
}

/// Start RFC 8628 device-code authorization through `transport`.
///
/// # Errors
///
/// Returns [`VoiceError::Auth`] on HTTP error, invalid JSON, or invalid verification URL.
pub fn start_device_auth<T: XaiTransport>(
    transport: &T,
    now_ms: u64,
) -> Result<DeviceCodeStart, VoiceError> {
    let resp = transport.post_form(XAI_OAUTH_DEVICE_URL, &device_code_body())?;
    if !(200..300).contains(&resp.status) {
        return Err(VoiceError::Auth(format!(
            "xAI device authorization failed (HTTP {})",
            resp.status
        )));
    }
    let payload: Value = serde_json::from_str(&resp.body).map_err(|_| {
        VoiceError::Auth("xAI device authorization returned invalid JSON".to_owned())
    })?;
    parse_device_start(&payload, now_ms)
}

/// Poll the xAI token endpoint once for a pending `device_code`.
///
/// # Errors
///
/// Returns [`VoiceError::Auth`] on transport failure or malformed `2xx` token payload.
pub fn poll_device_token<T: XaiTransport>(
    transport: &T,
    device_code: &str,
    interval_sec: u64,
    now_ms: u64,
) -> Result<DevicePoll, VoiceError> {
    let resp = transport.post_form(XAI_OAUTH_TOKEN_URL, &token_poll_body(device_code))?;
    let payload: Value = serde_json::from_str(&resp.body).unwrap_or(Value::Null);
    if (200..300).contains(&resp.status) {
        let tokens = parse_token_response(&payload, now_ms, true).ok_or_else(|| {
            VoiceError::Auth("xAI token response missing access_token or refresh_token".to_owned())
        })?;
        return Ok(DevicePoll::Tokens(tokens));
    }
    Ok(parse_device_poll(&payload, interval_sec))
}

/// Exchange `previous.refresh_token` for a fresh [`OAuthTokenSet`] and preserve
/// the prior refresh token if the response omits a new one.
///
/// # Errors
///
/// Returns [`VoiceError::Auth`] if `previous.refresh_token` is empty, the refresh
/// fails, or the response cannot be parsed.
pub fn refresh_access_token<T: XaiTransport + ?Sized>(
    transport: &T,
    previous: &OAuthTokenSet,
    now_ms: u64,
) -> Result<OAuthTokenSet, VoiceError> {
    if previous.refresh_token.trim().is_empty() {
        return Err(VoiceError::Auth(
            "xAI OAuth token expired and no refresh_token is stored; run `softwaked login xai`"
                .to_owned(),
        ));
    }
    let resp = transport.post_form(XAI_OAUTH_TOKEN_URL, &refresh_body(&previous.refresh_token))?;
    if !(200..300).contains(&resp.status) {
        return Err(VoiceError::Auth(format!(
            "xAI token refresh failed (HTTP {}); run `softwaked login xai`",
            resp.status
        )));
    }
    let payload: Value = serde_json::from_str(&resp.body)
        .map_err(|_| VoiceError::Auth("xAI token refresh returned invalid JSON".to_owned()))?;
    let next = parse_token_response(&payload, now_ms, false)
        .ok_or_else(|| VoiceError::Auth("xAI token refresh missing access_token".to_owned()))?;
    Ok(merge_refresh(previous, next))
}

/// Resolve a valid xAI bearer token for realtime S2S.
///
/// Precedence:
/// 1. OAuth token file at `auth_path` (automatically refreshed + atomically persisted
///    if within 60 seconds of expiry).
/// 2. Fallback to `env_api_key` (`XAI_API_KEY`) when set and non-empty.
///
/// # Errors
///
/// Returns [`VoiceError::Auth`] if neither OAuth tokens nor `XAI_API_KEY` are available,
/// or if refreshing an expiring OAuth token fails.
pub fn resolve_valid_bearer<T: XaiTransport + ?Sized>(
    transport: &T,
    auth_path: &Path,
    env_api_key: Option<&str>,
    now_ms: u64,
) -> Result<String, VoiceError> {
    if let Some(tokens) = load_xai_tokens(auth_path)? {
        if !tokens.access_token.trim().is_empty() {
            if access_needs_refresh(&tokens, now_ms) {
                let refreshed = refresh_access_token(transport, &tokens, now_ms)?;
                save_xai_tokens(auth_path, &refreshed)?;
                return Ok(refreshed.access_token);
            }
            return Ok(tokens.access_token);
        }
    }

    if let Some(key) = env_api_key.map(str::trim).filter(|k| !k.is_empty()) {
        return Ok(key.to_owned());
    }

    Err(VoiceError::Auth(
        "not signed in to xAI; run `softwaked login xai` or set XAI_API_KEY".to_owned(),
    ))
}

fn form(pairs: &[(&str, &str)]) -> String {
    let mut out = String::new();
    for (idx, (key, value)) in pairs.iter().enumerate() {
        if idx > 0 {
            out.push('&');
        }
        out.push_str(&encode_form_component(key));
        out.push('=');
        out.push_str(&encode_form_component(value));
    }
    out
}

fn encode_form_component(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(char::from(byte));
            }
            b' ' => out.push('+'),
            _ => {
                use std::fmt::Write as _;
                let _ = write!(out, "%{byte:02X}");
            }
        }
    }
    out
}

fn string_field(payload: &Value, key: &str) -> Option<String> {
    let value = payload.get(key)?.as_str()?.trim();
    if value.is_empty() {
        None
    } else {
        Some(value.to_owned())
    }
}

fn positive_u64(value: Option<&Value>) -> Option<u64> {
    let number = value?.as_u64()?;
    if number == 0 { None } else { Some(number) }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    use serde_json::json;

    use super::{
        DevicePoll, XAI_OAUTH_CLIENT_ID, XAI_OAUTH_DEVICE_URL, XAI_OAUTH_TOKEN_URL,
        XaiHttpResponse, XaiTransport, access_needs_refresh, device_code_body, merge_refresh,
        parse_device_poll, parse_device_start, parse_token_response, poll_device_token,
        refresh_body, resolve_valid_bearer, start_device_auth, token_poll_body,
        validate_xai_verification_url,
    };
    use crate::VoiceError;
    use crate::xai_secrets::{OAuthTokenSet, load_xai_tokens, save_xai_tokens};

    struct MockTransport {
        responses: RefCell<VecDeque<Result<XaiHttpResponse, VoiceError>>>,
        requests: RefCell<Vec<(String, String)>>,
    }

    impl MockTransport {
        fn with_responses(responses: impl IntoIterator<Item = XaiHttpResponse>) -> Self {
            Self {
                responses: RefCell::new(responses.into_iter().map(Ok).collect()),
                requests: RefCell::new(Vec::new()),
            }
        }
    }

    impl XaiTransport for MockTransport {
        fn post_form(&self, url: &str, form_body: &str) -> Result<XaiHttpResponse, VoiceError> {
            self.requests
                .borrow_mut()
                .push((url.to_owned(), form_body.to_owned()));
            self.responses
                .borrow_mut()
                .pop_front()
                .unwrap_or_else(|| Err(VoiceError::Auth("no mock response".to_owned())))
        }
    }

    #[test]
    fn form_bodies_match_rfc8628_and_public_client_id() {
        let start = device_code_body();
        assert!(start.contains(&format!("client_id={XAI_OAUTH_CLIENT_ID}")));
        assert!(
            start.contains(
                "scope=openid+profile+email+offline_access+grok-cli%3Aaccess+api%3Aaccess"
            )
        );

        let poll = token_poll_body("dev-123");
        assert!(poll.contains("grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Adevice_code"));
        assert!(poll.contains("device_code=dev-123"));
        assert!(poll.contains(&format!("client_id={XAI_OAUTH_CLIENT_ID}")));

        let refresh = refresh_body("ref-456");
        assert!(refresh.contains("grant_type=refresh_token"));
        assert!(refresh.contains("refresh_token=ref-456"));
        assert!(refresh.contains(&format!("client_id={XAI_OAUTH_CLIENT_ID}")));
    }

    #[test]
    fn verification_url_allowlist_accepts_auth_and_accounts_x_ai() {
        for ok in [
            "https://auth.x.ai",
            "https://auth.x.ai/activate?user_code=ABCD-EFGH",
            "https://accounts.x.ai",
            "https://accounts.x.ai/oauth2/device",
            "https://accounts.x.ai/oauth2/device?user_code=ABCD-1234",
        ] {
            assert_eq!(
                validate_xai_verification_url(ok).expect("expected valid verification URL"),
                ok
            );
        }

        for bad in [
            "",
            "http://auth.x.ai/activate",
            "https://AUTH.X.AI/activate",
            "https://auth.x.ai:443/activate",
            "https://user@auth.x.ai/activate",
            "https://auth.x.ai.evil.example/activate",
            "https://auth.x.ai/activate\nLocation: evil",
            "https://auth.x.ai/activate evil",
            "https://auth.x.ai\\evil",
            "http://accounts.x.ai/oauth2/device",
            "https://ACCOUNTS.X.AI/oauth2/device",
            "https://accounts.x.ai.evil.com/oauth2/device",
            "https://evilaccounts.x.ai/oauth2/device",
            "https://accounts.x.ai:443/oauth2/device",
            "https://user@accounts.x.ai/oauth2/device",
            "https://accounts.x.ai@evil.com/oauth2/device",
            "https://accounts.x.ai/oauth2/device\nLocation: evil",
            "https://accounts.x.ai/oauth2/device evil",
            "https://accounts.x.ai\\evil",
        ] {
            assert!(
                validate_xai_verification_url(bad).is_err(),
                "expected rejection for {bad:?}"
            );
        }

        let err = validate_xai_verification_url("http://accounts.x.ai/oauth2/device")
            .expect_err("expected scheme rejection")
            .to_string();
        assert!(
            err.contains("https://auth.x.ai or https://accounts.x.ai"),
            "unexpected error message: {err}"
        );
    }

    #[test]
    fn parse_device_start_accepts_live_accounts_x_ai_payload() {
        let start = parse_device_start(
            &json!({
                "device_code": "dc-live",
                "user_code": "ABCD-1234",
                "verification_uri": "https://accounts.x.ai/oauth2/device",
                "verification_uri_complete": "https://accounts.x.ai/oauth2/device?user_code=ABCD-1234",
                "interval": 5,
                "expires_in": 600
            }),
            20_000,
        )
        .expect("live accounts.x.ai payload should parse");
        assert_eq!(start.device_code, "dc-live");
        assert_eq!(start.user_code, "ABCD-1234");
        assert_eq!(
            start.verification_url,
            "https://accounts.x.ai/oauth2/device?user_code=ABCD-1234"
        );
        assert_eq!(start.interval_sec, 5);
        assert_eq!(start.expires_at_ms, 620_000);

        let fallback = parse_device_start(
            &json!({
                "device_code": "dc-live-fallback",
                "user_code": "EFGH-5678",
                "verification_uri": "https://accounts.x.ai/oauth2/device"
            }),
            5_000,
        )
        .expect("fallback accounts.x.ai verification_uri should parse");
        assert_eq!(
            fallback.verification_url,
            "https://accounts.x.ai/oauth2/device"
        );
    }

    #[test]
    fn device_start_and_poll_states_parse_cleanly() {
        let start = parse_device_start(
            &json!({
                "device_code": "dc-1",
                "user_code": "WXYZ-1234",
                "verification_uri": "https://auth.x.ai/device",
                "verification_uri_complete": "https://auth.x.ai/device?user_code=WXYZ-1234",
                "interval": 5,
                "expires_in": 600
            }),
            10_000,
        )
        .expect("start");
        assert_eq!(start.device_code, "dc-1");
        assert_eq!(start.user_code, "WXYZ-1234");
        assert_eq!(
            start.verification_url,
            "https://auth.x.ai/device?user_code=WXYZ-1234"
        );
        assert_eq!(start.interval_sec, 5);
        assert_eq!(start.expires_at_ms, 610_000);

        // Falls back to verification_uri when verification_uri_complete is absent.
        let fallback = parse_device_start(
            &json!({
                "device_code": "dc-2",
                "user_code": "AAAA-BBBB",
                "verification_uri": "https://auth.x.ai/activate"
            }),
            1_000,
        )
        .expect("fallback");
        assert_eq!(fallback.verification_url, "https://auth.x.ai/activate");
        assert_eq!(fallback.interval_sec, 5);
        assert_eq!(fallback.expires_at_ms, 601_000);

        assert_eq!(
            parse_device_poll(&json!({"error": "authorization_pending"}), 5),
            DevicePoll::Pending { interval_sec: 5 }
        );
        assert_eq!(
            parse_device_poll(&json!({"error": "slow_down"}), 5),
            DevicePoll::SlowDown { interval_sec: 10 }
        );
        assert!(matches!(
            parse_device_poll(&json!({"error": "expired_token"}), 5),
            DevicePoll::Expired { .. }
        ));
        assert!(matches!(
            parse_device_poll(&json!({"error": "access_denied"}), 5),
            DevicePoll::Denied { .. }
        ));
    }

    #[test]
    fn transport_start_poll_refresh_and_bearer_resolution() {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("softwake-xai-oauth-{}-{n}", std::process::id()));
        let auth_path = root.join("xai-auth.json");

        let transport = MockTransport::with_responses([
            XaiHttpResponse {
                status: 200,
                body: json!({
                    "device_code": "dev-code",
                    "user_code": "CODE-9999",
                    "verification_uri_complete": "https://auth.x.ai/activate?user_code=CODE-9999",
                    "interval": 5,
                    "expires_in": 600
                })
                .to_string(),
            },
            XaiHttpResponse {
                status: 400,
                body: json!({"error": "authorization_pending"}).to_string(),
            },
            XaiHttpResponse {
                status: 200,
                body: json!({
                    "access_token": "acc-1",
                    "refresh_token": "ref-1",
                    "expires_in": 3600,
                    "token_type": "Bearer"
                })
                .to_string(),
            },
            // Refresh response omits refresh_token -> merge_refresh must keep ref-1!
            XaiHttpResponse {
                status: 200,
                body: json!({
                    "access_token": "acc-2",
                    "expires_in": 3600
                })
                .to_string(),
            },
        ]);

        let start = start_device_auth(&transport, 1_000).expect("start");
        assert_eq!(start.user_code, "CODE-9999");

        let p1 = poll_device_token(&transport, &start.device_code, 5, 2_000).expect("poll 1");
        assert_eq!(p1, DevicePoll::Pending { interval_sec: 5 });

        let p2 = poll_device_token(&transport, &start.device_code, 5, 3_000).expect("poll 2");
        let tokens = match p2 {
            DevicePoll::Tokens(t) => t,
            other => panic!("expected tokens, got {other:?}"),
        };
        assert_eq!(tokens.access_token, "acc-1");
        assert_eq!(tokens.refresh_token, "ref-1");
        assert!(!access_needs_refresh(&tokens, 10_000));
        assert!(access_needs_refresh(&tokens, tokens.expires_at_ms - 30_000));

        // Save tokens and verify fresh bearer does NOT trigger network refresh.
        save_xai_tokens(&auth_path, &tokens).expect("save");
        let bearer1 = resolve_valid_bearer(&transport, &auth_path, Some("env-fallback"), 10_000)
            .expect("fresh bearer");
        assert_eq!(bearer1, "acc-1");
        assert_eq!(transport.requests.borrow().len(), 3);

        // Within 60 s skew: auto-refreshes, merges refresh_token, persists atomically.
        let bearer2 = resolve_valid_bearer(
            &transport,
            &auth_path,
            Some("env-fallback"),
            tokens.expires_at_ms - 10_000,
        )
        .expect("refreshed bearer");
        assert_eq!(bearer2, "acc-2");
        let persisted = load_xai_tokens(&auth_path).expect("reload").expect("some");
        assert_eq!(persisted.access_token, "acc-2");
        assert_eq!(persisted.refresh_token, "ref-1");

        // Verify URLs hit expected endpoints.
        let reqs = transport.requests.borrow();
        assert_eq!(reqs[0].0, XAI_OAUTH_DEVICE_URL);
        assert_eq!(reqs[1].0, XAI_OAUTH_TOKEN_URL);
        assert_eq!(reqs[3].0, XAI_OAUTH_TOKEN_URL);

        // Fallback to XAI_API_KEY when auth file is absent.
        fs::remove_file(&auth_path).expect("rm");
        let env_bearer =
            resolve_valid_bearer(&transport, &auth_path, Some("xai-key-from-env"), 10_000)
                .expect("env fallback");
        assert_eq!(env_bearer, "xai-key-from-env");

        assert!(resolve_valid_bearer(&transport, &auth_path, None, 10_000).is_err());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn merge_refresh_keeps_previous_refresh_token_when_omitted() {
        let prev = OAuthTokenSet {
            access_token: "old".to_owned(),
            refresh_token: "keep-me".to_owned(),
            expires_at_ms: 100,
            token_type: "Bearer".to_owned(),
        };
        let next = parse_token_response(
            &json!({"access_token": "new", "expires_in": 60}),
            200,
            false,
        )
        .expect("next");
        let merged = merge_refresh(&prev, next);
        assert_eq!(merged.access_token, "new");
        assert_eq!(merged.refresh_token, "keep-me");
        assert_eq!(merged.expires_at_ms, 60_200);
        assert_eq!(merged.token_type, "Bearer");
    }
}
