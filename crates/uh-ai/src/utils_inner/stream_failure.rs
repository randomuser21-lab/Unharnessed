//! Shared classification and reporting for provider stream failures, so no
//! provider collapses a specific cause (refusal, safety filter, overload, ...)
//! into a generic string before it is logged and persisted.
//! Ported from `packages/ai/src/utils/stream-failure.ts`.

use serde::Serialize;
use serde_json::Map;
use std::fmt::Write as _;
use std::sync::LazyLock;

use crate::types::AssistantMessage;
use crate::utils::diagnostics::{
    append_assistant_message_diagnostic, create_assistant_message_diagnostic, now_ms,
    DiagnosticErrorInfo,
};

/// The classification patterns, compiled once per process instead of per
/// failure (the classifier runs on every stream error).
static SAFETY_PATTERN: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(
        r"sensitive|safety|prohibited_content|blocklist|spii|recitation|content.?filter|guardrail|flagged",
    )
    .expect("static regex")
});
static RATE_LIMIT_PATTERN: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"rate_limit|usage_limit|usage_not_included|throttl").expect("static regex")
});
static PERMISSION_PATTERN: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"permission|forbidden|access.?denied").expect("static regex")
});

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamFailureKind {
    Refusal,
    Safety,
    /// A payment/balance rejection (HTTP 402): the account or team wallet
    /// cannot fund the request. Deterministic by status — a wallet drain
    /// does not refill inside a retry ladder, so the status classifies
    /// before any body-text pattern (the 402 diagnosis: the same incident
    /// must not fork on the response body's `error.type` text).
    PaymentRequired,
    Overloaded,
    RateLimit,
    ServerError,
    Auth,
    Permission,
    InvalidRequest,
    MalformedResponse,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StreamFailureInfo {
    pub kind: StreamFailureKind,
    /// Provider's own error/stop identifier, e.g. "`overloaded_error`" or "SAFETY".
    #[serde(
        rename = "providerErrorType",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub provider_error_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    #[serde(rename = "requestId", default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    /// Server-requested wait before retrying (Retry-After header or reset info), in milliseconds.
    #[serde(
        rename = "retryAfterMs",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub retry_after_ms: Option<u64>,
    /// Truncated raw provider payload for post-mortems.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw: Option<String>,
}

impl StreamFailureInfo {
    #[must_use]
    pub fn unknown() -> Self {
        Self {
            kind: StreamFailureKind::Unknown,
            provider_error_type: None,
            status: None,
            request_id: None,
            retry_after_ms: None,
            raw: None,
        }
    }
}

/// A stream failure carrying structured classification info.
#[derive(Debug, Clone, PartialEq)]
pub struct StreamFailureError {
    pub message: String,
    pub info: StreamFailureInfo,
}

impl std::fmt::Display for StreamFailureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for StreamFailureError {}

/// Connection-level transport failure kinds: connect failures, request
/// timeouts, and peer resets before a response arrived.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionErrorKind {
    /// The transport could not be established (refused, unreachable, DNS).
    Connect,
    /// The request exceeded its configured deadline.
    Timeout,
    /// The peer closed or reset the connection before a response arrived.
    Reset,
}

/// Errors raised by provider HTTP/SSE plumbing, carrying the raw pieces the TS
/// reference extracts from provider SDK exceptions.
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderHttpError {
    pub message: String,
    pub status: Option<u16>,
    pub body: Option<String>,
    pub headers: std::collections::HashMap<String, String>,
    pub request_id: Option<String>,
    /// The TS SDK error class name recorded in the `provider_stream_failure`
    /// diagnostic (e.g. "`BadRequestError`", "`CodexApiError`", "`SDKError`"); the
    /// `ProviderHttpError` internal fallback when unset.
    pub sdk_name: Option<String>,
    /// Server-requested wait already resolved by the provider (Retry-After
    /// header, `resets_at` body); overrides header re-parsing, like the TS
    /// `err.retryAfterMs` field takes precedence over `parseRetryAfterMs`.
    pub retry_after_ms: Option<u64>,
    /// The provider error's own wire `code` (TS `err.code`), which the
    /// classification prefers over the class name when the body carries no
    /// error type.
    pub provider_error_type: Option<String>,
}

impl std::fmt::Display for ProviderHttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ProviderHttpError {}

