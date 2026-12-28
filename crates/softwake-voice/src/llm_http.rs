//! Shared HTTP/1.1 + SSE transport hardening and cancel-polling helpers for LLM clients.
//!
//! Provides:
//! - Safe `std::net::TcpStream` + optional `rustls`/`webpki-roots` HTTP/1.1 streaming
//!   transport with zero `tokio` and zero `unsafe`.
//! - Defensive `3xx` status rejection without ever following redirects so API keys and
//!   Bearer tokens are never leaked to redirect targets.
//! - Sub-second cancellation responsiveness (`< 500 ms`) during BOTH slow response-header
//!   wait AND SSE body streaming: the worker holds a shared `TcpStream` handle for immediate
//!   `shutdown(Shutdown::Both)` on cancel plus `50 ms` socket read-timeout polling bounded by
//!   the full `read_timeout` deadline so slow cloud LLM TTFT (`> 200 ms`, up to `read_timeout`)
//!   succeeds cleanly while cancelled workers terminate immediately instead of leaking threads.
//! - Explicit `#[cfg(not(feature = "https"))]` guard with an actionable error.
//! - Secret redaction helpers for `Debug` formatting and HTTP/transport errors.

use std::fmt::Write as _;
use std::io::{self, BufRead, ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use socket2::{Domain, Protocol, Socket, Type};
use url::Url;

use crate::traits::{CancelToken, VoiceError};

/// Dynamic per-request credential resolver (e.g. auto-refreshing xAI OAuth bearer tokens).
pub type BearerResolver = Arc<dyn Fn() -> Result<Option<String>, VoiceError> + Send + Sync>;

/// Poll cadence used while waiting on HTTP headers or SSE body reads so
/// [`CancelToken`] cancellation aborts in well under `250 ms`.
pub(crate) const SSE_CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Socket `SO_RCVTIMEO` poll slice so blocked socket reads re-check cancellation
/// promptly even before/without `shutdown(Shutdown::Both)`, while preserving full
/// multi-second cloud TTFT up to `read_timeout`.
const SOCKET_READ_POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Maximum poll slice while waiting for a non-blocking TCP `connect()` handshake
/// to complete or observe cancellation.
const CONNECT_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// Initial short poll slice for non-blocking TCP connect so local loopback handshakes
/// settle in `< 2 ms` while blackholed connections quickly back off to `25 ms`.
const INITIAL_CONNECT_POLL_INTERVAL: Duration = Duration::from_millis(1);

/// Bounded wait used by `cleanup_worker` to join the `softwake-llm-sse` thread after
/// cancellation/timeout without hanging indefinitely on an unresponsive OS DNS resolver.
const CLEANUP_JOIN_TIMEOUT: Duration = Duration::from_millis(400);

/// Default socket write timeout for outbound LLM HTTP requests.
pub(crate) const DEFAULT_LLM_WRITE_TIMEOUT: Duration = Duration::from_secs(15);

/// Maximum error response snippet length included in [`VoiceError::Llm`].
const MAX_ERROR_SNIPPET_CHARS: usize = 256;

/// Maximum raw HTTP response header block size (`64 KiB`).
const MAX_RESPONSE_HEADER_BYTES: usize = 64 * 1024;

/// Maximum error response body bytes read for diagnostics (`4 KiB`).
const MAX_ERROR_BODY_BYTES: usize = 4096;

/// Maximum time spent reading an error response body snippet.
const MAX_ERROR_BODY_READ_TIMEOUT: Duration = Duration::from_secs(2);

/// Maximum single chunk-size header line length in chunked transfer encoding.
const MAX_CHUNK_LINE_BYTES: usize = 4096;

#[cfg(test)]
thread_local! {
    static TEST_WORKER_EXIT_HOOK: std::cell::RefCell<Option<mpsc::Sender<()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn install_worker_exit_hook() -> mpsc::Receiver<()> {
    let (tx, rx) = mpsc::channel();
    TEST_WORKER_EXIT_HOOK.with(|cell| {
        *cell.borrow_mut() = Some(tx);
    });
    rx
}

#[cfg(test)]
fn take_test_worker_exit_hook() -> Option<mpsc::Sender<()>> {
    TEST_WORKER_EXIT_HOOK.with(|cell| cell.borrow_mut().take())
}

/// Service domain used to classify transport and HTTP errors into the appropriate
/// [`VoiceError`] variant (`Llm`, `Stt`, or `Tts`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HttpErrorKind {
    Llm,
    Stt,
    Tts,
}

impl HttpErrorKind {
    const fn label(self) -> &'static str {
        match self {
            Self::Llm => "LLM",
            Self::Stt => "STT",
            Self::Tts => "TTS",
        }
    }

    const fn thread_name(self) -> &'static str {
        match self {
            Self::Llm => "softwake-llm-sse",
            Self::Stt => "softwake-stt-http",
            Self::Tts => "softwake-tts-http",
        }
    }

    fn make_error(self, msg: String) -> VoiceError {
        match self {
            Self::Llm => VoiceError::Llm(msg),
            Self::Stt => VoiceError::Stt(msg),
            Self::Tts => VoiceError::Tts(msg),
        }
    }
}

struct WorkerExitGuard {
    done: Arc<(Mutex<bool>, Condvar)>,
    #[cfg(test)]
    exit_tx: Option<mpsc::Sender<()>>,
}

impl Drop for WorkerExitGuard {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.done;
        {
            let mut finished = lock.lock().unwrap_or_else(PoisonError::into_inner);
            *finished = true;
        }
        cvar.notify_all();
        #[cfg(test)]
        if let Some(tx) = self.exit_tx.take() {
            let _ = tx.send(());
        }
    }
}

fn wait_for_worker_done(done: &(Mutex<bool>, Condvar), timeout: Duration) -> bool {
    let (lock, cvar) = done;
    let deadline = Instant::now() + timeout;
    let mut finished = lock.lock().unwrap_or_else(PoisonError::into_inner);
    while !*finished {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return false;
        }
        let (next, _) = cvar
            .wait_timeout(finished, remaining)
            .unwrap_or_else(PoisonError::into_inner);
        finished = next;
    }
    true
}

/// Guard `https://` requests when compiled without the `https` crate feature.
#[allow(clippy::unnecessary_wraps)]
pub(crate) fn check_https_feature_for(url: &str, kind: HttpErrorKind) -> Result<(), VoiceError> {
    #[cfg(not(feature = "https"))]
    if url.trim().to_ascii_lowercase().starts_with("https://") {
        let label = kind.label();
        return Err(kind.make_error(format!(
            "HTTPS {label} endpoints require TLS support; rebuild with `--features https` (or `xai-s2s`/`local-full`)"
        )));
    }
    #[cfg(feature = "https")]
    let _ = (url, kind);
    Ok(())
}

/// Guard `https://` LLM requests when compiled without the `https` crate feature.
#[allow(clippy::unnecessary_wraps, dead_code)]
pub(crate) fn check_https_feature(url: &str) -> Result<(), VoiceError> {
    check_https_feature_for(url, HttpErrorKind::Llm)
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
            | "xi-api-key"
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

fn redirect_rejected_error(status: u16, kind: HttpErrorKind) -> VoiceError {
    let label = kind.label();
    kind.make_error(format!(
        "{label} endpoint redirected with HTTP {status}; redirects are disabled to protect credentials"
    ))
}

fn sanitize_http_error(
    url: &str,
    status: u16,
    body_snippet: &str,
    secrets: &[&str],
    kind: HttpErrorKind,
) -> VoiceError {
    let label = kind.label();
    let safe_url = redact_secrets(url, secrets);
    let safe_snippet = redact_secrets(body_snippet.trim(), secrets);
    if matches!(status, 401 | 403) {
        if safe_snippet.is_empty() {
            return kind.make_error(format!(
                "{label} endpoint {safe_url} rejected credentials with HTTP {status}"
            ));
        }
        return kind.make_error(format!(
            "{label} endpoint {safe_url} rejected credentials with HTTP {status}: {safe_snippet}"
        ));
    }
    kind.make_error(format!(
        "{label} endpoint {safe_url} returned HTTP {status}: {safe_snippet}"
    ))
}

#[derive(Default)]
struct SharedSocket {
    stream: Option<TcpStream>,
    closed: bool,
}

fn register_socket(slot: &Arc<Mutex<SharedSocket>>, stream: TcpStream) -> bool {
    let mut guard = slot.lock().unwrap_or_else(PoisonError::into_inner);
    if guard.closed {
        return false;
    }
    guard.stream = Some(stream);
    true
}

fn shutdown_socket(slot: &Arc<Mutex<SharedSocket>>) -> bool {
    let stream = {
        let mut guard = slot.lock().unwrap_or_else(PoisonError::into_inner);
        guard.closed = true;
        guard.stream.take()
    };
    if let Some(sock) = stream {
        let _ = sock.shutdown(Shutdown::Both);
        true
    } else {
        false
    }
}

fn is_retryable_io(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        ErrorKind::TimedOut | ErrorKind::WouldBlock | ErrorKind::Interrupted
    )
}

