//! Shared HTTP/SSE transport hardening and cancel-polling helpers for LLM clients.
//!
//! Provides:
//! - `.redirects(0)` plus defensive `3xx` status rejection so API keys and Bearer
//!   tokens are never leaked to redirect targets.
//! - Sub-second cancellation responsiveness (`<= 250 ms`) without `tokio`, using
//!   short poll intervals while tracking an overall idle/response deadline so
//!   slow-but-alive streams do not time out prematurely.
//! - Explicit `#[cfg(not(feature = "https"))]` guard with an actionable error.
//! - Secret redaction helpers for `Debug` formatting and HTTP/transport errors.

use std::io::{self, BufRead, ErrorKind, Read};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use crate::traits::{CancelToken, VoiceError};

/// Dynamic per-request credential resolver (e.g. auto-refreshing xAI OAuth bearer tokens).
pub type BearerResolver = Arc<dyn Fn() -> Result<Option<String>, VoiceError> + Send + Sync>;

/// Poll cadence used while waiting on HTTP headers or SSE body reads so
/// [`CancelToken`] cancellation aborts in well under `250 ms`.
pub(crate) const SSE_CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Default socket write timeout for outbound LLM HTTP requests.
pub(crate) const DEFAULT_LLM_WRITE_TIMEOUT: Duration = Duration::from_secs(15);

/// Maximum error response snippet length included in [`VoiceError::Llm`].
const MAX_ERROR_SNIPPET_CHARS: usize = 256;

/// Guard `https://` requests when compiled without the `https` crate feature.
#[allow(clippy::unnecessary_wraps)]
pub(crate) fn check_https_feature(url: &str) -> Result<(), VoiceError> {
    #[cfg(not(feature = "https"))]
    if url.trim().to_ascii_lowercase().starts_with("https://") {
        return Err(VoiceError::Llm(
            "HTTPS LLM endpoints require TLS support; rebuild with `--features https` (or `xai-s2s`/`local-full`)"
                .to_owned(),
        ));
    }
    #[cfg(feature = "https")]
    let _ = url;
    Ok(())
}

/// Return `true` if `name` is an HTTP header whose value must be redacted in
/// `Debug` output and error messages.
#[must_use]
pub(crate) fn is_sensitive_header_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "authorization"
            | "proxy-authorization"
            | "x-api-key"
            | "x-goog-api-key"
            | "api-key"
            | "cookie"
            | "set-cookie"
    )
}

/// Format `(name, value)` header pairs safely for `fmt::Debug`, redacting
/// sensitive header values.
#[must_use]
pub(crate) fn debug_redacted_headers(headers: &[(String, String)]) -> Vec<(&str, &str)> {
    headers
        .iter()
        .map(|(k, v)| {
            let safe_v = if is_sensitive_header_name(k) {
                "<redacted>"
            } else {
                v.as_str()
            };
            (k.as_str(), safe_v)
        })
        .collect()
}

/// Collect all non-empty secret strings that must be scrubbed from error messages.
#[must_use]
pub(crate) fn collect_secrets<'a>(
    resolved_key: Option<&'a str>,
    static_key: Option<&'a str>,
    extra_headers: &'a [(String, String)],
) -> Vec<&'a str> {
    let mut secrets = Vec::new();
    for candidate in [resolved_key, static_key].into_iter().flatten() {
        let trimmed = candidate.trim();
        if !trimmed.is_empty() && !secrets.contains(&trimmed) {
            secrets.push(trimmed);
        }
    }
    for (name, value) in extra_headers {
        if is_sensitive_header_name(name) {
            let trimmed = value.trim();
            if !trimmed.is_empty() && !secrets.contains(&trimmed) {
                secrets.push(trimmed);
            }
        }
    }
    secrets
}

/// Scrub every non-empty secret substring out of `text`.
#[must_use]
pub(crate) fn redact_secrets(text: &str, secrets: &[&str]) -> String {
    let mut out = text.to_owned();
    for secret in secrets {
        let trimmed = secret.trim();
        if !trimmed.is_empty() {
            out = out.replace(trimmed, "<redacted>");
        }
    }
    out
}

