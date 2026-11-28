//! Kernel host-request handlers for the bundled `todo` skill: the
//! `snake_case` bridge the Python REPL calls through `rlm.host_request`.

use serde_json::Value;

use crate::goals::GoalState;
use crate::session::manager::SessionManager;
use crate::todos::{TodoDriver, TodoGoal, TodoHostResponse, TodoState, TodoStatus};

use super::goal_driver::GoalDriver;

/// Handle a `todo.*` host request. The list stays host-side; every reply
/// carries the full list plus the current goal context, so one round trip
/// shows the plan and what it serves.
///
/// # Errors
///
/// Returns an error on an unknown request type, an invalid field (type,
/// text, status, or id), an unknown id, a full list, or a failed persist.
pub fn handle_todo_host_request(
    request_type: &str,
    payload: &Value,
    driver: &mut TodoDriver,
    goal_driver: &GoalDriver,
    session: &mut SessionManager,
) -> anyhow::Result<TodoHostResponse> {
    let record = payload.as_object().cloned().unwrap_or_default();
    match request_type {
        "todo.list" => Ok(response(driver.state(), goal_driver.state())),
        "todo.add" => {
            let Some(text) = record.get("text").and_then(Value::as_str) else {
                anyhow::bail!("todo.add text must be a string");
            };
            driver.add(session, text)?;
            Ok(response(driver.state(), goal_driver.state()))
        }
        "todo.update" => {
            let id = request_id(&record, request_type)?;
            let text = match record.get("text") {
                None | Some(Value::Null) => None,
                Some(Value::String(text)) => Some(text.clone()),
                Some(_) => anyhow::bail!("todo.update text must be a string or null"),
            };
            let status = match record.get("status") {
                None | Some(Value::Null) => None,
                Some(Value::String(value)) => Some(TodoStatus::parse(value).ok_or_else(|| {
                    anyhow::anyhow!("todo.update status must be one of pending, in_progress, done")
                })?),
                Some(_) => anyhow::bail!("todo.update status must be a string or null"),
            };
            if text.is_none() && status.is_none() {
                anyhow::bail!("todo.update requires text and/or status");
            }
            driver.update(session, id, text, status)?;
            Ok(response(driver.state(), goal_driver.state()))
        }
        "todo.complete" => {
            let id = request_id(&record, request_type)?;
            driver.complete(session, id)?;
            Ok(response(driver.state(), goal_driver.state()))
        }
        "todo.remove" => {
            let id = request_id(&record, request_type)?;
            driver.remove(session, id)?;
            Ok(response(driver.state(), goal_driver.state()))
        }
        "todo.clear" => {
            driver.clear(session)?;
            Ok(response(driver.state(), goal_driver.state()))
        }
        _ => anyhow::bail!("unknown todo request type \"{request_type}\""),
    }
}

fn request_id(record: &serde_json::Map<String, Value>, request_type: &str) -> anyhow::Result<u64> {
    record
        .get("id")
        .and_then(Value::as_u64)
        .filter(|id| *id > 0)
        .ok_or_else(|| anyhow::anyhow!("{request_type} id must be a positive integer"))
}

fn response(state: &TodoState, goal: &GoalState) -> TodoHostResponse {
    let goal_context = goal
        .objective
        .as_ref()
        .filter(|_| goal.status != crate::goals::GoalStatus::Idle)
        .map(|objective| TodoGoal {
            objective: objective.clone(),
            status: goal.status,
        });
    TodoHostResponse {
        items: state.items.clone(),
        goal: goal_context,
    }
}