/// A connection-level transport failure. `Display` is the user-facing text
/// the TS binary surfaces for the provider SDK's connection error (the
/// openai/anthropic SDK family's fixed strings); the raw `cause` is kept for
/// logging.
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderConnectionError {
    pub kind: ConnectionErrorKind,
    pub cause: String,
}

impl ProviderConnectionError {
    /// The user-facing text the TS binary surfaces for this failure.
    #[must_use]
    pub fn message(&self) -> String {
        match self.kind {
            ConnectionErrorKind::Timeout => "Request timed out.".to_string(),
            ConnectionErrorKind::Connect | ConnectionErrorKind::Reset => {
                "Connection error.".to_string()
            }
        }
    }
}

/// Unified provider error used across the crate.
#[derive(Debug, Clone, PartialEq)]
pub enum ProviderError {
    StreamFailure(StreamFailureError),
    Http(ProviderHttpError),
    Connection(ProviderConnectionError),
    /// Plain error message; classified from its text like unrecognized TS errors.
    Message(String),
    Aborted,
}

impl std::fmt::Display for ProviderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProviderError::StreamFailure(e) => write!(f, "{}", e.message),
            ProviderError::Http(e) => write!(f, "{}", e.message),
            ProviderError::Connection(e) => f.write_str(&e.message()),
            ProviderError::Message(m) => f.write_str(m),
            ProviderError::Aborted => f.write_str("Request was aborted"),
        }
    }
}

impl std::error::Error for ProviderError {}

impl ProviderError {
    /// Build an HTTP error from a status code and response body, classifying
    /// the failure from the body text like the TS `stream-failure.ts` parser.
    #[must_use]
    pub fn from_http_status_body(
        status: u16,
        body: &str,
        headers: std::collections::HashMap<String, String>,
    ) -> Self {
        // The OpenAI SDK surfaces `400 <body>` as the error message; the
        // classification pipeline reads the structured `body` field, and the
        // user-facing message is rebuilt from the classified parts.
        let message = if body.trim().is_empty() {
            format!("{status}")
        } else {
            format!("{status} {body}")
        };
        let http_error = ProviderHttpError {
            message,
            status: Some(status),
            body: Some(body.to_string()),
            headers,
            request_id: None,
            sdk_name: None,
            retry_after_ms: None,
            provider_error_type: None,
        };
        let parts = extract_parts_from_http(&http_error);
        if parts.info.kind == StreamFailureKind::Unknown {
            ProviderError::Http(http_error)
        } else {
            ProviderError::Http(ProviderHttpError {
                message: stream_failure_message(&parts.info, parts.detail.as_deref()),
                ..http_error
            })
        }
    }
}

impl From<StreamFailureError> for ProviderError {
    fn from(value: StreamFailureError) -> Self {
        ProviderError::StreamFailure(value)
    }
}

impl From<ProviderHttpError> for ProviderError {
    fn from(value: ProviderHttpError) -> Self {
        ProviderError::Http(value)
    }
}

/// The user-facing one-liner for a classified failure kind.
fn kind_message(kind: StreamFailureKind) -> &'static str {
    match kind {
        StreamFailureKind::Refusal => "Model refused to respond",
        StreamFailureKind::Safety => "Response blocked by provider safety filters",
        StreamFailureKind::PaymentRequired => "Provider requires payment",
        StreamFailureKind::Overloaded => "Provider overloaded",
        StreamFailureKind::RateLimit => "Provider rate limit exceeded",
        StreamFailureKind::ServerError => "Provider server error",
        StreamFailureKind::Auth => "Provider authentication failed",
        StreamFailureKind::Permission => "Provider denied access to the requested resource",
        StreamFailureKind::InvalidRequest => "Provider rejected the request",
        StreamFailureKind::MalformedResponse => "Provider returned a malformed response",
        StreamFailureKind::Unknown => "Provider stream failed",
    }
}

