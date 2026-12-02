//! Only protocol metadata crosses the page boundary. An MCP peer controls every payload.

use std::sync::{Arc, Weak};

use serde_json::{Value, json};

use super::{McpBridge, McpBridgeReply, REDACTED, catalog::CatalogSession, find, session_id};
use crate::store::{McpServerStore, McpSession};
use crate::types::{McpEvent, McpEventKind, McpMethod};

#[derive(Debug)]
pub(super) struct ProtocolLog {
    pub owner: String,
    pub generation: u64,
    // Stop recording on reassignment even if the next thread shares the saved server.
    recording_owner: Weak<str>,
    session: McpSession,
}

impl ProtocolLog {
    pub(super) fn new(owner: &Arc<str>, generation: u64) -> Self {
        Self {
            owner: owner.to_string(),
            generation,
            recording_owner: Arc::downgrade(owner),
            session: McpSession::default(),
        }
    }

    pub(super) fn record(&mut self, event: &McpEvent) {
        let Some(_owner) = self.recording_owner.upgrade() else {
            return;
        };
        let kind = match &event.kind {
            McpEventKind::Send { message } => McpEventKind::Send {
                message: envelope(message, true),
            },
            McpEventKind::Receive { message } => McpEventKind::Receive {
                message: envelope(message, false),
            },
            McpEventKind::Stderr { .. } => McpEventKind::Stderr {
                text: REDACTED.into(),
            },
            McpEventKind::Closed => McpEventKind::Closed,
        };
        self.session.receive_event(&McpEvent {
            session_id: String::new(),
            at: event.at,
            kind,
        });
        if let Some(row) = self.session.log.last_mut()
            && row.kind == "receive"
            && row.method.is_none()
        {
            // Only a response to a numbered host request may display a peer-supplied ID.
            row.rpc_id = None;
            if let Some(object) = row.message.as_object_mut() {
                object.remove("id");
            }
        }
    }
}

fn envelope(message: &Value, outgoing: bool) -> Value {
    let mut safe = json!({});
    if message["jsonrpc"] == "2.0" {
        safe["jsonrpc"] = json!("2.0");
    }
    if outgoing == message.get("method").is_some()
        && let Some(id) = message["id"].as_i64()
    {
        safe["id"] = json!(id);
    }
    if let Some(method) = message["method"].as_str() {
        let public = match method {
            "initialize"
            | "notifications/initialized"
            | "notifications/tools/list_changed"
            | "notifications/resources/list_changed"
            | "notifications/prompts/list_changed"
            | "notifications/message"
            | "notifications/progress"
            | "notifications/cancelled" => method,
            other => McpMethod::parse(other).map_or(REDACTED, McpMethod::as_str),
        };
        safe["method"] = json!(public);
    }
    for key in ["params", "result", "error"] {
        if message.get(key).is_some() {
            safe[key] = json!(REDACTED);
        }
    }
    safe
}

impl McpBridge {
    pub(super) fn protocol_log(
        &self,
        store: &McpServerStore,
        scope: &CatalogSession,
        clear: bool,
    ) -> McpBridgeReply {
        let failure = || {
            McpBridgeReply::failed(
                "The protocol log is unavailable for this panel or session.",
                0.0,
            )
            .on(scope.generation)
        };
        self.editor
            .with_visible_owner(&scope.owner_key, &scope.project_key, || {
                if find(store, &scope.project_key, &scope.server_id).is_err() {
                    return failure();
                }
                let mut state = self.state();
                let Some(log) = state
                    .logs
                    .get_mut(&session_id(&scope.project_key, &scope.server_id))
                    .filter(|l| l.owner == scope.owner_key && l.generation == scope.generation)
                else {
                    return failure();
                };
                if clear {
                    log.session.clear_log();
                }
                McpBridgeReply::ok(json!({"entries": log.session.log}), 0.0).on(scope.generation)
            })
            .unwrap_or_else(failure)
    }
}
