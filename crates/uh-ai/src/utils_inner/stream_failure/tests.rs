//! The stream-failure unit battery: the classification tables, the retry
//! parsing, and the wire shapes.
use super::*;
use std::collections::HashMap;

#[test]
fn classifies_provider_error_types() {
    assert_eq!(
        classify_stream_failure(Some("refusal"), None),
        StreamFailureKind::Refusal
    );
    assert_eq!(
        classify_stream_failure(Some("SAFETY"), None),
        StreamFailureKind::Safety
    );
    assert_eq!(
        classify_stream_failure(Some("overloaded_error"), None),
        StreamFailureKind::Overloaded
    );
    assert_eq!(
        classify_stream_failure(Some("other"), Some(529)),
        StreamFailureKind::Overloaded
    );
    assert_eq!(
        classify_stream_failure(Some("rate_limit_error"), None),
        StreamFailureKind::RateLimit
    );
    assert_eq!(
        classify_stream_failure(Some("usage_not_included"), None),
        StreamFailureKind::RateLimit
    );
    assert_eq!(
        classify_stream_failure(Some("other"), Some(429)),
        StreamFailureKind::RateLimit
    );
    assert_eq!(
        classify_stream_failure(Some("authentication_error"), None),
        StreamFailureKind::Auth
    );
    assert_eq!(
        classify_stream_failure(Some("forbidden"), None),
        StreamFailureKind::Permission
    );
    assert_eq!(
        classify_stream_failure(Some("invalid_request_error"), None),
        StreamFailureKind::InvalidRequest
    );
    assert_eq!(
        classify_stream_failure(Some("api_error"), None),
        StreamFailureKind::ServerError
    );
    assert_eq!(
        classify_stream_failure(Some("other"), Some(503)),
        StreamFailureKind::ServerError
    );
    assert_eq!(
        classify_stream_failure(Some("weird"), None),
        StreamFailureKind::Unknown
    );
    // A 402 classifies by status, before any body-text pattern: the
    // same wallet drain must not fork on the response body's
    // `error.type` text (the silent-arm diagnosis — variant A
    // retried 13-15s on a dead wallet, variant B settled silently).
    assert_eq!(
        classify_stream_failure(Some("insufficient_credits"), Some(402)),
        StreamFailureKind::PaymentRequired
    );
    assert_eq!(
        classify_stream_failure(Some("invalid_request_error"), Some(402)),
        StreamFailureKind::PaymentRequired
    );
    assert_eq!(
        classify_stream_failure(None, Some(402)),
        StreamFailureKind::PaymentRequired
    );
}

#[test]
fn builds_user_facing_messages() {
    let info = StreamFailureInfo {
        kind: StreamFailureKind::Overloaded,
        provider_error_type: Some("overloaded_error".into()),
        status: Some(529),
        request_id: Some("req_abc".into()),
        retry_after_ms: None,
        raw: None,
    };
    assert_eq!(
        stream_failure_message(&info, Some("slow down")),
        "Provider overloaded (overloaded_error, 529): slow down [request_id: req_abc]"
    );
}

/// The classified shape the anthropic/openai-responses providers surface
/// (`formatStreamFailureMessage`): kind text, parenthesized qualifiers
/// (provider type and/or status), detail after the colon.
#[test]
fn classified_message_with_parenthesized_status() {
    let status_only = StreamFailureInfo {
        kind: StreamFailureKind::InvalidRequest,
        provider_error_type: None,
        status: Some(400),
        request_id: None,
        retry_after_ms: None,
        raw: None,
    };
    assert_eq!(
        stream_failure_message(&status_only, Some("bad request")),
        "Provider rejected the request (400): bad request"
    );
    assert_eq!(
        stream_failure_message(&status_only, None),
        "Provider rejected the request (400)"
    );
}

#[test]
fn stop_reason_failures() {
    let err = stream_failure_from_stop_reason(Some("refusal"), None);
    assert_eq!(err.info.kind, StreamFailureKind::Refusal);
    assert_eq!(err.message, "Model refused to respond (refusal)");

    let missing = stream_failure_from_stop_reason(None, None);
    assert_eq!(
        missing.message,
        "Provider stream failed: stream ended with an error and no stop reason"
    );
}

#[test]
fn truncates_raw_payload() {
    let long = "x".repeat(2500);
    let truncated = truncate_raw_payload(&long);
    assert_eq!(truncated.chars().count(), 2001);
    assert!(truncated.ends_with('\u{2026}'));
}

#[test]
fn parses_retry_after_headers() {
    let mut headers = std::collections::HashMap::new();
    headers.insert("retry-after-ms".to_string(), "250".to_string());
    assert_eq!(parse_retry_after_ms(&headers), Some(250));
    headers.clear();
    headers.insert("retry-after".to_string(), "3".to_string());
    assert_eq!(parse_retry_after_ms(&headers), Some(3000));
}