fn is_aborted(cancel: &CancelToken, aborted: &AtomicBool) -> bool {
    cancel.is_cancelled() || aborted.load(Ordering::Acquire)
}

#[cfg(feature = "https")]
fn tls_client_config() -> &'static Arc<rustls::ClientConfig> {
    static TLS_CONFIG: std::sync::OnceLock<Arc<rustls::ClientConfig>> = std::sync::OnceLock::new();
    TLS_CONFIG.get_or_init(|| {
        let root_store =
            rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let mut cfg = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .expect("rustls ring crypto provider supports safe TLS versions")
        .with_root_certificates(root_store)
        .with_no_client_auth();
        // Force HTTP/1.1 negotiation since this transport speaks HTTP/1.1 framing.
        cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        Arc::new(cfg)
    })
}

enum HttpTransport {
    Plain(TcpStream),
    #[cfg(feature = "https")]
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>),
}

impl Read for HttpTransport {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(stream) => stream.read(buf),
            #[cfg(feature = "https")]
            Self::Tls(stream) => stream.read(buf),
        }
    }
}

impl Write for HttpTransport {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(stream) => stream.write(buf),
            #[cfg(feature = "https")]
            Self::Tls(stream) => stream.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(stream) => stream.flush(),
            #[cfg(feature = "https")]
            Self::Tls(stream) => stream.flush(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BodyFraming {
    Chunked,
    ContentLength(u64),
    Eof,
}

struct ParsedHeaders {
    status: u16,
    framing: BodyFraming,
    content_type: Option<String>,
}

struct PrefixedTransport<'a> {
    prefix: Vec<u8>,
    offset: usize,
    inner: &'a mut HttpTransport,
}

impl<'a> PrefixedTransport<'a> {
    fn new(prefix: Vec<u8>, inner: &'a mut HttpTransport) -> Self {
        Self {
            prefix,
            offset: 0,
            inner,
        }
    }

    fn read_cancellable(
        &mut self,
        out: &mut [u8],
        cancel: &CancelToken,
        aborted: &AtomicBool,
        idle_timeout: Duration,
    ) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        if self.offset < self.prefix.len() {
            let available = &self.prefix[self.offset..];
            let count = available.len().min(out.len());
            out[..count].copy_from_slice(&available[..count]);
            self.offset += count;
            if self.offset >= self.prefix.len() {
                self.prefix.clear();
                self.offset = 0;
            }
            return Ok(count);
        }

        let mut last_activity = Instant::now();
        loop {
            if is_aborted(cancel, aborted) {
                return Err(io::Error::new(ErrorKind::Interrupted, "request cancelled"));
            }
            match self.inner.read(out) {
                Ok(n) => return Ok(n),
                Err(err) if is_retryable_io(&err) => {
                    if is_aborted(cancel, aborted) {
                        return Err(io::Error::new(ErrorKind::Interrupted, "request cancelled"));
                    }
                    if last_activity.elapsed() >= idle_timeout {
                        return Err(io::Error::new(
                            ErrorKind::TimedOut,
                            "HTTP body read idle timeout",
                        ));
                    }
                }
                Err(err) => {
                    if is_aborted(cancel, aborted) {
                        return Err(io::Error::new(ErrorKind::Interrupted, "request cancelled"));
                    }
                    let _ = &mut last_activity;
                    return Err(err);
                }
            }
        }
    }

    fn read_line_crlf(
        &mut self,
        cancel: &CancelToken,
        aborted: &AtomicBool,
        idle_timeout: Duration,
    ) -> io::Result<Option<String>> {
        let mut line = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            let n = self.read_cancellable(&mut byte, cancel, aborted, idle_timeout)?;
            if n == 0 {
                if line.is_empty() {
                    return Ok(None);
                }
                return Err(io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "unexpected EOF while reading chunked HTTP header line",
                ));
            }
            line.push(byte[0]);
            if line.len() > MAX_CHUNK_LINE_BYTES {
                return Err(io::Error::new(
                    ErrorKind::InvalidData,
                    "HTTP chunked header line exceeded size limit",
                ));
            }
            if byte[0] == b'\n' {
                if line.ends_with(b"\r\n") {
                    line.truncate(line.len() - 2);
                } else {
                    line.pop();
                }
                return Ok(Some(String::from_utf8_lossy(&line).into_owned()));
            }
        }
    }
}

fn write_all_cancellable<W: Write>(
    writer: &mut W,
    mut data: &[u8],
    cancel: &CancelToken,
    aborted: &AtomicBool,
    deadline: Instant,
) -> io::Result<()> {
    while !data.is_empty() {
        if is_aborted(cancel, aborted) {
            return Err(io::Error::new(ErrorKind::Interrupted, "request cancelled"));
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                ErrorKind::TimedOut,
                "timed out writing HTTP request",
            ));
        }
        match writer.write(data) {
            Ok(0) => {
                return Err(io::Error::new(
                    ErrorKind::WriteZero,
                    "failed to write HTTP request bytes",
                ));
            }
            Ok(n) => data = &data[n..],
            Err(err) if is_retryable_io(&err) => {}
            Err(err) => return Err(err),
        }
    }
    loop {
        if is_aborted(cancel, aborted) {
            return Err(io::Error::new(ErrorKind::Interrupted, "request cancelled"));
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                ErrorKind::TimedOut,
                "timed out flushing HTTP request",
            ));
        }
        match writer.flush() {
            Ok(()) => return Ok(()),
            Err(err) if is_retryable_io(&err) => {}
            Err(err) => return Err(err),
        }
    }
}

fn parse_response_headers(raw: &[u8]) -> Result<ParsedHeaders, String> {
    let text = std::str::from_utf8(raw).map_err(|_| "invalid UTF-8 in HTTP response headers")?;
    let mut lines = text.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| "empty HTTP response status line".to_owned())?;

    let mut parts = status_line.split_whitespace();
    let version = parts
        .next()
        .ok_or_else(|| format!("malformed HTTP status line: {status_line}"))?;
    if !version.starts_with("HTTP/1.") {
        return Err(format!("unsupported HTTP response version: {version}"));
    }
    let status_str = parts
        .next()
        .ok_or_else(|| format!("missing HTTP status code in: {status_line}"))?;
    let status: u16 = status_str
        .parse()
        .map_err(|_| format!("invalid HTTP status code: {status_str}"))?;

    let mut is_chunked = false;
    let mut content_length: Option<u64> = None;
    let mut content_type: Option<String> = None;

    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some((name, value)) = line.split_once(':') {
            let trimmed_name = name.trim();
            let trimmed_val = value.trim();
            if trimmed_name.eq_ignore_ascii_case("transfer-encoding") {
                if trimmed_val
                    .split(',')
                    .any(|token| token.trim().eq_ignore_ascii_case("chunked"))
                {
                    is_chunked = true;
                }
            } else if trimmed_name.eq_ignore_ascii_case("content-length")
                && content_length.is_none()
            {
                if let Ok(len) = trimmed_val.parse::<u64>() {
                    content_length = Some(len);
                }
            } else if trimmed_name.eq_ignore_ascii_case("content-type") && content_type.is_none() {
                content_type = Some(trimmed_val.to_owned());
            }
        }
    }

    let framing = if is_chunked {
        BodyFraming::Chunked
    } else if let Some(len) = content_length {
        BodyFraming::ContentLength(len)
    } else {
        BodyFraming::Eof
    };

    Ok(ParsedHeaders {
        status,
        framing,
        content_type,
    })
}

