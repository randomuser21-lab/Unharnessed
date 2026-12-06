//! Inbound event frames: the newline-delimited JSON the runtime writes on its
//! private protocol dup of fd 1, parsed into typed events.

use serde::Deserialize;
use serde::de::{Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::Value;

/// One parsed event frame.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    Ready {
        protocol: i64,
    },
    Stdout {
        id: Option<String>,
        text: String,
    },
    Stderr {
        id: Option<String>,
        text: String,
    },
    Result {
        id: String,
        text: String,
    },
    Display {
        id: Option<String>,
        data: Value,
    },
    HostRequest {
        id: String,
        data: Value,
    },
    Error {
        id: Option<String>,
        ename: String,
        evalue: String,
        traceback: Vec<String>,
    },
    Done {
        id: String,
        fields: Value,
    },
}

/// A lenient scalar: every JSON value is accepted, but only a string carries
/// text. This is `Value::as_str().unwrap_or(default)` in typed form — null,
/// numbers, objects and arrays all fall back to the caller's default.
#[derive(Debug, Clone)]
enum LenientString {
    Text(String),
    Null,
    Other,
}

impl LenientString {
    fn text(&self) -> Option<&str> {
        match self {
            Self::Text(text) => Some(text),
            Self::Null | Self::Other => None,
        }
    }

    /// Move the text out instead of copying it, for callers that need an
    /// owned `String` (the `text` field in typed events).
    fn into_text(self) -> Option<String> {
        match self {
            Self::Text(text) => Some(text),
            Self::Null | Self::Other => None,
        }
    }

    /// Restore the original wire value for `done.fields` (bulk kinds keep
    /// every field the host reads, not just the typed ones).
    fn into_value(self) -> Value {
        match self {
            Self::Text(text) => Value::String(text),
            Self::Null | Self::Other => Value::Null,
        }
    }
}

impl<'de> Deserialize<'de> for LenientString {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct LenientVisitor;

        impl<'de> Visitor<'de> for LenientVisitor {
            type Value = LenientString;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a string or any JSON value")
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(LenientString::Text(value.to_owned()))
            }

            fn visit_string<E: serde::de::Error>(self, value: String) -> Result<Self::Value, E> {
                Ok(LenientString::Text(value))
            }

            fn visit_unit<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(LenientString::Null)
            }

            fn visit_none<E: serde::de::Error>(self) -> Result<Self::Value, E> {
                Ok(LenientString::Null)
            }

            fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(LenientString::Other)
            }

            fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(LenientString::Other)
            }

            fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(LenientString::Other)
            }

            fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(LenientString::Other)
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(LenientString::Other)
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(LenientString::Other)
            }
        }

        deserializer.deserialize_any(LenientVisitor)
    }
}

/// Keep the distinction between a missing `data` field (bulk kinds treat it
/// as `Null`) and an explicit `"data": null` (a `done` frame keeps that key).
fn present_value<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

/// Common frames parse straight into typed fields: one string allocation per
/// text field instead of a whole `Value` tree. Bulk payloads — `data` on
/// `display/host_request` and the full field set of `done` — stay generic
/// `Value`s, so nothing the host reads (attachments, host requests, `resource`)
/// is dropped.
#[derive(Deserialize)]
struct Frame {
    #[serde(default)]
    event: Option<LenientString>,
    #[serde(default)]
    id: Option<LenientString>,
    #[serde(default)]
    text: Option<LenientString>,
    #[serde(default, deserialize_with = "present_value")]
    data: Option<Value>,
    #[serde(flatten)]
    extra: serde_json::Map<String, Value>,
}