/// Resolve an effective credential from an optional dynamic [`BearerResolver`]
/// (taking precedence when it returns a non-empty token) or a static fallback key.
pub(crate) fn resolve_credential(
    resolver: Option<&BearerResolver>,
    static_key: Option<&str>,
) -> Result<Option<String>, VoiceError> {
    if let Some(resolver_fn) = resolver {
        if let Some(token) = resolver_fn()? {
            let trimmed = token.trim();
            if !trimmed.is_empty() {
                return Ok(Some(trimmed.to_owned()));
            }
        }
    }
    Ok(static_key
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned))
}

fn redirect_rejected_error(status: u16) -> VoiceError {
    VoiceError::Llm(format!(
        "LLM endpoint redirected with HTTP {status}; redirects are disabled to protect credentials"
    ))
}

fn sanitize_http_error(url: &str, status: u16, body_snippet: &str, secrets: &[&str]) -> VoiceError {
    let safe_url = redact_secrets(url, secrets);
    let safe_snippet = redact_secrets(body_snippet.trim(), secrets);
    if matches!(status, 401 | 403) {
        if safe_snippet.is_empty() {
            return VoiceError::Llm(format!(
                "LLM endpoint {safe_url} rejected credentials with HTTP {status}"
            ));
        }
        return VoiceError::Llm(format!(
            "LLM endpoint {safe_url} rejected credentials with HTTP {status}: {safe_snippet}"
        ));
    }
    VoiceError::Llm(format!(
        "LLM endpoint {safe_url} returned HTTP {status}: {safe_snippet}"
    ))
}

/// Streaming [`Read`] adapter backed by a background `ureq` reader thread that
/// yields `ErrorKind::TimedOut` every [`SSE_CANCEL_POLL_INTERVAL`] when idle so
/// callers can poll [`CancelToken`] and enforce an overall idle deadline without `tokio`.
pub(crate) struct CancellableSseReader {
    rx: Receiver<io::Result<Vec<u8>>>,
    buf: Vec<u8>,
    offset: usize,
    poll_interval: Duration,
}

impl Read for CancellableSseReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        if self.offset < self.buf.len() {
            let available = &self.buf[self.offset..];
            let count = available.len().min(out.len());
            out[..count].copy_from_slice(&available[..count]);
            self.offset += count;
            if self.offset >= self.buf.len() {
                self.buf.clear();
                self.offset = 0;
            }
            return Ok(count);
        }

        match self.rx.recv_timeout(self.poll_interval) {
            Ok(Ok(chunk)) => {
                if chunk.is_empty() {
                    return Ok(0);
                }
                let count = chunk.len().min(out.len());
                out[..count].copy_from_slice(&chunk[..count]);
                if count < chunk.len() {
                    self.buf = chunk;
                    self.offset = count;
                }
                Ok(count)
            }
            Ok(Err(err)) => Err(err),
            Err(RecvTimeoutError::Timeout) => {
                Err(io::Error::new(ErrorKind::TimedOut, "SSE read poll timeout"))
            }
            Err(RecvTimeoutError::Disconnected) => Ok(0),
        }
    }
}