fn read_response_headers_cancellable(
    transport: &mut HttpTransport,
    cancel: &CancelToken,
    aborted: &AtomicBool,
    deadline: Instant,
) -> Result<(ParsedHeaders, Vec<u8>), io::Error> {
    let mut buf = Vec::with_capacity(1024);
    let mut scratch = [0u8; 2048];

    loop {
        if let Some(header_end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let parsed = parse_response_headers(&buf[..header_end])
                .map_err(|msg| io::Error::new(ErrorKind::InvalidData, msg))?;
            let leftover = buf[header_end + 4..].to_vec();
            // Skip interim 1xx informational responses (e.g. `100 Continue`).
            if (100..200).contains(&parsed.status) {
                buf = leftover;
                continue;
            }
            return Ok((parsed, leftover));
        }

        if is_aborted(cancel, aborted) {
            return Err(io::Error::new(ErrorKind::Interrupted, "request cancelled"));
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(
                ErrorKind::TimedOut,
                "timed out waiting for HTTP response headers",
            ));
        }

        match transport.read(&mut scratch) {
            Ok(0) => {
                return Err(io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "connection closed before HTTP response headers completed",
                ));
            }
            Ok(n) => {
                if buf.len().saturating_add(n) > MAX_RESPONSE_HEADER_BYTES {
                    return Err(io::Error::new(
                        ErrorKind::InvalidData,
                        "HTTP response headers exceeded 64 KiB limit",
                    ));
                }
                buf.extend_from_slice(&scratch[..n]);
            }
            Err(err) if is_retryable_io(&err) => {
                if is_aborted(cancel, aborted) {
                    return Err(io::Error::new(ErrorKind::Interrupted, "request cancelled"));
                }
            }
            Err(err) => return Err(err),
        }
    }
}

fn read_error_body_snippet(
    reader: &mut PrefixedTransport<'_>,
    framing: BodyFraming,
    cancel: &CancelToken,
    aborted: &AtomicBool,
    read_timeout: Duration,
) -> String {
    let snippet_timeout = read_timeout.min(MAX_ERROR_BODY_READ_TIMEOUT);
    let mut collected = Vec::new();
    let mut scratch = [0u8; 1024];

    match framing {
        BodyFraming::Eof => {
            while collected.len() < MAX_ERROR_BODY_BYTES {
                let to_read = (MAX_ERROR_BODY_BYTES - collected.len()).min(scratch.len());
                match reader.read_cancellable(
                    &mut scratch[..to_read],
                    cancel,
                    aborted,
                    snippet_timeout,
                ) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => collected.extend_from_slice(&scratch[..n]),
                }
            }
        }
        BodyFraming::ContentLength(mut remaining) => {
            while remaining > 0 && collected.len() < MAX_ERROR_BODY_BYTES {
                let max_bytes = usize::try_from(remaining).unwrap_or(usize::MAX);
                let to_read = (MAX_ERROR_BODY_BYTES - collected.len())
                    .min(scratch.len())
                    .min(max_bytes);
                match reader.read_cancellable(
                    &mut scratch[..to_read],
                    cancel,
                    aborted,
                    snippet_timeout,
                ) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        collected.extend_from_slice(&scratch[..n]);
                        remaining = remaining.saturating_sub(n as u64);
                    }
                }
            }
        }
        BodyFraming::Chunked => {
            while collected.len() < MAX_ERROR_BODY_BYTES {
                let Ok(Some(size_line)) = reader.read_line_crlf(cancel, aborted, snippet_timeout)
                else {
                    break;
                };
                let size_hex = size_line.split(';').next().unwrap_or("").trim();
                let Ok(mut chunk_rem) = usize::from_str_radix(size_hex, 16) else {
                    break;
                };
                if chunk_rem == 0 {
                    break;
                }
                while chunk_rem > 0 && collected.len() < MAX_ERROR_BODY_BYTES {
                    let to_read = (MAX_ERROR_BODY_BYTES - collected.len())
                        .min(scratch.len())
                        .min(chunk_rem);
                    match reader.read_cancellable(
                        &mut scratch[..to_read],
                        cancel,
                        aborted,
                        snippet_timeout,
                    ) {
                        Ok(0) | Err(_) => {
                            return String::from_utf8_lossy(&collected)
                                .chars()
                                .take(MAX_ERROR_SNIPPET_CHARS)
                                .collect();
                        }
                        Ok(n) => {
                            collected.extend_from_slice(&scratch[..n]);
                            chunk_rem -= n;
                        }
                    }
                }
                if chunk_rem == 0 {
                    let _ = reader.read_line_crlf(cancel, aborted, snippet_timeout);
                }
            }
        }
    }

    String::from_utf8_lossy(&collected)
        .chars()
        .take(MAX_ERROR_SNIPPET_CHARS)
        .collect()
}

fn send_body_item(
    tx: &SyncSender<io::Result<Vec<u8>>>,
    mut item: io::Result<Vec<u8>>,
    cancel: &CancelToken,
    aborted: &AtomicBool,
) -> bool {
    loop {
        if is_aborted(cancel, aborted) {
            return false;
        }
        match tx.try_send(item) {
            Ok(()) => return true,
            Err(TrySendError::Disconnected(_)) => return false,
            Err(TrySendError::Full(returned)) => {
                item = returned;
                thread::sleep(Duration::from_millis(5));
            }
        }
    }
}

#[allow(clippy::too_many_lines)]
fn stream_http_body(
    reader: &mut PrefixedTransport<'_>,
    framing: BodyFraming,
    body_tx: &SyncSender<io::Result<Vec<u8>>>,
    cancel: &CancelToken,
    aborted: &AtomicBool,
    read_timeout: Duration,
) {
    let mut scratch = [0u8; 4096];

    match framing {
        BodyFraming::Eof => loop {
            if is_aborted(cancel, aborted) {
                return;
            }
            match reader.read_cancellable(&mut scratch, cancel, aborted, read_timeout) {
                Ok(0) => return,
                Ok(n) => {
                    if !send_body_item(body_tx, Ok(scratch[..n].to_vec()), cancel, aborted) {
                        return;
                    }
                }
                Err(err) => {
                    if !is_aborted(cancel, aborted) {
                        let _ = send_body_item(body_tx, Err(err), cancel, aborted);
                    }
                    return;
                }
            }
        },
        BodyFraming::ContentLength(mut remaining) => {
            while remaining > 0 {
                if is_aborted(cancel, aborted) {
                    return;
                }
                let max_bytes = usize::try_from(remaining).unwrap_or(usize::MAX);
                let to_read = scratch.len().min(max_bytes);
                match reader.read_cancellable(
                    &mut scratch[..to_read],
                    cancel,
                    aborted,
                    read_timeout,
                ) {
                    Ok(0) => {
                        if !is_aborted(cancel, aborted) {
                            let _ = send_body_item(
                                body_tx,
                                Err(io::Error::new(
                                    ErrorKind::UnexpectedEof,
                                    "HTTP response ended before Content-Length bytes arrived",
                                )),
                                cancel,
                                aborted,
                            );
                        }
                        return;
                    }
                    Ok(n) => {
                        remaining = remaining.saturating_sub(n as u64);
                        if !send_body_item(body_tx, Ok(scratch[..n].to_vec()), cancel, aborted) {
                            return;
                        }
                    }
                    Err(err) => {
                        if !is_aborted(cancel, aborted) {
                            let _ = send_body_item(body_tx, Err(err), cancel, aborted);
                        }
                        return;
                    }
                }
            }
        }
        BodyFraming::Chunked => loop {
            if is_aborted(cancel, aborted) {
                return;
            }
            let size_line = match reader.read_line_crlf(cancel, aborted, read_timeout) {
                Ok(Some(line)) => line,
                Ok(None) => return,
                Err(err) => {
                    if !is_aborted(cancel, aborted) {
                        let _ = send_body_item(body_tx, Err(err), cancel, aborted);
                    }
                    return;
                }
            };
            let size_hex = size_line.split(';').next().unwrap_or("").trim();
            let Ok(mut chunk_rem) = usize::from_str_radix(size_hex, 16) else {
                if !is_aborted(cancel, aborted) {
                    let _ = send_body_item(
                        body_tx,
                        Err(io::Error::new(
                            ErrorKind::InvalidData,
                            format!("invalid HTTP chunk size: {size_hex}"),
                        )),
                        cancel,
                        aborted,
                    );
                }
                return;
            };
            if chunk_rem == 0 {
                // Consume optional trailers until empty line, then finish cleanly.
                while let Ok(Some(trailer)) = reader.read_line_crlf(cancel, aborted, read_timeout) {
                    if trailer.is_empty() {
                        break;
                    }
                }
                return;
            }

            while chunk_rem > 0 {
                if is_aborted(cancel, aborted) {
                    return;
                }
                let to_read = scratch.len().min(chunk_rem);
                match reader.read_cancellable(
                    &mut scratch[..to_read],
                    cancel,
                    aborted,
                    read_timeout,
                ) {
                    Ok(0) => {
                        if !is_aborted(cancel, aborted) {
                            let _ = send_body_item(
                                body_tx,
                                Err(io::Error::new(
                                    ErrorKind::UnexpectedEof,
                                    "unexpected EOF inside HTTP chunk body",
                                )),
                                cancel,
                                aborted,
                            );
                        }
                        return;
                    }
                    Ok(n) => {
                        chunk_rem -= n;
                        if !send_body_item(body_tx, Ok(scratch[..n].to_vec()), cancel, aborted) {
                            return;
                        }
                    }
                    Err(err) => {
                        if !is_aborted(cancel, aborted) {
                            let _ = send_body_item(body_tx, Err(err), cancel, aborted);
                        }
                        return;
                    }
                }
            }

            // Consume trailing `\r\n` after chunk payload.
            if let Err(err) = reader.read_line_crlf(cancel, aborted, read_timeout) {
                if !is_aborted(cancel, aborted) {
                    let _ = send_body_item(body_tx, Err(err), cancel, aborted);
                }
                return;
            }
        },
    }
}

