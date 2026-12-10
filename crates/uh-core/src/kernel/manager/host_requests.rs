//! Host request handling: execute-side requests answered by the host
//! (harness/etc.) and their settle/exit waits.

use serde::ser::{SerializeMap, Serializer as _};
use serde::Serialize;

use super::{
    anyhow, lock, Arc, Duration, HostRequestPayload, Inner, Value, MAX_HANDLED_HOST_REQUEST_IDS,
};

/// The two shapes of a `host_reply` `data` payload. Serialized directly into
/// the write buffer so `type`, `id`, `data` and, inside `data`, `status` then
/// `result`/`error` land in exactly that order (the order the old `json!`
/// tree produced), with `serde_json`'s usual escaping.
enum ReplyData<'a> {
    Ok(&'a Value),
    Err(String),
}

impl Serialize for ReplyData<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(2))?;
        match self {
            Self::Ok(result) => {
                map.serialize_entry("status", "ok")?;
                map.serialize_entry("result", *result)?;
            }
            Self::Err(error) => {
                map.serialize_entry("status", "error")?;
                map.serialize_entry("error", error)?;
            }
        }
        map.end()
    }
}

/// The cell source attached to a host request is capped at this many
/// characters (TS #2475: `MAX_CELL_SOURCE_CHARS`, repl-manager.ts:81-82):
/// the spawning cell's source rides on every host request it triggers, and
/// an uncapped multi-KB cell re-shipped per progress note (and persisted
/// per child as spawn code) dwarfs the request it tags.
const MAX_CELL_SOURCE_CHARS: usize = 2 * 1024;

/// Cap a cell source for host-request attachment: a source within the cap
/// passes verbatim; a longer one keeps the first `MAX_CELL_SOURCE_CHARS`
/// characters and carries the truncation marker so the consumer knows the
/// prefix is partial (TS repl-manager.ts:110-111's cap helper).
///
/// Applied both when the source is retained (so a large cell is never held in
/// full) and when it is attached. The cap is idempotent, so capping twice is
/// byte-identical to capping once.
pub(super) fn cap_cell_source(code: &str) -> String {
    if code.chars().count() <= MAX_CELL_SOURCE_CHARS {
        code.to_string()
    } else {
        let head: String = code.chars().take(MAX_CELL_SOURCE_CHARS).collect();
        format!("{head}\n[... cell source truncated at {MAX_CELL_SOURCE_CHARS} chars ...]")
    }
}

// ---------------------------------------------------------------------------
// Host requests
// ---------------------------------------------------------------------------

impl Inner {
    /// Dispatch one typed request from kernel code to the registered handler
    /// and reply over the protocol. Unhandled requests answer with an error.
    pub(crate) fn start_host_request(self: &Arc<Self>, request_id: &str, data: Value) {
        let inner = Arc::clone(self);
        let request_id = request_id.to_string();
        // Hold the guard from the dedup check through registration. A teardown
        // taking `host_inflight` between the spawn and the set insertion would
        // drain a set without this task, run its handler past shutdown, and
        // race its reply against the pipe teardown.
        let mut g = lock(&self.guarded);
        {
            let (seen, order) = &mut g.handled_host_request_ids;
            if seen.contains(request_id.as_str()) {
                return;
            }
            seen.insert(request_id.clone());
            order.push_back(request_id.clone());
            while seen.len() > MAX_HANDLED_HOST_REQUEST_IDS {
                if let Some(oldest) = order.pop_front() {
                    seen.remove(&oldest);
                } else {
                    break;
                }
            }
        }
        // Correlate the request with its cell at *emit* time, under the same
        // guard as the dedup. Reading `active_execution` inside the detached
        // task can attribute a late-scheduled request from cell A to cell B
        // once B has become active; the last cell's source is the fallback for
        // detached asyncio spawns that fire after their cell went idle.
        let cell_source = g
            .active_execution
            .as_ref()
            .map(|e| Arc::clone(&e.code))
            .or_else(|| g.last_cell_code.as_ref().map(Arc::clone));
        // Reap completed tasks first so the set stays bounded by the number
        // of requests actually in flight, not by completed history (R21).
        while g.host_inflight.try_join_next().is_some() {}
        g.host_inflight.spawn(async move {
            let result = inner.handle_host_request(data, cell_source).await;
            let reply = match &result {
                Ok(value) => ReplyData::Ok(value),
                Err(error) => {
                    let message = format!("{error:#}");
                    inner.append_diagnostic(&format!(
                        "host request failed for {request_id}: {message}"
                    ));
                    ReplyData::Err(message)
                }
            };
            let mut buffer = Vec::with_capacity(128);
            let mut serialize = || {
                let mut serializer = serde_json::Serializer::new(&mut buffer);
                let mut map = serializer.serialize_map(None)?;
                map.serialize_entry("type", "host_reply")?;
                map.serialize_entry("id", &request_id)?;
                map.serialize_entry("data", &reply)?;
                map.end()
            };
            let write = serialize();
            if let Err(error) = write {
                inner.append_diagnostic(&format!(
                    "failed to serialize host request reply for {request_id}: {error:#}"
                ));
                return;
            }
            buffer.push(b'\n');
            if let Err(error) = inner.write_line_bytes(&buffer).await {
                inner.append_diagnostic(&format!(
                    "failed to send host request reply for {request_id}: {error:#}"
                ));
            }
        });
    }

