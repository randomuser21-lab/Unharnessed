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
    ConnectionErrorKind, ConnectionErrorProfile, ProviderConnectionError, ProviderError,
    ProviderHttpError,
};

static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();

/// The HTTP/1.1 client every provider shares. Pinned with `http1_only()`:
/// OpenAI-compatible providers speak HTTP/1.1 and must not change transport
/// when the `http2` reqwest feature is enabled for error classification.
fn client() -> &'static reqwest::Client {
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .http1_only()
            .pool_idle_timeout(std::time::Duration::from_secs(90))
            .build()
            .expect("reqwest client")
    })
}

/// An opened HTTP response: status, headers, and the byte stream.
pub struct HttpResponse {
    pub status: u16,
    pub headers: std::collections::HashMap<String, String>,
    body: reqwest::Response,
    signal: Option<CancellationToken>,
    /// Trailing bytes of a multibyte character split across two body reads.
    /// Held until the next chunk completes it (or the stream ends) so a
    /// streamed character is never turned into U+FFFD by a chunk boundary.
    utf8_pending: Vec<u8>,
    /// The request's connection-error profile: body-read failures on the AWS
    /// http2 profile surface the TS bedrock transport's mid-stream texts.
    pub(crate) connection: ConnectionErrorProfile,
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
        let chunk = match signal {
            Some(signal) => {
                let next = self.body.chunk();
                tokio::select! {
                    () = signal.cancelled() => return Err(ProviderError::Aborted),
                    result = next => result,
                }
            }
            None => self.body.chunk().await,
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
        let mut combined = std::mem::take(&mut self.utf8_pending);
        combined.extend_from_slice(bytes);
        let mut out = String::new();
        let mut offset = 0;
        loop {
            match std::str::from_utf8(&combined[offset..]) {
                Ok(valid) => {
                    out.push_str(valid);
                    break;
                }
                Err(error) => {
                    let valid_end = offset + error.valid_up_to();
                    out.push_str(&String::from_utf8_lossy(&combined[offset..valid_end]));
                    if let Some(len) = error.error_len() {
                        // Invalid sequence: same replacement as the old
                        // per-chunk lossy decode, then continue with its tail.
                        out.push('\u{FFFD}');
                        offset = valid_end + len;
                        if offset == combined.len() {
                            break;
                        }
                    } else {
                        // Incomplete sequence at the end of this chunk: hold
                        // it for the next read instead of replacing it.
                        self.utf8_pending = combined[valid_end..].to_vec();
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
        if let ConnectionErrorProfile::AwsHttp2 { .. } = self.connection {
            let failure = crate::utils_inner::h2_classify::classify_reqwest_error(error);
            return ProviderError::Connection(ProviderConnectionError {
                kind: ConnectionErrorKind::H2MidStream(failure),
                profile: self.connection.clone(),
                cause: error.to_string(),
            });
        }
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

    /// Read the entire body as text (for error responses and small payloads).
    pub async fn read_all_text(&mut self) -> Result<String, ProviderError> {
        let mut out = String::new();
        while let Some(chunk) = self.next_text().await? {
            out.push_str(&chunk);
        }
        Ok(out)
    }
}

pub struct RequestOptions {
    pub method: reqwest::Method,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Option<String>,
    pub signal: Option<CancellationToken>,
    pub timeout_ms: Option<u64>,
    /// The provider family's connection-error shape (fixed texts, names,
    /// and error codes the TS binary surfaces per SDK); the openai/anthropic
    /// `Sdk` default covers the Stainless-generated SDK family.
    pub connection: ConnectionErrorProfile,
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

    let mut builder = client().request(request.method, &request.url);
    for (name, value) in &request.headers {
        builder = builder.header(name, value);
    }
    if let Some(body) = request.body {
        builder = builder.body(body);
    }

    let send_future = builder.send();
    let response = match (&signal, request.timeout_ms) {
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
                    return Err(ProviderError::Connection(ProviderConnectionError {
                        kind: ConnectionErrorKind::Timeout,
                        profile: request.connection.clone(),
                        cause: format!("request exceeded the {timeout_ms}ms timeout"),
                    }))
                }
            }
        }
        (None, None) => send_future.await,
    };

    // The TS SDKs surface request-send failures as their fixed connection
    // error texts: the openai/anthropic SDK family throws
    // `APIConnectionError` ("Connection error.") / `APIConnectionTimeoutError`
    // ("Request timed out.") for every fetch failure; providers whose SDK
    // appends the raw cause (mistral) or surfaces undici's raw text (codex,
    // bedrock, google: "fetch failed") rewrite it at their catch site.
    let response = response.map_err(|error| {
        let kind = if error.is_timeout() {
            ConnectionErrorKind::Timeout
        } else if error.is_connect() {
            ConnectionErrorKind::Connect
        } else if matches!(request.connection, ConnectionErrorProfile::AwsHttp2 { .. }) {
            // Pre-response http2 failure on the bedrock https transport: the
            // h2 failure detail (no deserialization hint — no response yet).
            ConnectionErrorKind::H2Request(crate::utils_inner::h2_classify::classify_reqwest_error(
                &error,
            ))
        } else {
            // The peer closed or reset after the connection was established
            // but before the response arrived (only distinguishable from
            // refused connects on the AWS handler surfaces).
            ConnectionErrorKind::Reset
        };
        ProviderError::Connection(ProviderConnectionError {
            kind,
            profile: request.connection.clone(),
            cause: error.to_string(),
        })
    })?;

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
        utf8_pending: Vec::new(),
        connection: request.connection,
    })
}
