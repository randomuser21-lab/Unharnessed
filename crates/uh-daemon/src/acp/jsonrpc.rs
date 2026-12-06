//! The JSON-RPC frame shapes the ACP surface answers with.
//!
//! Framing, parsing and dispatch come from the official
//! `agent-client-protocol` SDK (see `transport.rs`); this module only
//! builds the response and notification values the handlers queue, plus the
//! JSON-RPC error codes they carry. One frame per line, as the SDK writes
//! them.

use serde_json::{json, Value};

/// The method is not part of the served ACP surface.
pub const METHOD_NOT_FOUND: i64 = -32601;
/// The method exists but a parameter failed validation.
pub const INVALID_PARAMS: i64 = -32602;
/// A handler failed while processing the request.
pub const INTERNAL_ERROR: i64 = -32603;

/// The wire form of an SDK request id (a string or a number).
pub fn id_value(id: &agent_client_protocol::RawJsonRpcId) -> Value {
    serde_json::to_value(id).unwrap_or(Value::Null)
}

/// The key a response frame is parked under: the id's serialized form, so a
/// string id and its JSON spelling never collide.
pub fn id_key(id: &Value) -> String {
    id.to_string()
}

/// A successful response frame.
pub fn response(id: &Value, result: &Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

/// An error response frame. `data` rides under the error object.
pub fn error_response(id: &Value, code: i64, message: &str, data: Option<&Value>) -> Value {
    let error = match data {
        Some(data) => json!({ "code": code, "message": message, "data": data }),
        None => json!({ "code": code, "message": message }),
    };
    json!({ "jsonrpc": "2.0", "id": id, "error": error })
}

/// A notification frame (no id, no response expected).
pub fn notification(method: &str, params: &Value) -> Value {
    json!({ "jsonrpc": "2.0", "method": method, "params": params })
}
