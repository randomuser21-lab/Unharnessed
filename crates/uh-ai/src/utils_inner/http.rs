//! Minimal async HTTP client plumbing for providers.
//!
//! Providers in the TS reference go through SDK clients configured with
//! `maxRetries: 0`; here each provider issues one streaming HTTP request
//! through a shared `reqwest` client. Aborts are surfaced as
//! [`ProviderError::Aborted`]; HTTP failures as [`ProviderError::Http`];
//! request-send failures as [`ProviderError::Connection`].

use std::sync::OnceLock;

use tokio_util::sync::CancellationToken;

use crate::utils::stream_failure::{
    ConnectionErrorKind, ProviderConnectionError, ProviderError, ProviderHttpError,
    StreamFailureError, StreamFailureInfo, StreamFailureKind,
};

static CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();

/// The HTTP/1.1 client every provider shares. Pinned with `http1_only()`:
/// OpenAI-compatible providers speak HTTP/1.1 and must not change transport
/// when the `http2` reqwest feature is enabled for error classification.
///
/// The build result is stored (not `expect`ed): a TLS/backend init failure
/// is a provider connection failure the caller can surface and retry, not a
/// process panic on a path no request has been issued through yet.
fn client() -> Result<&'static reqwest::Client, ProviderError> {
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .http1_only()
                .pool_idle_timeout(std::time::Duration::from_secs(90))
                .build()
                .map_err(|error| error.to_string())
        })
        .as_ref()
        .map_err(|cause| {
            ProviderError::Connection(ProviderConnectionError {
                kind: ConnectionErrorKind::Connect,
                cause: format!("reqwest client initialization failed: {cause}"),
            })
        })
}

/// An opened HTTP response: status, headers, and the byte stream.
pub struct HttpResponse {
    pub status: u16,
    pub headers: std::collections::HashMap<String, String>,
    body: reqwest::Response,
    signal: Option<CancellationToken>,
    /// `timeout_ms` from the request that opened this response. It bounds
    /// the send (raced against cancellation in `send`) and, here, each body
    /// chunk read as an idle deadline: a stream that keeps making progress
    /// is not cut off when the total elapsed time passes the timeout, but a
    /// stalled body read surfaces as a timeout instead of hanging forever.
    timeout_ms: Option<u64>,
    /// Trailing bytes of a multibyte character split across two body reads.
    /// Held until the next chunk completes it (or the stream ends) so a
    /// streamed character is never turned into U+FFFD by a chunk boundary.
    utf8_pending: Vec<u8>,
}

impl HttpResponse {
    /// Read the next text chunk from the body (None at end of stream).
    pub async fn next_text(&mut self) -> Result<Option<String>, ProviderError> {
        if self
            .signal
            .as_ref()
            .is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
        {
            return Err(ProviderError::Aborted);
        }
        let signal = self.signal.clone();
        let chunk = match (&signal, self.timeout_ms) {
            (Some(signal), Some(timeout_ms)) => {
                let next = self.body.chunk();
                let timeout =
                    tokio::time::timeout(std::time::Duration::from_millis(timeout_ms), next);
                tokio::select! {
                    () = signal.cancelled() => return Err(ProviderError::Aborted),
                    result = timeout => match result {
                        Ok(result) => result,
                        Err(_) => return Err(timeout_error(format!(
                            "response body read exceeded the {timeout_ms}ms timeout"
                        ))),
                    },
                }
            }
            (Some(signal), None) => {
                let next = self.body.chunk();
                tokio::select! {
                    () = signal.cancelled() => return Err(ProviderError::Aborted),
                    result = next => result,
                }
            }
            (None, Some(timeout_ms)) => {
                let next = self.body.chunk();
                match tokio::time::timeout(std::time::Duration::from_millis(timeout_ms), next).await
                {
                    Ok(result) => result,
                    Err(_) => {
                        return Err(timeout_error(format!(
                            "response body read exceeded the {timeout_ms}ms timeout"
                        )))
                    }
                }
            }
            (None, None) => self.body.chunk().await,
        };
        match chunk {
            Ok(Some(bytes)) => Ok(Some(self.decode_text_chunk(&bytes))),
            // A genuinely truncated final character keeps the old lossy
            // behavior: flush the held tail exactly once before reporting EOF.
            Ok(None) if !self.utf8_pending.is_empty() => {
                let tail = std::mem::take(&mut self.utf8_pending);
                Ok(Some(String::from_utf8_lossy(&tail).into_owned()))
            }
            Ok(None) => Ok(None),
            Err(error) => Err(self.body_error(&error)),
        }
    }