/// POST a JSON request to an SSE endpoint with `.redirects(0)`, defensive `3xx`
/// rejection, bounded connect/write/read timeouts, secret redaction, and
/// sub-second cancel polling during both header wait and body streaming.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(crate) fn post_sse_cancellable(
    url: &str,
    headers: Vec<(String, String)>,
    body: String,
    secrets: &[&str],
    connect_timeout: Duration,
    read_timeout: Duration,
    cancel: &CancelToken,
) -> Result<CancellableSseReader, VoiceError> {
    cancel.check()?;
    check_https_feature(url)?;

    let owned_url = url.to_owned();
    let owned_secrets: Vec<String> = secrets.iter().map(|s| (*s).to_owned()).collect();
    let cancel_worker = cancel.clone();
    let (header_tx, header_rx) = mpsc::sync_channel::<Result<(), VoiceError>>(1);
    let (body_tx, body_rx) = mpsc::sync_channel::<io::Result<Vec<u8>>>(16);

    let spawn_result = thread::Builder::new()
        .name("softwake-llm-sse".to_owned())
        .spawn(move || {
            let secret_refs: Vec<&str> = owned_secrets.iter().map(String::as_str).collect();
            let agent = ureq::AgentBuilder::new()
                .timeout_connect(connect_timeout)
                .timeout_write(DEFAULT_LLM_WRITE_TIMEOUT)
                .timeout_read(read_timeout)
                .redirects(0)
                .build();

            let mut request = agent.post(&owned_url);
            for (name, value) in &headers {
                request = request.set(name, value);
            }

            let response = match request.send_string(&body) {
                Ok(resp) => {
                    let status = resp.status();
                    if (300..400).contains(&status) {
                        let _ = header_tx.send(Err(redirect_rejected_error(status)));
                        return;
                    }
                    resp
                }
                Err(ureq::Error::Status(status, resp)) => {
                    if (300..400).contains(&status) {
                        let _ = header_tx.send(Err(redirect_rejected_error(status)));
                        return;
                    }
                    let snippet: String = resp
                        .into_string()
                        .unwrap_or_default()
                        .chars()
                        .take(MAX_ERROR_SNIPPET_CHARS)
                        .collect();
                    let _ = header_tx.send(Err(sanitize_http_error(
                        &owned_url,
                        status,
                        &snippet,
                        &secret_refs,
                    )));
                    return;
                }
                Err(ureq::Error::Transport(err)) => {
                    let mapped = if err.kind() == ureq::ErrorKind::TooManyRedirects {
                        redirect_rejected_error(302)
                    } else {
                        let safe_url = redact_secrets(&owned_url, &secret_refs);
                        let safe_err = redact_secrets(&err.to_string(), &secret_refs);
                        VoiceError::Llm(format!(
                            "failed to reach LLM endpoint {safe_url}: {safe_err}"
                        ))
                    };
                    let _ = header_tx.send(Err(mapped));
                    return;
                }
            };

            if cancel_worker.is_cancelled() || header_tx.send(Ok(())).is_err() {
                return;
            }

            let mut reader = response.into_reader();
            let mut scratch = [0u8; 4096];
            loop {
                if cancel_worker.is_cancelled() {
                    break;
                }
                match reader.read(&mut scratch) {
                    Ok(0) => break,
                    Ok(n) => {
                        if cancel_worker.is_cancelled()
                            || body_tx.send(Ok(scratch[..n].to_vec())).is_err()
                        {
                            break;
                        }
                    }
                    Err(err) if err.kind() == ErrorKind::Interrupted => {}
                    Err(err) => {
                        if !cancel_worker.is_cancelled() {
                            let _ = body_tx.send(Err(err));
                        }
                        break;
                    }
                }
            }
        });

    if let Err(err) = spawn_result {
        return Err(VoiceError::Llm(format!(
            "failed to spawn LLM SSE reader thread: {err}"
        )));
    }

    let header_deadline = Instant::now() + connect_timeout.saturating_add(read_timeout);
    loop {
        cancel.check()?;
        match header_rx.recv_timeout(SSE_CANCEL_POLL_INTERVAL) {
            Ok(Ok(())) => {
                return Ok(CancellableSseReader {
                    rx: body_rx,
                    buf: Vec::new(),
                    offset: 0,
                    poll_interval: SSE_CANCEL_POLL_INTERVAL,
                });
            }
            Ok(Err(err)) => return Err(err),
            Err(RecvTimeoutError::Timeout) => {
                cancel.check()?;
                if Instant::now() >= header_deadline {
                    let safe_url = redact_secrets(url, secrets);
                    return Err(VoiceError::Llm(format!(
                        "LLM endpoint {safe_url} timed out waiting for response headers"
                    )));
                }
            }
            Err(RecvTimeoutError::Disconnected) => {
                cancel.check()?;
                return Err(VoiceError::Llm(
                    "LLM SSE request worker exited before delivering headers".to_owned(),
                ));
            }
        }
    }
}