/// Build a user-facing message like "Provider overloaded (`overloaded_error`, 529) [`request_id`: `req_abc`]".
#[must_use]
pub fn stream_failure_message(info: &StreamFailureInfo, detail: Option<&str>) -> String {
    let mut qualifiers: Vec<String> = Vec::new();
    if let Some(provider_error_type) = &info.provider_error_type {
        qualifiers.push(provider_error_type.clone());
    }
    if let Some(status) = info.status {
        qualifiers.push(status.to_string());
    }
    let mut message = kind_message(info.kind).to_string();
    if !qualifiers.is_empty() {
        let _ = write!(message, " ({})", qualifiers.join(", "));
    }
    if let Some(detail) = detail {
        let _ = write!(message, ": {detail}");
    }
    if let Some(request_id) = &info.request_id {
        let _ = write!(message, " [request_id: {request_id}]");
    }
    message
}

#[must_use]
pub(crate) fn classify_stream_failure(
    provider_error_type: Option<&str>,
    status: Option<u16>,
) -> StreamFailureKind {
    let type_lower = provider_error_type.unwrap_or("").to_lowercase();
    // A 402 is a payment failure regardless of the body's `error.type`
    // text: gateways surface wallet drains as `insufficient_credits`,
    // `insufficient_balance`, `invalid_request_error`, or bare numeric
    // codes, and the pre-fix classification forked on exactly that text
    // (the same 402 retried as `unknown` or settled permanently as
    // `invalid_request` — the silent-arm diagnosis). The status wins:
    // credits do not refill inside a retry ladder.
    if status == Some(402) {
        return StreamFailureKind::PaymentRequired;
    }
    if type_lower == "refusal" {
        return StreamFailureKind::Refusal;
    }
    if SAFETY_PATTERN.is_match(&type_lower) {
        return StreamFailureKind::Safety;
    }
    if type_lower.contains("overloaded") || status == Some(529) {
        return StreamFailureKind::Overloaded;
    }
    // usage_not_included is Codex's plan-entitlement rejection, not bad credentials.
    if RATE_LIMIT_PATTERN.is_match(&type_lower) || status == Some(429) {
        return StreamFailureKind::RateLimit;
    }
    // Permission/403 shapes are entitlement or policy denials, not bad credentials: never auth-stale.
    if type_lower.contains("authentication")
        || type_lower.contains("unauthorized")
        || status == Some(401)
    {
        return StreamFailureKind::Auth;
    }
    if PERMISSION_PATTERN.is_match(&type_lower) || status == Some(403) {
        return StreamFailureKind::Permission;
    }
    if type_lower.contains("invalid_request")
        || type_lower.contains("not_found_error")
        || status == Some(400)
        || status == Some(404)
    {
        return StreamFailureKind::InvalidRequest;
    }
    if type_lower.contains("malformed") {
        return StreamFailureKind::MalformedResponse;
    }
    if type_lower.contains("api_error")
        || type_lower.contains("server_error")
        || type_lower.contains("unavailable")
        || status.is_some_and(|status| status >= 500)
    {
        return StreamFailureKind::ServerError;
    }
    StreamFailureKind::Unknown
}

/// Failure for a stream that terminated with a provider stop/finish reason that
/// maps to "error" (e.g. Anthropic "refusal", Gemini "SAFETY").
pub fn stream_failure_from_stop_reason(
    raw_stop_reason: Option<&str>,
    request_id: Option<&str>,
) -> StreamFailureError {
    let mut info = StreamFailureInfo {
        kind: match raw_stop_reason {
            Some(reason) => classify_stream_failure(Some(reason), None),
            None => StreamFailureKind::Unknown,
        },
        provider_error_type: raw_stop_reason.map(std::string::ToString::to_string),
        request_id: request_id.map(std::string::ToString::to_string),
        status: None,
        retry_after_ms: None,
        raw: None,
    };
    if info.kind == StreamFailureKind::Unknown
        && raw_stop_reason.is_some_and(|reason| reason.to_lowercase().contains("malformed"))
    {
        info.kind = StreamFailureKind::MalformedResponse;
    }
    let message = match raw_stop_reason {
        Some(_) => stream_failure_message(&info, None),
        None => {
            stream_failure_message(&info, Some("stream ended with an error and no stop reason"))
        }
    };
    StreamFailureError { message, info }
}

const MAX_RAW_LENGTH: usize = 2000;

#[must_use]
pub(crate) fn truncate_raw_payload(raw: &str) -> String {
    if raw.len() > MAX_RAW_LENGTH {
        // Match the TS slice-by-16-bit-code-unit behavior closely enough for
        // post-mortem truncation while staying on char boundaries in Rust.
        let mut end = MAX_RAW_LENGTH;
        while end > 0 && !raw.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}\u{2026}", &raw[..end])
    } else {
        raw.to_string()
    }
}