fn build_http_request_bytes(
    parsed: &Url,
    headers: &[(String, String)],
    body: &[u8],
    kind: HttpErrorKind,
) -> Result<Vec<u8>, VoiceError> {
    let label = kind.label();
    let host_str = parsed
        .host_str()
        .ok_or_else(|| kind.make_error(format!("{label} endpoint URL is missing a host")))?;
    let default_port = if parsed.scheme().eq_ignore_ascii_case("https") {
        443
    } else {
        80
    };
    let host_header = match parsed.port() {
        Some(port) if port != default_port => format!("{host_str}:{port}"),
        _ => host_str.to_owned(),
    };

    let path = if parsed.path().is_empty() {
        "/"
    } else {
        parsed.path()
    };
    let target = match parsed.query() {
        Some(query) => format!("{path}?{query}"),
        None => path.to_owned(),
    };

    if target.contains(['\r', '\n']) || host_header.contains(['\r', '\n']) {
        return Err(kind.make_error(format!(
            "{label} endpoint URL contains illegal CR/LF characters"
        )));
    }

    let has_user_agent = headers
        .iter()
        .any(|(name, _)| name.trim().eq_ignore_ascii_case("user-agent"));

    let mut head = String::with_capacity(256);
    let _ = write!(
        head,
        "POST {target} HTTP/1.1\r\nHost: {host_header}\r\nConnection: close\r\nAccept-Encoding: identity\r\nContent-Length: {}\r\n",
        body.len()
    );
    if !has_user_agent {
        head.push_str("User-Agent: softwake/0.1\r\n");
    }

    for (name, value) in headers {
        let trimmed_name = name.trim();
        if trimmed_name.is_empty() {
            continue;
        }
        if trimmed_name.contains(['\r', '\n', ':']) || value.contains(['\r', '\n']) {
            return Err(kind.make_error(format!(
                "{label} request header contains illegal characters"
            )));
        }
        if trimmed_name.eq_ignore_ascii_case("host")
            || trimmed_name.eq_ignore_ascii_case("connection")
            || trimmed_name.eq_ignore_ascii_case("content-length")
            || trimmed_name.eq_ignore_ascii_case("transfer-encoding")
            || trimmed_name.eq_ignore_ascii_case("accept-encoding")
        {
            continue;
        }
        let _ = write!(head, "{trimmed_name}: {value}\r\n");
    }
    head.push_str("\r\n");

    let mut req = Vec::with_capacity(head.len().saturating_add(body.len()));
    req.extend_from_slice(head.as_bytes());
    req.extend_from_slice(body);
    Ok(req)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConnectPoll {
    Pending,
    Connected,
}

fn is_connect_in_progress(err: &io::Error) -> bool {
    if err.kind() == ErrorKind::WouldBlock {
        return true;
    }
    // Linux EINPROGRESS (115), macOS/BSD EINPROGRESS (36),
    // Windows WSAEWOULDBLOCK (10035) and WSAEINPROGRESS (10036).
    matches!(err.raw_os_error(), Some(36 | 115 | 10_035 | 10_036))
}

fn poll_connect_until_ready<F>(
    deadline: Instant,
    cancel: &CancelToken,
    aborted: &AtomicBool,
    mut poll_step: F,
) -> io::Result<()>
where
    F: FnMut() -> io::Result<ConnectPoll>,
{
    let mut poll_sleep = INITIAL_CONNECT_POLL_INTERVAL;
    loop {
        if is_aborted(cancel, aborted) {
            return Err(io::Error::new(ErrorKind::Interrupted, "request cancelled"));
        }
        match poll_step()? {
            ConnectPoll::Connected => return Ok(()),
            ConnectPoll::Pending => {}
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(ErrorKind::TimedOut, "TCP connect timed out"));
        }
        thread::sleep(poll_sleep.min(remaining));
        poll_sleep = poll_sleep.saturating_mul(2).min(CONNECT_POLL_INTERVAL);
    }
}

fn connect_addr_cancellable(
    addr: SocketAddr,
    deadline: Instant,
    cancel: &CancelToken,
    aborted: &AtomicBool,
) -> io::Result<TcpStream> {
    if is_aborted(cancel, aborted) {
        return Err(io::Error::new(ErrorKind::Interrupted, "request cancelled"));
    }
    if Instant::now() >= deadline {
        return Err(io::Error::new(ErrorKind::TimedOut, "TCP connect timed out"));
    }

    let socket = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))?;
    socket.set_nonblocking(true)?;

    match socket.connect(&addr.into()) {
        Ok(()) => {
            socket.set_nonblocking(false)?;
            return Ok(TcpStream::from(socket));
        }
        Err(err) if is_connect_in_progress(&err) => {}
        Err(err) => return Err(err),
    }

    // Keep the single SYN handshake in flight while polling for completion,
    // fast error (`ECONNREFUSED`), deadline expiry, or cancellation.
    // Dropping `socket` on cancel/error aborts the in-flight SYN immediately.
    poll_connect_until_ready(deadline, cancel, aborted, || {
        if let Some(err) = socket.take_error()? {
            return Err(err);
        }
        if socket.peer_addr().is_ok() {
            // Belt-and-suspenders SO_ERROR check on Linux/Windows before adopting socket.
            if let Some(err) = socket.take_error()? {
                return Err(err);
            }
            return Ok(ConnectPoll::Connected);
        }
        Ok(ConnectPoll::Pending)
    })?;

    socket.set_nonblocking(false)?;
    Ok(TcpStream::from(socket))
}

