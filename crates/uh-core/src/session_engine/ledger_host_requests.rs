//! Kernel host-request handlers for the bundled `ledger` skill: the
//! `snake_case` bridge the Python REPL calls through `rlm.host_request`.

use serde_json::Value;

use crate::ledger::{LedgerDriver, LedgerHostResponse, LedgerKind};

/// Handle a `ledger.*` host request. The notes stay host-side; every reply
/// carries the full list, so one round trip is enough to read the ledger.
///
/// # Errors
///
/// Returns an error on an unknown request type, an invalid field (type,
/// kind, text or id), a full ledger, an unknown id, or a failed persist.
pub fn handle_ledger_host_request(
    request_type: &str,
    payload: &Value,
    driver: &mut LedgerDriver,
    session: &mut crate::session::manager::SessionManager,
) -> anyhow::Result<LedgerHostResponse> {
    let record = payload.as_object().cloned().unwrap_or_default();
    match request_type {
        "ledger.list" => Ok(LedgerHostResponse {
            entries: driver.state().entries.clone(),
        }),
        "ledger.add" => {
            let kind = record
                .get("kind")
                .and_then(Value::as_str)
                .and_then(LedgerKind::parse)
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "ledger.add kind must be one of goal, constraint, decision, ruled_out, exact_string, open_question, artifact"
                    )
                })?;
            let Some(text) = record.get("text").and_then(Value::as_str) else {
                anyhow::bail!("ledger.add text must be a string");
            };
            driver.add(session, kind, text)?;
            Ok(LedgerHostResponse {
                entries: driver.state().entries.clone(),
            })
        }
        "ledger.remove" => {
            let id = request_id(&record, request_type)?;
            driver.remove(session, id)?;
            Ok(LedgerHostResponse {
                entries: driver.state().entries.clone(),
            })
        }
        "ledger.clear" => {
            driver.clear(session)?;
            Ok(LedgerHostResponse {
                entries: driver.state().entries.clone(),
            })
        }
        _ => anyhow::bail!("unknown ledger request type \"{request_type}\""),
    }
}

fn request_id(record: &serde_json::Map<String, Value>, request_type: &str) -> anyhow::Result<u64> {
    record
        .get("id")
        .and_then(Value::as_u64)
        .filter(|id| *id > 0)
        .ok_or_else(|| anyhow::anyhow!("{request_type} id must be a positive integer"))
}