// The HTTP `retry-after` parsing family lives in the child module
// (stream_failure::http_retry); `parse_retry_after_ms` keeps its `pub` level
// (the pub(crate) re-export serves its external importer) and `header_value`
// gets ONE pub(super) bump (the facade's extract_parts calls);
// `ExtractedParts` re-homes facade-side (its consumer is facade-resident).
mod http_retry;
use http_retry::header_value;
pub(crate) use http_retry::parse_retry_after_ms;

struct ExtractedParts {
    info: StreamFailureInfo,
    detail: Option<String>,
}

fn extract_parts_from_http(error: &ProviderHttpError) -> ExtractedParts {
    let mut body_type: Option<String> = None;
    let mut body_message: Option<String> = None;
    if let Some(body) = &error.body {
        if let Ok(parsed) = serde_json::from_str::<serde_json::Value>(body) {
            // Error bodies come nested differently per SDK: Anthropic/OpenAI expose
            // `error.error = {type|code, message}` (sometimes doubly nested).
            let mut node = &parsed;
            if let Some(nested) = node.get("error") {
                if nested.is_object() {
                    // A doubly nested `error.error = {type|code, message}`
                    // wins over the single `error` wrapper.
                    node = nested
                        .get("error")
                        .filter(|inner| inner.is_object())
                        .unwrap_or(nested);
                }
            }
            if let Some(value) = node.get("type").or_else(|| node.get("code")) {
                if let Some(text) = value.as_str() {
                    body_type = Some(text.to_string());
                }
            }
            if let Some(value) = node.get("message") {
                if let Some(text) = value.as_str() {
                    body_message = Some(text.to_string());
                }
            }
        }
    }

    let header_request_id = header_value(&error.headers, "request-id")
        .or_else(|| header_value(&error.headers, "x-request-id"));
    let request_id = error.request_id.clone().or(header_request_id);
    // An error-resolved wait (Retry-After vs resets_at maximum) overrides the
    // raw header, like the TS `err.retryAfterMs` field takes precedence.
    let retry_after_ms = error
        .retry_after_ms
        .or_else(|| parse_retry_after_ms(&error.headers));

    // TS `extractStreamFailureParts`: the SDK error's own `code` field and
    // then its class `name` stand in for the provider error type when the
    // body does not carry one.
    let provider_error_type = body_type
        .or_else(|| error.provider_error_type.clone())
        .or_else(|| error.sdk_name.clone());
    let mut kind = classify_stream_failure(
        provider_error_type
            .as_deref()
            .or(Some(error.message.as_str())),
        error.status,
    );
    // Message text is too weak for these verdicts: without a structured type, only the status decides.
    if (kind == StreamFailureKind::Auth || kind == StreamFailureKind::Permission)
        && provider_error_type.is_none()
    {
        kind = classify_stream_failure(None, error.status);
    }

    ExtractedParts {
        info: StreamFailureInfo {
            kind,
            provider_error_type,
            status: error.status,
            request_id,
            retry_after_ms,
            raw: None,
        },
        detail: body_message,
    }
}

/// Best-effort extraction of structured failure info from any provider error.
pub(crate) fn extract_stream_failure_info(error: &ProviderError) -> StreamFailureInfo {
    match error {
        ProviderError::StreamFailure(failure) => failure.info.clone(),
        ProviderError::Http(http) => extract_parts_from_http(http).info,
        // The TS connection errors never classify ("Error" matches no kind
        // pattern) and record no provider error type.
        ProviderError::Connection(_) | ProviderError::Aborted => StreamFailureInfo::unknown(),
        ProviderError::Message(message) => StreamFailureInfo {
            kind: classify_stream_failure(Some(message), None),
            ..StreamFailureInfo::unknown()
        },
    }
}