/// Parse one protocol line into an event, or explain why the frame is invalid.
///
/// `done` and `host_request` route strictly by non-empty string id (the
/// runtime mints uuid hex ids and echoes the host's uuids); silently dropping
/// an id-less one would leave the awaiting request unsettled forever.
///
/// # Errors
///
/// Returns a human-readable error string when the line is not valid JSON,
/// is not a JSON object, names an unknown protocol event, or frames an
/// id-less `done`, `result`, or `host_request`.
pub fn parse_event(line: &str) -> Result<Event, String> {
    let frame: Frame = if let Ok(frame) = serde_json::from_str(line) {
        frame
    } else {
        // A typed parse only fails on malformed JSON or a non-object root.
        // Re-parse (the rare failure path) to keep the exact old diagnostic.
        let value: Value = serde_json::from_str(line)
            .map_err(|_| format!("unparseable protocol line: {}", clip(line)))?;
        if !value.is_object() {
            return Err(format!("non-object protocol line: {}", clip(line)));
        }
        return Err(format!("unknown protocol event: {}", clip(line)));
    };
    let Some(kind) = frame.event.as_ref().and_then(LenientString::text) else {
        return Err(format!("unknown protocol event: {}", clip(line)));
    };
    let known = matches!(
        kind,
        "ready" | "stdout" | "stderr" | "result" | "display" | "host_request" | "error" | "done"
    );
    if !known {
        return Err(format!("unknown protocol event: {}", clip(line)));
    }
    // Classify through the borrowed `kind`, then consume each field by value:
    // `into_text` moves the already-allocated `String` instead of copying it,
    // and `text` is only built for the kinds that need it (notably not `done`).
    match kind {
        "ready" => Ok(Event::Ready {
            protocol: frame
                .extra
                .get("protocol")
                .and_then(Value::as_i64)
                .unwrap_or(-1),
        }),
        "stdout" | "stderr" => {
            let id = frame.id.and_then(LenientString::into_text);
            let text = frame
                .text
                .and_then(LenientString::into_text)
                .unwrap_or_default();
            Ok(if kind == "stdout" {
                Event::Stdout { id, text }
            } else {
                Event::Stderr { id, text }
            })
        }
        "result" => {
            let id = frame
                .id
                .and_then(LenientString::into_text)
                .ok_or_else(|| format!("result frame without id: {}", clip(line)))?;
            let text = frame
                .text
                .and_then(LenientString::into_text)
                .unwrap_or_default();
            Ok(Event::Result { id, text })
        }
        "display" => Ok(Event::Display {
            id: frame.id.and_then(LenientString::into_text),
            data: frame.data.unwrap_or(Value::Null),
        }),
        "host_request" => {
            let id = frame
                .id
                .and_then(LenientString::into_text)
                .ok_or_else(|| format!("host_request frame without id: {}", clip(line)))?;
            Ok(Event::HostRequest {
                id,
                data: frame.data.unwrap_or(Value::Null),
            })
        }
        "error" => Ok(Event::Error {
            id: frame.id.and_then(LenientString::into_text),
            ename: frame
                .extra
                .get("ename")
                .and_then(Value::as_str)
                .unwrap_or("Error")
                .to_owned(),
            evalue: frame
                .extra
                .get("evalue")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            traceback: frame
                .extra
                .get("traceback")
                .and_then(Value::as_array)
                .map(|array| {
                    array
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default(),
        }),
        "done" => {
            let id = frame
                .id
                .and_then(LenientString::into_text)
                .ok_or_else(|| format!("done frame without id: {}", clip(line)))?;
            let mut fields = frame.extra;
            fields.insert(
                "event".to_owned(),
                Value::String(
                    frame
                        .event
                        .and_then(LenientString::into_text)
                        .unwrap_or_default(),
                ),
            );
            fields.insert("id".to_owned(), Value::String(id.clone()));
            if let Some(text) = frame.text {
                fields.insert("text".to_owned(), text.into_value());
            }
            if let Some(data) = frame.data {
                fields.insert("data".to_owned(), data);
            }
            Ok(Event::Done {
                id,
                fields: Value::Object(fields),
            })
        }
        _ => unreachable!("kind validated above"),
    }
}

fn clip(line: &str) -> &str {
    match line.char_indices().nth(200).map(|(i, _)| i) {
        Some(i) => &line[..i],
        None => line,
    }
}