fn connect_tcp_cancellable(
    parsed: &Url,
    connect_timeout: Duration,
    cancel: &CancelToken,
    aborted: &AtomicBool,
) -> io::Result<TcpStream> {
    if is_aborted(cancel, aborted) {
        return Err(io::Error::new(ErrorKind::Interrupted, "request cancelled"));
    }
    let addrs = parsed.socket_addrs(|| None)?;
    if addrs.is_empty() {
        return Err(io::Error::new(
            ErrorKind::AddrNotAvailable,
            "endpoint resolved to zero socket addresses",
        ));
    }

    let deadline = Instant::now() + connect_timeout;
    let mut last_err = None;
    for addr in addrs {
        if is_aborted(cancel, aborted) {
            return Err(io::Error::new(ErrorKind::Interrupted, "request cancelled"));
        }
        if Instant::now() >= deadline {
            return Err(io::Error::new(ErrorKind::TimedOut, "TCP connect timed out"));
        }
        match connect_addr_cancellable(addr, deadline, cancel, aborted) {
            Ok(stream) => return Ok(stream),
            Err(err) => {
                if is_aborted(cancel, aborted) {
                    return Err(io::Error::new(ErrorKind::Interrupted, "request cancelled"));
                }
                last_err = Some(err);
            }
        }
    }

    Err(last_err.unwrap_or_else(|| io::Error::new(ErrorKind::NotConnected, "TCP connect failed")))
}

/// Streaming HTTP/1.1 response reader backed by a cancellable worker thread.
///
/// Yields `ErrorKind::TimedOut` every [`SSE_CANCEL_POLL_INTERVAL`] via [`Read`]
/// when idle so SSE line readers can poll [`CancelToken`] without `tokio`, and
/// exposes [`Self::next_chunk_cancellable`] and [`Self::read_bounded_body_cancellable`]
/// for binary PCM streaming (TTS) and bounded JSON responses (STT).
/// Dropping the reader shuts down the underlying TCP socket and joins the worker
/// thread cleanly so cancelled turns never leak threads.
pub(crate) struct CancellableHttpStream {
    rx: Option<Receiver<io::Result<Vec<u8>>>>,
    socket: Arc<Mutex<SharedSocket>>,
    aborted: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    buf: Vec<u8>,
    offset: usize,
    poll_interval: Duration,
    content_type: Option<String>,
}

/// Backward-compatible alias for LLM SSE callers.
pub(crate) type CancellableSseReader = CancellableHttpStream;

impl CancellableHttpStream {
    /// Return the parsed HTTP response `Content-Type` header value, if present.
    #[must_use]
    pub(crate) fn content_type(&self) -> Option<&str> {
        self.content_type.as_deref()
    }
    /// Receive the next raw body chunk from the streaming response while polling
    /// [`CancelToken`] and enforcing `idle_timeout`.
    ///
    /// Returns `Ok(Some(bytes))` for each non-empty chunk, or `Ok(None)` on clean EOF.
    pub(crate) fn next_chunk_cancellable(
        &mut self,
        cancel: &CancelToken,
        last_activity: &mut Instant,
        idle_timeout: Duration,
        secrets: &[&str],
        kind: HttpErrorKind,
    ) -> Result<Option<Vec<u8>>, VoiceError> {
        cancel.check()?;
        if self.offset < self.buf.len() {
            let tail = self.buf.split_off(self.offset);
            self.buf.clear();
            self.offset = 0;
            if !tail.is_empty() {
                *last_activity = Instant::now();
                return Ok(Some(tail));
            }
        }

        let Some(rx) = &self.rx else {
            return Ok(None);
        };

        loop {
            cancel.check()?;
            match rx.recv_timeout(self.poll_interval) {
                Ok(Ok(chunk)) => {
                    if chunk.is_empty() {
                        continue;
                    }
                    *last_activity = Instant::now();
                    return Ok(Some(chunk));
                }
                Ok(Err(err)) => {
                    cancel.check()?;
                    let safe_err = redact_secrets(&err.to_string(), secrets);
                    return Err(
                        kind.make_error(format!("{} stream read error: {safe_err}", kind.label()))
                    );
                }
                Err(RecvTimeoutError::Timeout) => {
                    cancel.check()?;
                    if last_activity.elapsed() >= idle_timeout {
                        return Err(kind.make_error(format!(
                            "{} stream timed out after {} ms without data",
                            kind.label(),
                            idle_timeout.as_millis()
                        )));
                    }
                }
                Err(RecvTimeoutError::Disconnected) => {
                    cancel.check()?;
                    return Ok(None);
                }
            }
        }
    }

    /// Read the complete response body into a `Vec<u8>`, aborting immediately if
    /// cancellation triggers, `idle_timeout` elapses, or the body exceeds `max_bytes`.
    pub(crate) fn read_bounded_body_cancellable(
        &mut self,
        max_bytes: usize,
        cancel: &CancelToken,
        idle_timeout: Duration,
        secrets: &[&str],
        kind: HttpErrorKind,
    ) -> Result<Vec<u8>, VoiceError> {
        let mut out = Vec::new();
        let mut last_activity = Instant::now();
        while let Some(chunk) =
            self.next_chunk_cancellable(cancel, &mut last_activity, idle_timeout, secrets, kind)?
        {
            if out.len().saturating_add(chunk.len()) > max_bytes {
                return Err(kind.make_error(format!(
                    "{} response body exceeded {} byte limit",
                    kind.label(),
                    max_bytes
                )));
            }
            out.extend_from_slice(&chunk);
        }
        cancel.check()?;
        Ok(out)
    }
}