/// User-facing message for a thrown stream error: a classified one-liner with
/// the provider's own short message, never the raw payload/trace. Unrecognized
/// errors pass through verbatim so their text (which downstream retry matching
/// may depend on) is preserved.
#[must_use]
pub fn format_stream_failure_message(error: &ProviderError) -> String {
    match error {
        ProviderError::StreamFailure(failure) => failure.message.clone(),
        ProviderError::Aborted => "Request was aborted".to_string(),
        ProviderError::Connection(connection) => connection.message(),
        ProviderError::Http(http) => {
            let parts = extract_parts_from_http(http);
            if parts.info.kind == StreamFailureKind::Unknown {
                http.message.clone()
            } else {
                stream_failure_message(&parts.info, parts.detail.as_deref())
            }
        }
        ProviderError::Message(message) => message.clone(),
    }
}

pub(crate) fn diagnostic_error_info(error: &ProviderError) -> DiagnosticErrorInfo {
    let (name, message, code) = match error {
        ProviderError::StreamFailure(_) => (
            Some("StreamFailureError".to_string()),
            error.to_string(),
            None,
        ),
        // The TS diagnostic records the provider SDK's error class name
        // ("BadRequestError", "APIError", "SDKError", ...); the provider sets
        // it where it builds the HTTP error, falling back to the internal
        // name for raw plumbing errors.
        // The TS Stainless-generated SDK errors (openai, anthropic, azure)
        // do not set `error.name`, so JS records the inherited plain "Error";
        // providers whose SDK names the class record it (mistral "SDKError",
        // codex "CodexApiError", google "ApiError", AWS exception names).
        ProviderError::Http(http) => (
            Some(http.sdk_name.clone().unwrap_or_else(|| "Error".to_string())),
            error.to_string(),
            None,
        ),
        ProviderError::Connection(_) => (Some("Error".to_string()), error.to_string(), None),
        ProviderError::Message(_) => (None, error.to_string(), None),
        ProviderError::Aborted => (
            Some("AbortError".to_string()),
            "Request was aborted".to_string(),
            None,
        ),
    };
    DiagnosticErrorInfo {
        name,
        message,
        stack: None,
        code,
        rest: Map::default(),
    }
}

/// Short, char-boundary-safe error message for the JSONL log: never the
/// provider payload, always a prefix of the already-sanitized message.
fn log_message(message: &str) -> &str {
    const MAX_LOG_MESSAGE: usize = 200;
    if message.len() <= MAX_LOG_MESSAGE {
        return message;
    }
    let mut end = MAX_LOG_MESSAGE;
    while end > 0 && !message.is_char_boundary(end) {
        end -= 1;
    }
    &message[..end]
}

/// Record a terminal stream failure on the message (structured diagnostic that
/// persists to session JSONL) and emit one structured log line. Call from the
/// provider's terminal catch after `stop_reason/error_message` are set; no-op for
/// user-initiated aborts.
pub(crate) fn record_stream_failure(
    model: (&str, &str, &str),
    output: &mut AssistantMessage,
    error: &ProviderError,
) {
    if output.stop_reason != crate::types::StopReason::Error {
        return;
    }
    let info = extract_stream_failure_info(error);
    let info_json = serde_json::to_value(&info).unwrap_or(serde_json::Value::Null);
    append_assistant_message_diagnostic(
        output,
        create_assistant_message_diagnostic(
            "provider_stream_failure",
            Some(diagnostic_error_info(error)),
            Some(info_json),
        ),
    );
    let raw_message = error.to_string();
    let error_message = output.error_message.clone().unwrap_or_default();
    let cause = if raw_message == error_message {
        None
    } else {
        Some(truncate_raw_payload(&raw_message))
    };
    // One structured failure per terminal error: class first, message short.
    tracing::error!(
        target: "ai.provider",
        event = "stream_error",
        provider = model.0,
        model = model.1,
        api = model.2,
        kind = ?info.kind,
        status = info.status,
        provider_error_type = info.provider_error_type,
        request_id = info.request_id,
        message = log_message(&error_message),
        cause,
    );
    // A server-requested wait is the only retry this layer knows about; the
    // retry ladder itself is host-owned.
    if let Some(retry_after_ms) = info.retry_after_ms {
        tracing::warn!(
            target: "ai.provider",
            event = "request_retry",
            provider = model.0,
            model = model.1,
            attempt = 1,
            retry_after_ms,
            reason = ?info.kind,
        );
    }
}

// The inline unit battery lives in the child module (stream_failure::tests);
// its use-super glob resolves through this facade's bindings.
#[cfg(test)]
mod tests;