/// Connection-level failures carry the openai/anthropic SDK family's fixed
/// texts the TS binary surfaces, never classify, and record the plain
/// `Error` name with no error code.
#[test]
fn connection_error_texts() {
    let connect = ProviderError::Connection(ProviderConnectionError {
        kind: ConnectionErrorKind::Connect,
        cause: "tcp connect error".to_string(),
    });
    let timeout = ProviderError::Connection(ProviderConnectionError {
        kind: ConnectionErrorKind::Timeout,
        cause: "request exceeded the 10000ms timeout".to_string(),
    });
    assert_eq!(connect.to_string(), "Connection error.");
    assert_eq!(timeout.to_string(), "Request timed out.");
    // The classified-format providers surface them verbatim too.
    assert_eq!(format_stream_failure_message(&connect), "Connection error.");
    // The classification is unknown, like the TS SDK connection errors,
    // and the openai/anthropic family records no error code.
    assert_eq!(
        extract_stream_failure_info(&connect),
        StreamFailureInfo::unknown()
    );
    // The TS Stainless SDK errors do not set `error.name`: JS records
    // the inherited plain "Error".
    assert_eq!(
        diagnostic_error_info(&connect).name.as_deref(),
        Some("Error")
    );
}

/// The TS `extractStreamFailureParts` fallback chain: a body without an
/// error type takes the SDK error's own class name, and an error-resolved
/// retry wait overrides the raw header.
#[test]
fn http_error_name_fallback_and_retry_override() {
    let error = ProviderError::Http(ProviderHttpError {
        // A type-less 429 body, like a google `ApiError` (its error
        // `code` is numeric): the qualifiers show the class name.
        message: "429 {\"error\":{\"code\":429}}".to_string(),
        status: Some(429),
        body: Some("{\"error\":{\"code\":429}}".to_string()),
        headers: HashMap::default(),
        request_id: None,
        sdk_name: Some("ApiError".to_string()),
        retry_after_ms: None,
        provider_error_type: None,
    });
    let info = extract_stream_failure_info(&error);
    assert_eq!(info.provider_error_type.as_deref(), Some("ApiError"));
    assert_eq!(info.kind, StreamFailureKind::RateLimit);
    assert_eq!(
        format_stream_failure_message(&error),
        "Provider rate limit exceeded (ApiError, 429)"
    );
    assert_eq!(
        diagnostic_error_info(&error).name.as_deref(),
        Some("ApiError")
    );

    // An explicit `err.code` beats both the body type and the class name,
    // and the error-resolved wait beats the header.
    let mut headers = std::collections::HashMap::new();
    headers.insert("retry-after".to_string(), "1".to_string());
    let error = ProviderError::Http(ProviderHttpError {
        message: "boom".to_string(),
        status: Some(429),
        body: None,
        headers,
        request_id: None,
        sdk_name: Some("CodexApiError".to_string()),
        retry_after_ms: Some(60_000),
        provider_error_type: Some("usage_limit_reached".to_string()),
    });
    let info = extract_stream_failure_info(&error);
    assert_eq!(
        info.provider_error_type.as_deref(),
        Some("usage_limit_reached")
    );
    assert_eq!(info.retry_after_ms, Some(60_000));
    assert_eq!(
        diagnostic_error_info(&error).name.as_deref(),
        Some("CodexApiError")
    );
}

/// The google `ApiError` carrier: the class name is the qualifier and
/// the classified form carries no detail (the genai `ApiError` exposes
/// no `.error` object to the TS classifier); unnamed plumbing errors
/// fall back to the plain JS "Error" the Stainless SDK family records.
#[test]
fn http_error_records_sdk_name() {
    let mut named = ProviderError::from_http_status_body(
        400,
        "{\"error\":{\"code\":400,\"message\":\"bad\"}}",
        HashMap::default(),
    );
    if let ProviderError::Http(http) = &mut named {
        http.sdk_name = Some("ApiError".to_string());
        http.body = None;
    }
    assert_eq!(
        diagnostic_error_info(&named).name.as_deref(),
        Some("ApiError")
    );
    assert_eq!(
        format_stream_failure_message(&named),
        "Provider rejected the request (ApiError, 400)"
    );

    let unnamed = ProviderError::from_http_status_body(
        400,
        "{\"error\":{\"type\":\"invalid_request_error\",\"message\":\"bad\"}}",
        HashMap::default(),
    );
    assert_eq!(
        diagnostic_error_info(&unnamed).name.as_deref(),
        Some("Error")
    );
    assert_eq!(
        format_stream_failure_message(&unnamed),
        "Provider rejected the request (invalid_request_error, 400): bad"
    );
}