    /// Decode one body chunk while carrying an incomplete trailing character
    /// into the next chunk. Complete invalid sequences are replaced exactly as
    /// `from_utf8_lossy` would (one U+FFFD per invalid sequence, using the
    /// decoder's `error_len`); only an unexpected end of input is buffered.
    fn decode_text_chunk(&mut self, bytes: &[u8]) -> String {
        // Only a carried partial character forces a join: the common case
        // decodes the chunk as-is, with no allocation.
        let pending = std::mem::take(&mut self.utf8_pending);
        let joined;
        let bytes = if pending.is_empty() {
            bytes
        } else {
            joined = [pending, bytes.to_vec()].concat();
            &joined
        };
        let mut out = String::new();
        let mut offset = 0;
        loop {
            match std::str::from_utf8(&bytes[offset..]) {
                Ok(valid) => {
                    out.push_str(valid);
                    break;
                }
                Err(error) => {
                    let valid_end = offset + error.valid_up_to();
                    out.push_str(&String::from_utf8_lossy(&bytes[offset..valid_end]));
                    if let Some(len) = error.error_len() {
                        // Invalid sequence: same replacement as the old
                        // per-chunk lossy decode, then continue with its tail.
                        out.push('\u{FFFD}');
                        offset = valid_end + len;
                        if offset == bytes.len() {
                            break;
                        }
                    } else {
                        // Incomplete sequence at the end of this chunk: hold
                        // it for the next read instead of replacing it.
                        self.utf8_pending = bytes[valid_end..].to_vec();
                        break;
                    }
                }
            }
        }
        out
    }

    /// Classify a body-read failure. The AWS http2 profile surfaces
    /// the TS transport's mid-stream failure texts (the event-stream reader
    /// fails, so the AWS SDK appends its deserialization hint); every other
    /// provider keeps the generic body-read error.
    fn body_error(&self, error: &reqwest::Error) -> ProviderError {
        ProviderError::Http(ProviderHttpError {
            message: format!("Failed to read provider response body: {error}"),
            status: Some(self.status),
            body: None,
            headers: self.headers.clone(),
            request_id: None,
            sdk_name: None,
            retry_after_ms: None,
            provider_error_type: None,
        })
    }
}

/// Strip request-URL credentials (and the raw URL itself) from text bound
/// for an error cause, so a URL carrying `user:pass@` or a query key never
/// lands in logs/diagnostics.
fn sanitize_error_text(text: &str, raw_url: &str) -> String {
    let replaced = if raw_url.is_empty() {
        text.to_string()
    } else {
        text.replace(raw_url, "<request url>")
    };
    let mut out = String::with_capacity(replaced.len());
    let mut rest = &replaced[..];
    while let Some(pos) = rest.find("://") {
        let after = &rest[pos + 3..];
        let authority_end = after
            .find(|ch: char| ch == '/' || ch == '?' || ch == '#' || ch.is_whitespace() || ch == ')')
            .unwrap_or(after.len());
        let authority = &after[..authority_end];
        out.push_str(&rest[..pos + 3]);
        // Drop any `userinfo@` prefix, keeping only the host authority.
        if let Some(at) = authority.rfind('@') {
            out.push_str(&authority[at + 1..]);
        } else {
            out.push_str(authority);
        }
        rest = &after[authority_end..];
    }
    out.push_str(rest);
    out
}

fn timeout_error(cause: String) -> ProviderError {
    ProviderError::Connection(ProviderConnectionError {
        kind: ConnectionErrorKind::Timeout,
        cause,
    })
}

/// Classify a request-send failure. Builder errors are local invalid
/// requests (see below); timeout/connect keep their kinds, and Reset is
/// reserved for transport failures after the connection was established.
fn send_error(error: reqwest::Error, raw_url: &str) -> ProviderError {
    if error.is_builder() {
        // The request could not even be built (bad URL scheme, invalid
        // header value, ...): a local invalid-request failure, not a
        // transport reset. Surface the cause with the request URL
        // stripped so credentials in it never reach logs/diagnostics.
        use std::error::Error as _;
        let mut sources: Vec<String> = Vec::new();
        let mut source = error.source();
        while let Some(err) = source {
            sources.push(err.to_string());
            source = err.source();
        }
        let base = error.without_url().to_string();
        let joined = if sources.is_empty() {
            base
        } else {
            format!("{base}: {}", sources.join(": "))
        };
        let cause = sanitize_error_text(&joined, raw_url);
        return ProviderError::StreamFailure(StreamFailureError {
            message: format!("Invalid request: {cause}"),
            info: StreamFailureInfo {
                kind: StreamFailureKind::InvalidRequest,
                provider_error_type: None,
                status: None,
                request_id: None,
                retry_after_ms: None,
                raw: None,
            },
        });
    }
    let kind = if error.is_timeout() {
        ConnectionErrorKind::Timeout
    } else if error.is_connect() {
        ConnectionErrorKind::Connect
    } else {
        // The peer closed or reset after the connection was established
        // but before the response arrived.
        ConnectionErrorKind::Reset
    };
    // Same sanitization as the builder path above: the transport error
    // text embeds the full request URL (userinfo/query key included)
    // unless it is stripped first.
    ProviderError::Connection(ProviderConnectionError {
        kind,
        cause: sanitize_error_text(&error.without_url().to_string(), raw_url),
    })
}