    async fn handle_host_request(
        &self,
        mut data: Value,
        cell_source: Option<Arc<str>>,
    ) -> anyhow::Result<Value> {
        // Take ownership of the payload: cell source is appended in place,
        // preserving the runtime's key order without cloning the whole object.
        if !data.is_object() {
            return Err(anyhow!("host request payload must be an object"));
        }
        let request_type = data
            .as_object()
            .and_then(|obj| obj.get("type"))
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .ok_or_else(|| anyhow!("host request payload must have a string type"))?
            .to_string();
        let handler = self
            .options
            .host_handlers
            .get(&request_type)
            .ok_or_else(|| {
                anyhow!("host request type \"{request_type}\" is not available in this session")
            })?
            .clone();
        // Tag the request with the cell captured when its event was emitted:
        // the detached task may run after a different cell became active.
        // Both retention sources are already capped, and the cap is idempotent.
        let cell_source_code = cell_source.as_deref().map(cap_cell_source);
        if let Some(code) = &cell_source_code {
            // `preserve_order` maps append at the end, exactly where the old
            // clone-then-insert put the key.
            if let Some(obj) = data.as_object_mut() {
                obj.insert("cellSourceCode".to_string(), Value::String(code.clone()));
            }
        }
        handler(HostRequestPayload {
            data,
            cell_source_code,
        })
        .await
    }

    /// Wait (bounded) for the in-flight host request tasks to settle.
    pub(crate) async fn wait_for_host_requests_to_settle(
        &self,
        mut tasks: tokio::task::JoinSet<()>,
        timeout_ms: u64,
    ) {
        // On timeout the future (and the set) is dropped, aborting any
        // remaining handler instead of detaching it past teardown.
        let all = async { while tasks.join_next().await.is_some() {} };
        if tokio::time::timeout(Duration::from_millis(timeout_ms), all)
            .await
            .is_err()
        {
            self.append_diagnostic(&format!(
                "timed out waiting {timeout_ms}ms for host request task(s) during shutdown"
            ));
        }
    }

    pub(crate) async fn wait_for_kernel_exit(&self) {
        let exit_rx = match lock(&self.child).as_ref() {
            Some(child) => child.exit_rx.clone(),
            None => return,
        };
        let mut exit_rx = exit_rx;
        if exit_rx.borrow().is_some() {
            return;
        }
        loop {
            if exit_rx.borrow().is_some() {
                return;
            }
            if exit_rx.changed().await.is_err() {
                return;
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    fn marker() -> String {
        format!("\n[... cell source truncated at {MAX_CELL_SOURCE_CHARS} chars ...]")
    }

    #[test]
    fn a_source_within_the_cap_attaches_verbatim() {
        let code = "x".repeat(MAX_CELL_SOURCE_CHARS);
        assert_eq!(cap_cell_source(&code), code);
    }

    #[test]
    fn an_oversized_source_keeps_the_prefix_and_carries_the_marker() {
        let code = "x".repeat(MAX_CELL_SOURCE_CHARS + 1);
        let capped = cap_cell_source(&code);
        let expected = format!("{}{}", "x".repeat(MAX_CELL_SOURCE_CHARS), marker());
        assert_eq!(capped, expected);
    }

    #[test]
    fn a_short_source_is_untouched() {
        let code = "print(1)";
        assert_eq!(cap_cell_source(code), code);
    }

    #[test]
    fn the_cap_lands_on_a_character_boundary() {
        // A multi-byte tail: the cap must slice by characters, never split one.
        let code = format!("{}{}", "é".repeat(MAX_CELL_SOURCE_CHARS), "é");
        let capped = cap_cell_source(&code);
        assert!(capped.starts_with(&"é".repeat(MAX_CELL_SOURCE_CHARS)));
        assert!(capped.ends_with(&marker()));
    }
}
