//! The session runtime: shared driver state with kernel host-handler
//! registration. This is the wiring layer that binds the todo and scratchpad
//! host requests (kernel bridge) to a live session, the Rust equivalent of the
//! `AgentSession` host-request controllers.

use std::sync::Arc;

use serde_json::Value;
use tokio::sync::Mutex;

use crate::kernel::shared::{host_handler, HostRequestHandlers};
use crate::session::manager::SessionManager;
use crate::todos::TodoDriver;

use super::compact_session::scratchpad::handle_scratchpad_host_request;
use super::todo_host_requests::handle_todo_host_request;

/// Session-scoped runtime state the kernel bridge reaches.
pub struct SessionRuntime {
    /// The host-side todo list, rehydrated from the session on every build.
    todo_driver: Arc<Mutex<TodoDriver>>,
}

impl SessionRuntime {
    /// Build a runtime, rehydrating any persisted drivers.
    #[must_use]
    pub fn new(session: &SessionManager) -> Self {
        Self {
            todo_driver: Arc::new(Mutex::new(TodoDriver::load_persisted(session))),
        }
    }

    #[must_use]
    pub fn todo_driver(&self) -> &Arc<Mutex<TodoDriver>> {
        &self.todo_driver
    }

    /// Register the host handlers onto a handler map.
    pub fn register_host_handlers(
        &self,
        session: &Arc<Mutex<SessionManager>>,
        handlers: &mut HostRequestHandlers,
    ) {
        // The todo bridge shares one driver and one session lock, so a
        // read-modify-write is atomic with respect to other todo requests.
        for request_type in [
            "todo.list",
            "todo.add",
            "todo.update",
            "todo.complete",
            "todo.remove",
            "todo.clear",
        ] {
            let todo = self.todo_driver.clone();
            let session = session.clone();
            handlers.register(
                request_type,
                host_handler(move |payload| {
                    let todo = todo.clone();
                    let session = session.clone();
                    Box::pin(async move {
                        let mut todo = todo.lock().await;
                        let mut session = session.lock().await;
                        let response = handle_todo_host_request(
                            request_type,
                            &payload.data,
                            &mut todo,
                            &mut session,
                        )?;
                        host_ok(&response)
                    })
                }),
            );
        }
        // The REPL's byte scratchpad: disk-backed under the session directory,
        // so one session lock per request is enough. Not compaction (see the
        // `compress` / `decompress` / `search_context` model tools for that),
        // and named so nobody can mistake it for it: `scratchpad.put/get/find`,
        // never `context.compress/decompress/search`.
        for request_type in ["scratchpad.put", "scratchpad.get", "scratchpad.find"] {
            let session = session.clone();
            handlers.register(
                request_type,
                host_handler(move |payload| {
                    let session = session.clone();
                    Box::pin(async move {
                        let session = session.lock().await;
                        let response =
                            handle_scratchpad_host_request(request_type, &payload.data, &session)?;
                        host_ok(&response)
                    })
                }),
            );
        }
    }
}

fn host_ok<T: serde::Serialize>(response: &T) -> anyhow::Result<Value> {
    serde_json::to_value(response).map_err(anyhow::Error::new)
}