impl Drop for CancellableHttpStream {
    fn drop(&mut self) {
        self.aborted.store(true, Ordering::Release);
        let _ = shutdown_socket(&self.socket);
        // Drop the body receiver BEFORE joining so any worker blocked in `body_tx`
        // wakes immediately on disconnect.
        let _ = self.rx.take();
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

impl Read for CancellableHttpStream {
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

        let Some(rx) = &self.rx else {
            return Ok(0);
        };

        match rx.recv_timeout(self.poll_interval) {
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
            Err(RecvTimeoutError::Timeout) => Err(io::Error::new(
                ErrorKind::TimedOut,
                "HTTP read poll timeout",
            )),
            Err(RecvTimeoutError::Disconnected) => Ok(0),
        }
    }
}

/// POST a JSON request to an LLM SSE endpoint using the shared cancellable HTTP/1.1 transport.
#[allow(clippy::too_many_arguments)]
pub(crate) fn post_sse_cancellable(
    url: &str,
    headers: &[(String, String)],
    body: &str,
    secrets: &[&str],
    connect_timeout: Duration,
    read_timeout: Duration,
    cancel: &CancelToken,
) -> Result<CancellableSseReader, VoiceError> {
    post_stream_cancellable(
        url,
        headers,
        body.as_bytes(),
        secrets,
        connect_timeout,
        read_timeout,
        cancel,
        HttpErrorKind::Llm,
    )
}

/// POST an arbitrary binary or JSON request body to an HTTP/1.1 endpoint with
/// defensive `3xx` rejection (never following redirects), non-blocking `socket2`
/// TCP connect cancellation, `401`/`403` no-body + secret redaction, bounded
/// connect/write/read timeouts, and prompt worker termination (`< 500 ms`) upon
/// [`CancelToken`] cancellation during connect, header wait, or body streaming.
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
pub(crate) fn post_stream_cancellable(
    url: &str,
    headers: &[(String, String)],
    body: &[u8],
    secrets: &[&str],
    connect_timeout: Duration,
    read_timeout: Duration,
    cancel: &CancelToken,
    kind: HttpErrorKind,
) -> Result<CancellableHttpStream, VoiceError> {
    let label = kind.label();
    cancel.check()?;
    check_https_feature_for(url, kind)?;

    let parsed = Url::parse(url).map_err(|err| {
        let safe_url = redact_secrets(url, secrets);
        let safe_err = redact_secrets(&err.to_string(), secrets);
        kind.make_error(format!(
            "invalid {label} endpoint URL {safe_url}: {safe_err}"
        ))
    })?;

    let is_https = match parsed.scheme() {
        "http" => false,
        "https" => true,
        other => {
            return Err(kind.make_error(format!(
                "unsupported {label} endpoint URL scheme `{other}` (expected http or https)"
            )));
        }
    };

    let request_bytes = build_http_request_bytes(&parsed, headers, body, kind)?;
    let owned_url = url.to_owned();
    let owned_secrets: Vec<String> = secrets.iter().map(|s| (*s).to_owned()).collect();
    let cancel_worker = cancel.clone();
    let aborted = Arc::new(AtomicBool::new(false));
    let aborted_worker = Arc::clone(&aborted);
    let socket_slot = Arc::new(Mutex::new(SharedSocket::default()));
    let socket_worker = Arc::clone(&socket_slot);
    let worker_done = Arc::new((Mutex::new(false), Condvar::new()));
    let worker_done_bg = Arc::clone(&worker_done);

    let (header_tx, header_rx) = mpsc::sync_channel::<Result<Option<String>, VoiceError>>(1);
    let (body_tx, body_rx) = mpsc::sync_channel::<io::Result<Vec<u8>>>(16);

    #[cfg(test)]
    let test_exit_tx = take_test_worker_exit_hook();

    let worker_handle = thread::Builder::new()
        .name(kind.thread_name().to_owned())
        .spawn(move || {
            let _exit_guard = WorkerExitGuard {
                done: worker_done_bg,
                #[cfg(test)]
                exit_tx: test_exit_tx,
            };

            let secret_refs: Vec<&str> = owned_secrets.iter().map(String::as_str).collect();
            let map_transport_err = |err: &io::Error| -> VoiceError {
                let safe_url = redact_secrets(&owned_url, &secret_refs);
                let safe_err = redact_secrets(&err.to_string(), &secret_refs);
                kind.make_error(format!(
                    "failed to reach {label} endpoint {safe_url}: {safe_err}"
                ))
            };

            let tcp = match connect_tcp_cancellable(
                &parsed,
                connect_timeout,
                &cancel_worker,
                &aborted_worker,
            ) {
                Ok(stream) => stream,
                Err(err) => {
                    if !is_aborted(&cancel_worker, &aborted_worker) {
                        let _ = header_tx.send(Err(map_transport_err(&err)));
                    }
                    return;
                }
            };

            let _ = tcp.set_nodelay(true);
            let _ = tcp.set_read_timeout(Some(SOCKET_READ_POLL_INTERVAL));
            let _ = tcp.set_write_timeout(Some(DEFAULT_LLM_WRITE_TIMEOUT));

            let Ok(cloned_tcp) = tcp.try_clone() else {
                if !is_aborted(&cancel_worker, &aborted_worker) {
                    let safe_url = redact_secrets(&owned_url, &secret_refs);
                    let _ = header_tx.send(Err(kind.make_error(format!(
                        "failed to clone socket handle for {label} endpoint {safe_url}"
                    ))));
                }
                return;
            };
            if !register_socket(&socket_worker, cloned_tcp)
                || is_aborted(&cancel_worker, &aborted_worker)
            {
                return;
            }

            let mut transport = if is_https {
                #[cfg(feature = "https")]
                {
                    let host_str = parsed.host_str().unwrap_or_default();
                    let sni_host = host_str
                        .strip_prefix('[')
                        .and_then(|s| s.strip_suffix(']'))
                        .unwrap_or(host_str);
                    let server_name = match rustls_pki_types::ServerName::try_from(
                        sni_host.to_owned(),
                    ) {
                        Ok(name) => name,
                        Err(err) => {
                            if !is_aborted(&cancel_worker, &aborted_worker) {
                                let safe_url = redact_secrets(&owned_url, &secret_refs);
                                let _ = header_tx.send(Err(kind.make_error(format!(
                                    "invalid TLS server name for {safe_url}: {err}"
                                ))));
                            }
                            return;
                        }
                    };
                    let conn = match rustls::ClientConnection::new(
                        Arc::clone(tls_client_config()),
                        server_name,
                    ) {
                        Ok(c) => c,
                        Err(err) => {
                            if !is_aborted(&cancel_worker, &aborted_worker) {
                                let safe_url = redact_secrets(&owned_url, &secret_refs);
                                let _ = header_tx.send(Err(kind.make_error(format!(
                                    "failed to initialize TLS for {safe_url}: {err}"
                                ))));
                            }
                            return;
                        }
                    };
                    let mut tls_stream = rustls::StreamOwned::new(conn, tcp);
                    let handshake_deadline = Instant::now() + connect_timeout;
                    while tls_stream.conn.is_handshaking() {
                        if is_aborted(&cancel_worker, &aborted_worker) {
                            return;
                        }
                        if Instant::now() >= handshake_deadline {
                            let safe_url = redact_secrets(&owned_url, &secret_refs);
                            let _ = header_tx.send(Err(kind.make_error(format!(
                                "TLS handshake timed out for {label} endpoint {safe_url}"
                            ))));
                            return;
                        }
                        match tls_stream.conn.complete_io(&mut tls_stream.sock) {
                            Ok(_) => {}
                            Err(err) if is_retryable_io(&err) => {}
                            Err(err) => {
                                if !is_aborted(&cancel_worker, &aborted_worker) {
                                    let _ = header_tx.send(Err(map_transport_err(&err)));
                                }
                                return;
                            }
                        }
                    }
                    HttpTransport::Tls(Box::new(tls_stream))
                }
                #[cfg(not(feature = "https"))]
                {
                    let _ = tcp;
                    let _ = header_tx.send(Err(kind.make_error(format!(
                        "HTTPS {label} endpoints require TLS support; rebuild with `--features https` (or `xai-s2s`/`local-full`)"
                    ))));
                    return;
                }
            } else {
                HttpTransport::Plain(tcp)
            };

            let write_deadline = Instant::now() + DEFAULT_LLM_WRITE_TIMEOUT;
            if let Err(err) = write_all_cancellable(
                &mut transport,
                &request_bytes,
                &cancel_worker,
                &aborted_worker,
                write_deadline,
            ) {
                if !is_aborted(&cancel_worker, &aborted_worker) {
                    let _ = header_tx.send(Err(map_transport_err(&err)));
                }
                return;
            }

            let header_deadline = Instant::now() + read_timeout;
            let (parsed_headers, leftover) = match read_response_headers_cancellable(
                &mut transport,
                &cancel_worker,
                &aborted_worker,
                header_deadline,
            ) {
                Ok(pair) => pair,
                Err(err) => {
                    if !is_aborted(&cancel_worker, &aborted_worker) {
                        let mapped = if err.kind() == ErrorKind::TimedOut {
                            let safe_url = redact_secrets(&owned_url, &secret_refs);
                            kind.make_error(format!(
                                "{label} endpoint {safe_url} timed out waiting for response headers"
                            ))
                        } else {
                            map_transport_err(&err)
                        };
                        let _ = header_tx.send(Err(mapped));
                    }
                    return;
                }
            };

            if (300..400).contains(&parsed_headers.status) {
                let _ = header_tx.send(Err(redirect_rejected_error(parsed_headers.status, kind)));
                return;
            }

            let mut body_reader = PrefixedTransport::new(leftover, &mut transport);

            if !(200..300).contains(&parsed_headers.status) {
                let snippet =
                    if kind != HttpErrorKind::Llm && matches!(parsed_headers.status, 401 | 403) {
                        String::new()
                    } else {
                        read_error_body_snippet(
                            &mut body_reader,
                            parsed_headers.framing,
                            &cancel_worker,
                            &aborted_worker,
                            read_timeout,
                        )
                    };
                if !is_aborted(&cancel_worker, &aborted_worker) {
                    let _ = header_tx.send(Err(sanitize_http_error(
                        &owned_url,
                        parsed_headers.status,
                        &snippet,
                        &secret_refs,
                        kind,
                    )));
                }
                return;
            }

            if is_aborted(&cancel_worker, &aborted_worker)
                || header_tx.send(Ok(parsed_headers.content_type)).is_err()
            {
                return;
            }

            stream_http_body(
                &mut body_reader,
                parsed_headers.framing,
                &body_tx,
                &cancel_worker,
                &aborted_worker,
                read_timeout,
            );
        })
        .map_err(|err| {
            kind.make_error(format!("failed to spawn {label} HTTP reader thread: {err}"))
        })?;

    let cleanup_worker = |worker: JoinHandle<()>, force_join: bool| {
        aborted.store(true, Ordering::Release);
        let had_socket = shutdown_socket(&socket_slot);
        if force_join || had_socket || wait_for_worker_done(&worker_done, CLEANUP_JOIN_TIMEOUT) {
            let _ = worker.join();
        }
    };

    let header_deadline = Instant::now() + connect_timeout.saturating_add(read_timeout);
    loop {
        if cancel.is_cancelled() {
            drop(header_rx);
            drop(body_rx);
            cleanup_worker(worker_handle, false);
            return Err(VoiceError::Cancelled);
        }
        match header_rx.recv_timeout(SSE_CANCEL_POLL_INTERVAL) {
            Ok(Ok(content_type)) => {
                return Ok(CancellableHttpStream {
                    rx: Some(body_rx),
                    socket: socket_slot,
                    aborted,
                    worker: Some(worker_handle),
                    buf: Vec::new(),
                    offset: 0,
                    poll_interval: SSE_CANCEL_POLL_INTERVAL,
                    content_type,
                });
            }
            Ok(Err(err)) => {
                drop(header_rx);
                drop(body_rx);
                cleanup_worker(worker_handle, true);
                return Err(err);
            }
            Err(RecvTimeoutError::Timeout) => {
                if cancel.is_cancelled() {
                    drop(header_rx);
                    drop(body_rx);
                    cleanup_worker(worker_handle, false);
                    return Err(VoiceError::Cancelled);
                }
                if Instant::now() >= header_deadline {
                    drop(header_rx);
                    drop(body_rx);
                    cleanup_worker(worker_handle, false);
                    let safe_url = redact_secrets(url, secrets);
                    return Err(kind.make_error(format!(
                        "{label} endpoint {safe_url} timed out waiting for response headers"
                    )));
                }
            }
            Err(RecvTimeoutError::Disconnected) => {
                drop(header_rx);
                drop(body_rx);
                cleanup_worker(worker_handle, true);
                cancel.check()?;
                return Err(kind.make_error(format!(
                    "{label} HTTP request worker exited before delivering headers"
                )));
            }
        }
    }
}

/// Read one line from a [`BufRead`] stream while polling [`CancelToken`] on
/// `TimedOut` / `WouldBlock` and enforcing an overall `idle_timeout` without
/// losing partial line data across poll intervals, mapping errors via `kind`.
///
/// Returns `Ok(true)` when a line was read into `line`, or `Ok(false)` on clean EOF.
pub(crate) fn read_line_cancellable_for<R: BufRead>(
    reader: &mut R,
    line: &mut String,
    cancel: &CancelToken,
    last_activity: &mut Instant,
    idle_timeout: Duration,
    secrets: &[&str],
    kind: HttpErrorKind,
) -> Result<bool, VoiceError> {
    line.clear();
    loop {
        cancel.check()?;
        match reader.read_line(line) {
            Ok(0) => {
                cancel.check()?;
                return Ok(!line.is_empty());
            }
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
                    return Err(kind.make_error(format!(
                        "SSE stream timed out after {} ms without data",
                        idle_timeout.as_millis()
                    )));
                }
            }
            Err(err) => {
                cancel.check()?;
                let safe_err = redact_secrets(&err.to_string(), secrets);
                return Err(kind.make_error(format!("SSE read error: {safe_err}")));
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
    read_line_cancellable_for(
        reader,
        line,
        cancel,
        last_activity,
        idle_timeout,
        secrets,
        HttpErrorKind::Llm,
    )
}

#[cfg(test)]
mod tests {
    use std::io::{self, BufReader, ErrorKind, Read, Write};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    use std::time::{Duration, Instant};

    use super::{
        ConnectPoll, collect_secrets, connect_tcp_cancellable, debug_redacted_headers,
        install_worker_exit_hook, is_sensitive_header_name, poll_connect_until_ready,
        read_line_cancellable, redact_secrets,
    };
    use crate::llm::{ChatMessage, LlmBackend, OpenAiCompatLlmClient, OpenAiCompatLlmConfig};
    use crate::traits::{CancelToken, VoiceError};

    fn read_http_request(stream: &mut std::net::TcpStream) {
        let mut raw = Vec::new();
        let mut chunk = [0u8; 2048];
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
    }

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
        assert!(is_sensitive_header_name("xi-api-key"));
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

    #[test]
    fn slow_ttft_headers_succeed_above_poll_interval() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            read_http_request(&mut stream);
            // Simulate realistic cloud LLM TTFT (> 200 ms poll window).
            thread::sleep(Duration::from_millis(500));

            let chunk1 = "data: {\"choices\":[{\"delta\":{\"content\":\"Slow \"}}]}\n\n";
            let chunk2 =
                "data: {\"choices\":[{\"delta\":{\"content\":\"TTFT ok!\"}}]}\n\ndata: [DONE]\n\n";
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n{chunk1}\r\n{:x}\r\n{chunk2}\r\n0\r\n\r\n",
                chunk1.len(),
                chunk2.len()
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        });