/// Read one line from a [`BufRead`] stream while polling [`CancelToken`] on
/// `TimedOut` / `WouldBlock` and enforcing an overall `idle_timeout` without
/// losing partial line data across poll intervals.
///
/// Returns `Ok(true)` when a line was read into `line`, or `Ok(false)` on clean EOF.
pub(crate) fn read_line_cancellable<R: BufRead>(
    reader: &mut R,
    line: &mut String,
    cancel: &CancelToken,
    last_activity: &mut Instant,
    idle_timeout: Duration,
    secrets: &[&str],
) -> Result<bool, VoiceError> {
    line.clear();
    loop {
        cancel.check()?;
        match reader.read_line(line) {
            Ok(0) => return Ok(!line.is_empty()),
            Ok(_) => {
                *last_activity = Instant::now();
                return Ok(true);
            }
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::TimedOut | ErrorKind::WouldBlock | ErrorKind::Interrupted
                ) =>
            {
                cancel.check()?;
                if last_activity.elapsed() >= idle_timeout {
                    return Err(VoiceError::Llm(format!(
                        "SSE stream timed out after {} ms without data",
                        idle_timeout.as_millis()
                    )));
                }
            }
            Err(err) => {
                cancel.check()?;
                let safe_err = redact_secrets(&err.to_string(), secrets);
                return Err(VoiceError::Llm(format!("SSE read error: {safe_err}")));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{self, BufReader, ErrorKind, Read};
    use std::time::{Duration, Instant};

    use super::{
        collect_secrets, debug_redacted_headers, is_sensitive_header_name, read_line_cancellable,
        redact_secrets,
    };
    use crate::traits::{CancelToken, VoiceError};

    struct TimeoutThenDataReader {
        chunks: Vec<Result<&'static [u8], ErrorKind>>,
        idx: usize,
    }

    impl Read for TimeoutThenDataReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.idx >= self.chunks.len() {
                return Ok(0);
            }
            let item = self.chunks[self.idx];
            self.idx += 1;
            match item {
                Ok(bytes) => {
                    let n = bytes.len().min(buf.len());
                    buf[..n].copy_from_slice(&bytes[..n]);
                    Ok(n)
                }
                Err(kind) => Err(io::Error::new(kind, "poll")),
            }
        }
    }

    #[test]
    fn read_line_cancellable_preserves_partial_line_across_timeouts() {
        let reader = TimeoutThenDataReader {
            chunks: vec![
                Ok(b"data: {\"hello\":"),
                Err(ErrorKind::TimedOut),
                Err(ErrorKind::WouldBlock),
                Ok(b"\"world\"}\n"),
            ],
            idx: 0,
        };
        let mut buf_reader = BufReader::new(reader);
        let cancel = CancelToken::new();
        let mut last_activity = Instant::now();
        let mut line = String::new();

        let got = read_line_cancellable(
            &mut buf_reader,
            &mut line,
            &cancel,
            &mut last_activity,
            Duration::from_secs(5),
            &[],
        )
        .expect("read line");
        assert!(got);
        assert_eq!(line, "data: {\"hello\":\"world\"}\n");

        let eof = read_line_cancellable(
            &mut buf_reader,
            &mut line,
            &cancel,
            &mut last_activity,
            Duration::from_secs(5),
            &[],
        )
        .expect("eof");
        assert!(!eof);
    }

    #[test]
    fn read_line_cancellable_enforces_idle_timeout() {
        let reader = TimeoutThenDataReader {
            chunks: vec![Err(ErrorKind::TimedOut)],
            idx: 0,
        };
        let mut buf_reader = BufReader::new(reader);
        let cancel = CancelToken::new();
        let mut last_activity = Instant::now();
        let mut line = String::new();

        let err = read_line_cancellable(
            &mut buf_reader,
            &mut line,
            &cancel,
            &mut last_activity,
            Duration::ZERO,
            &[],
        )
        .expect_err("must time out");
        assert!(matches!(err, VoiceError::Llm(msg) if msg.contains("timed out")));
    }

    #[test]
    fn redaction_scrubs_secrets_and_sensitive_headers() {
        assert!(is_sensitive_header_name("Authorization"));
        assert!(is_sensitive_header_name("x-api-key"));
        assert!(is_sensitive_header_name("X-Goog-Api-Key"));
        assert!(!is_sensitive_header_name("HTTP-Referer"));
        assert!(!is_sensitive_header_name("X-Title"));

        let extra = vec![
            ("HTTP-Referer".to_owned(), "https://softwake.app".to_owned()),
            ("X-Api-Key".to_owned(), "sk-extra-secret".to_owned()),
        ];
        let debug_pairs = debug_redacted_headers(&extra);
        assert_eq!(
            debug_pairs,
            vec![
                ("HTTP-Referer", "https://softwake.app"),
                ("X-Api-Key", "<redacted>"),
            ]
        );

        let secrets = collect_secrets(Some("tok-live-123"), Some("sk-static-456"), &extra);
        let redacted = redact_secrets(
            "auth failed with tok-live-123 and sk-static-456 and sk-extra-secret",
            &secrets,
        );
        assert!(!redacted.contains("tok-live-123"));
        assert!(!redacted.contains("sk-static-456"));
        assert!(!redacted.contains("sk-extra-secret"));
    }
}