pub struct RequestOptions {
    pub method: reqwest::Method,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
    pub signal: Option<CancellationToken>,
    pub timeout_ms: Option<u64>,
}

/// Issue a request and return the response with a streaming body. No retries:
/// retry ownership lives with the caller (agent layer), matching the TS
/// `maxRetries: 0` client configuration.
pub async fn send(request: RequestOptions) -> Result<HttpResponse, ProviderError> {
    let signal = request.signal.clone();
    if signal
        .as_ref()
        .is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
    {
        return Err(ProviderError::Aborted);
    }

    let mut builder = client()?.request(request.method, &request.url);
    for (name, value) in &request.headers {
        // Authorization is a credential: mark it sensitive so reqwest's
        // debug/error formatting redacts it instead of echoing it.
        if name.eq_ignore_ascii_case("authorization") {
            match reqwest::header::HeaderValue::from_str(value) {
                Ok(mut sensitive) => {
                    sensitive.set_sensitive(true);
                    builder = builder.header(name, sensitive);
                }
                Err(_) => {
                    builder = builder.header(name, value);
                }
            }
        } else {
            builder = builder.header(name, value);
        }
    }
    if let Some(body) = request.body {
        builder = builder.body(body);
    }

    let send_future = builder.send();
    // Race the send against cancellation and the timeout in every branch:
    // a configured deadline must not be silently dropped just because the
    // caller also supplied a cancellation signal (the previous match
    // ignored `timeout_ms` whenever a signal was present).
    let response = match (&signal, request.timeout_ms) {
        (Some(signal), Some(timeout_ms)) => {
            // The timeout races cancellation too: a signal that never fires
            // must not disarm the caller's deadline.
            tokio::select! {
                () = signal.cancelled() => return Err(ProviderError::Aborted),
                timed = tokio::time::timeout(
                    std::time::Duration::from_millis(timeout_ms),
                    send_future,
                ) => match timed {
                    Ok(result) => result,
                    Err(_) => {
                        return Err(ProviderError::Connection(ProviderConnectionError {
                            kind: ConnectionErrorKind::Timeout,
                            cause: format!("request exceeded the {timeout_ms}ms timeout"),
                        }))                    }
                },
            }
        }
        (Some(signal), _) => {
            tokio::select! {
                () = signal.cancelled() => return Err(ProviderError::Aborted),
                result = send_future => result,
            }
        }
        (None, Some(timeout_ms)) => {
            match tokio::time::timeout(std::time::Duration::from_millis(timeout_ms), send_future)
                .await
            {
                Ok(result) => result,
                Err(_) => {
                    return Err(timeout_error(format!(
                        "request exceeded the {timeout_ms}ms timeout"
                    )))
                }
            }
        }
        (None, None) => send_future.await,
    };

    // The TS SDKs surface request-send failures as their fixed connection
    // error texts: the openai/anthropic SDK family throws
    // `APIConnectionError` ("Connection error.") / `APIConnectionTimeoutError`
    // ("Request timed out.") for every fetch failure.
    let response = response.map_err(|error| send_error(error, &request.url))?;

    let status = response.status().as_u16();
    let mut headers = std::collections::HashMap::new();
    for (name, value) in response.headers() {
        if let Ok(value) = value.to_str() {
            headers.insert(name.as_str().to_ascii_lowercase(), value.to_string());
        }
    }

    Ok(HttpResponse {
        status,
        headers,
        body: response,
        signal,
        timeout_ms: request.timeout_ms,
        utf8_pending: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_error_text_strips_raw_url_and_userinfo() {
        let raw = "https://user:pass@example.com/v1/chat?key=secret";
        let text = format!("error for {raw} and https://other:cred@h.test/x?k=1 failed");
        let out = sanitize_error_text(&text, raw);
        assert!(!out.contains("pass"), "{out}");
        assert!(!out.contains("secret"), "{out}");
        assert!(!out.contains("cred"), "{out}");
        assert!(out.contains("<request url>"), "{out}");
        assert!(out.contains("h.test"), "{out}");
    }
}