        let mut cfg = OpenAiCompatLlmConfig::for_endpoint(format!("http://{addr}"));
        cfg.read_timeout = Duration::from_secs(5);
        let mut client = OpenAiCompatLlmClient::new(cfg);
        let cancel = CancelToken::new();
        let exit_rx = install_worker_exit_hook();
        let mut deltas = Vec::new();

        let reply = client
            .stream_chat(&[ChatMessage::user("hi")], &cancel, &mut |d| {
                deltas.push(d.to_owned());
            })
            .expect("slow 500ms TTFT headers must succeed");
        server.join().expect("server");

        assert_eq!(reply, "Slow TTFT ok!");
        assert_eq!(deltas, vec!["Slow ", "TTFT ok!"]);
        assert!(
            exit_rx.recv_timeout(Duration::from_millis(500)).is_ok(),
            "worker thread should exit cleanly"
        );
    }

    #[test]
    fn stalled_headers_cancel_exits_worker_promptly_while_server_holds_socket() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let release_server = Arc::new(AtomicBool::new(false));
        let release_srv = Arc::clone(&release_server);

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            read_http_request(&mut stream);
            // Never write response headers; keep TCP socket open until test releases us.
            let deadline = Instant::now() + Duration::from_secs(10);
            while !release_srv.load(Ordering::Acquire) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            drop(stream);
        });

        let mut cfg = OpenAiCompatLlmConfig::for_endpoint(format!("http://{addr}"));
        cfg.read_timeout = Duration::from_secs(10);
        let mut client = OpenAiCompatLlmClient::new(cfg);
        let cancel = CancelToken::new();
        let exit_rx = install_worker_exit_hook();

        let cancel_trigger = cancel.clone();
        let cancel_at = Arc::new(std::sync::Mutex::new(None::<Instant>));
        let cancel_at_bg = Arc::clone(&cancel_at);
        let canceller = thread::spawn(move || {
            thread::sleep(Duration::from_millis(80));
            *cancel_at_bg.lock().expect("lock") = Some(Instant::now());
            cancel_trigger.cancel();
        });

        let err = client
            .stream_chat(&[ChatMessage::user("stall headers")], &cancel, &mut |_| {})
            .expect_err("stalled headers must cancel");
        canceller.join().expect("canceller");

        let cancelled_at = cancel_at
            .lock()
            .expect("lock")
            .expect("cancel timestamp recorded");
        assert!(matches!(err, VoiceError::Cancelled), "got {err:?}");
        assert!(
            cancelled_at.elapsed() < Duration::from_millis(500),
            "stream_chat cancel took {:?}",
            cancelled_at.elapsed()
        );

        // Server socket is STILL open right now — verify worker exited cleanly < 500ms!
        assert!(
            exit_rx.recv_timeout(Duration::from_millis(500)).is_ok(),
            "softwake-llm-sse worker remained stuck after stalled-headers cancel!"
        );
        assert!(
            cancelled_at.elapsed() < Duration::from_millis(500),
            "worker exit exceeded 500ms budget: {:?}",
            cancelled_at.elapsed()
        );

        release_server.store(true, Ordering::Release);
        server.join().expect("server");
    }

    #[test]
    fn stalled_sse_body_cancel_exits_worker_promptly_while_server_holds_socket() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let release_server = Arc::new(AtomicBool::new(false));
        let release_srv = Arc::clone(&release_server);

        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            read_http_request(&mut stream);
            let resp = concat!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"First frame\"}}]}\n\n"
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
            // Hold TCP socket open after first SSE frame until test releases us.
            let deadline = Instant::now() + Duration::from_secs(10);
            while !release_srv.load(Ordering::Acquire) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            drop(stream);
        });

        let mut cfg = OpenAiCompatLlmConfig::for_endpoint(format!("http://{addr}"));
        cfg.read_timeout = Duration::from_secs(10);
        let mut client = OpenAiCompatLlmClient::new(cfg);
        let cancel = CancelToken::new();
        let exit_rx = install_worker_exit_hook();

        let cancel_trigger = cancel.clone();
        let cancel_at = Arc::new(std::sync::Mutex::new(None::<Instant>));
        let cancel_at_cb = Arc::clone(&cancel_at);
        let mut deltas = Vec::new();

        let err = client
            .stream_chat(&[ChatMessage::user("stall body")], &cancel, &mut |d| {
                deltas.push(d.to_owned());
                let trigger = cancel_trigger.clone();
                let ts = Arc::clone(&cancel_at_cb);
                thread::spawn(move || {
                    thread::sleep(Duration::from_millis(80));
                    *ts.lock().expect("lock") = Some(Instant::now());
                    trigger.cancel();
                });
            })
            .expect_err("stalled SSE body must cancel");

        let cancelled_at = cancel_at
            .lock()
            .expect("lock")
            .expect("cancel timestamp recorded");
        assert_eq!(deltas, vec!["First frame"]);
        assert!(matches!(err, VoiceError::Cancelled), "got {err:?}");
        assert!(
            cancelled_at.elapsed() < Duration::from_millis(500),
            "stream_chat cancel took {:?}",
            cancelled_at.elapsed()
        );

        // Server socket is STILL open right now — verify worker exited cleanly < 500ms!
        assert!(
            exit_rx.recv_timeout(Duration::from_millis(500)).is_ok(),
            "softwake-llm-sse worker remained stuck after stalled-SSE-body cancel!"
        );
        assert!(
            cancelled_at.elapsed() < Duration::from_millis(500),
            "worker exit exceeded 500ms budget: {:?}",
            cancelled_at.elapsed()
        );

        release_server.store(true, Ordering::Release);
        server.join().expect("server");
    }

    #[test]
    fn blackholed_tcp_connect_cancel_exits_worker_promptly() {
        let mut cfg = OpenAiCompatLlmConfig::for_endpoint("http://192.0.2.1:9");
        cfg.connect_timeout = Duration::from_secs(5);
        cfg.read_timeout = Duration::from_secs(5);
        let mut client = OpenAiCompatLlmClient::new(cfg);

        let cancel = CancelToken::new();
        let exit_rx = install_worker_exit_hook();

        let cancel_trigger = cancel.clone();
        let cancel_at = Arc::new(std::sync::Mutex::new(None::<Instant>));
        let cancel_at_bg = Arc::clone(&cancel_at);
        let canceller = thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            *cancel_at_bg.lock().expect("lock") = Some(Instant::now());
            cancel_trigger.cancel();
        });

        let err = client
            .stream_chat(&[ChatMessage::user("blackhole")], &cancel, &mut |_| {})
            .expect_err("blackholed connect must cancel or fail");

        // Some offline sandboxes immediately return NetworkUnreachable/HostUnreachable
        // for TEST-NET-1 (192.0.2.1) before the 100ms cancel fires; handle gracefully
        // while still asserting prompt worker exit.
        let cancelled_timestamp = *cancel_at.lock().expect("lock");
        if cancelled_timestamp.is_none() {
            if let VoiceError::Llm(ref msg) = err {
                let lower = msg.to_ascii_lowercase();
                if lower.contains("unreachable")
                    || lower.contains("no route")
                    || lower.contains("refused")
                    || lower.contains("permission denied")
                {
                    assert!(
                        exit_rx.recv_timeout(Duration::from_millis(400)).is_ok(),
                        "worker should exit promptly on immediate route error"
                    );
                    canceller.join().expect("canceller");
                    return;
                }
            }
        }

        canceller.join().expect("canceller");
        let cancelled_at = cancel_at
            .lock()
            .expect("lock")
            .expect("cancel timestamp recorded");
        assert!(matches!(err, VoiceError::Cancelled), "got {err:?}");
        assert!(
            cancelled_at.elapsed() < Duration::from_millis(400),
            "stream_chat cancel during TCP connect took {:?}",
            cancelled_at.elapsed()
        );
        assert!(
            exit_rx.recv_timeout(Duration::from_millis(400)).is_ok(),
            "softwake-llm-sse worker remained alive after blackholed TCP connect cancel"
        );
        assert!(
            cancelled_at.elapsed() < Duration::from_millis(400),
            "worker exit exceeded 400ms budget: {:?}",
            cancelled_at.elapsed()
        );
    }

    #[test]
    fn connect_poll_loop_cancels_deterministically_and_propagates_errors_and_timeout() {
        use std::sync::atomic::AtomicUsize;

        // 1. Deterministic cancel while connect remains in-flight (5s timeout, cancel at 60ms).
        let cancel = CancelToken::new();
        let aborted = AtomicBool::new(false);
        let polls = AtomicUsize::new(0);
        let cancel_trigger = cancel.clone();
        let cancel_at = Arc::new(std::sync::Mutex::new(None::<Instant>));
        let cancel_at_bg = Arc::clone(&cancel_at);
        let canceller = thread::spawn(move || {
            thread::sleep(Duration::from_millis(60));
            *cancel_at_bg.lock().expect("lock") = Some(Instant::now());
            cancel_trigger.cancel();
        });

        let err = poll_connect_until_ready(
            Instant::now() + Duration::from_secs(5),
            &cancel,
            &aborted,
            || {
                polls.fetch_add(1, Ordering::Relaxed);
                Ok(ConnectPoll::Pending)
            },
        )
        .expect_err("must cancel");
        canceller.join().expect("canceller");

        let cancelled_at = cancel_at
            .lock()
            .expect("lock")
            .expect("cancel timestamp recorded");
        assert_eq!(err.kind(), ErrorKind::Interrupted);
        assert!(
            cancelled_at.elapsed() < Duration::from_millis(200),
            "connect poll cancel took {:?}",
            cancelled_at.elapsed()
        );
        assert!(
            polls.load(Ordering::Relaxed) >= 2,
            "expected multiple poll slices before cancel"
        );

        // 2. Fast fail on connection error (e.g. ECONNREFUSED).
        let fresh_cancel = CancelToken::new();
        let err_refused = poll_connect_until_ready(
            Instant::now() + Duration::from_secs(5),
            &fresh_cancel,
            &aborted,
            || Err(io::Error::new(ErrorKind::ConnectionRefused, "refused")),
        )
        .expect_err("must propagate refused");
        assert_eq!(err_refused.kind(), ErrorKind::ConnectionRefused);

        // 3. Deadline expiration returns TimedOut.
        let err_timeout = poll_connect_until_ready(
            Instant::now() + Duration::from_millis(20),
            &fresh_cancel,
            &aborted,
            || Ok(ConnectPoll::Pending),
        )
        .expect_err("must time out");
        assert_eq!(err_timeout.kind(), ErrorKind::TimedOut);
    }

    #[test]
    fn loopback_tcp_connect_completes_fast() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let accept_handle = thread::spawn(move || {
            let (_stream, _) = listener.accept().expect("accept");
        });

        let parsed = url::Url::parse(&format!("http://{addr}/v1/chat/completions")).expect("url");
        let cancel = CancelToken::new();
        let aborted = AtomicBool::new(false);

        let started = Instant::now();
        let stream = connect_tcp_cancellable(&parsed, Duration::from_secs(2), &cancel, &aborted)
            .expect("loopback connect must succeed");
        let elapsed = started.elapsed();
        drop(stream);
        accept_handle.join().expect("accept");

        assert!(
            elapsed < Duration::from_millis(50),
            "loopback TCP connect should be fast, took {elapsed:?}"
        );
    }
}
