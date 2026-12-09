//! Bundled-only host RPC, pull-request diff, SSE event stream, and host-action endpoints for
//! [`super::web_bridge::WebBridge`].
//!
//! Security model:
//! - Only bundled panels served from their own canonical folder directly inside the app bundle's
//!   `Contents/Resources/panels` (or dev/automation `CONN_BUNDLED_PANELS_DIR` fallback) may hold any
//!   `conn.*` capability, and only for their own declared `(panel_id, capability)` pair.
//! - Every `/conn/*` endpoint requires the session's 256-bit bearer token, enforces exact
//!   same-origin matching against the bridge's own loopback origin, and checks fine-grained
//!   per-method / per-command / per-action allowlists.
//! - Server RPCs and streams route through the owning thread's live `conn_client::Connection`
//!   (primary or linked environment automatically), so server bearer tokens never enter CEF.

use std::collections::HashSet;
use std::fmt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use conn_client::{ClientError, Connection, StreamId};
use conn_desktop::orbit::client::TasksInvalidation;
use conn_desktop::orbit::realtime::TasksLiveStatus;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpStream;
use tokio::sync::{broadcast, mpsc, watch};

use super::web_bridge::{build_http_response, json_error_body, read_exact_body_bytes};
use crate::orbit_tasks::OrbitTasksRuntime;

/// Bundled Linked items web panel id (`apps/gpui/panels/linked-items`).
pub(crate) const LINKED_ITEMS_ADDON_ID: &str = "linked-items-addon";
/// Bundled Tasks web panel id (`apps/gpui/panels/tasks`).
pub(crate) const TASKS_ADDON_ID: &str = "tasks-addon";
/// Bundled Pull request + Inbox web panel id (`apps/gpui/panels/pull-request`).
pub(crate) const PULL_REQUEST_ADDON_ID: &str = "pull-request-addon";

/// Capability allowing the bundled Linked items panel to call its allowlisted server RPCs.
pub(crate) const CAPABILITY_CONN_RPC_LINKED_ITEMS: &str = "conn.rpc.linked_items";
/// Capability allowing the bundled Pull request panel to call its allowlisted server RPCs and
/// `POST /conn/pull-requests/diff`.
pub(crate) const CAPABILITY_CONN_RPC_PULL_REQUESTS: &str = "conn.rpc.pull_requests";
/// Capability allowing the bundled Linked items panel to subscribe to its live SSE feeds.
pub(crate) const CAPABILITY_CONN_EVENTS_LINKED_ITEMS: &str = "conn.events.linked_items";
/// Capability allowing the bundled Tasks panel to subscribe to app-level Orbit NATS updates.
pub(crate) const CAPABILITY_CONN_EVENTS_ORBIT_TASKS: &str = "conn.events.orbit_tasks";
/// Capability allowing the bundled Pull request panel to subscribe to PR refresh & shell SSE feeds.
pub(crate) const CAPABILITY_CONN_EVENTS_PULL_REQUESTS: &str = "conn.events.pull_requests";
/// Capability allowing trusted bundled panels to dispatch allowlisted desktop shell intents.
pub(crate) const CAPABILITY_CONN_HOST_ACTIONS: &str = "conn.host.actions";

/// Maximum request body accepted by `/conn/rpc`, `/conn/pull-requests/diff`, and `/conn/host-action`.
const MAX_HOST_JSON_BODY_BYTES: usize = 4 * 1024 * 1024;
/// Maximum UTF-8 byte length of a prompt submitted through `HostPanelAction::SendPrompt`.
const MAX_PROMPT_BYTES: usize = 256 * 1024;
/// Maximum concurrent `GET /conn/events` SSE clients per bridge instance.
const MAX_SSE_CLIENTS: usize = 8;
/// Interval between SSE keepalive comments so dropped sockets are detected promptly.
const SSE_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(20);
/// Upper bound for writing one SSE frame so a stalled client cannot block bridge shutdown.
const SSE_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

const LINKED_ITEMS_RPC_METHODS: &[&str] = &[
    "server.getConfig",
    "orchestration.getThreadProjection",
    "issues.detail",
    "pullRequests.changeBreakdown",
];

const LINKED_ITEMS_DISPATCH_COMMANDS: &[&str] = &[
    "thread.pull-request.link",
    "thread.pull-request.unlink",
    "thread.pull-request.watch",
];

const PULL_REQUESTS_RPC_METHODS: &[&str] = &[
    "server.getConfig",
    "orchestration.getThreadProjection",
    "git.resolvePullRequest",
    "pullRequests.list",
    "pullRequests.listStats",
    "pullRequests.detail",
    "pullRequests.activity",
    "pullRequests.filesViewed",
    "pullRequests.diffFileContents",
    "pullRequests.reviewerCandidates",
    "pullRequests.labelCandidates",
    "pullRequests.invalidate",
    "pullRequests.runAction",
    "pullRequests.update",
    "pullRequests.comment",
    "pullRequests.replyToThread",
    "pullRequests.setThreadResolution",
    "pullRequests.setFilesViewed",
    "pullRequests.requestReviewers",
    "pullRequests.setLabels",
    "pullRequests.submitReview",
    "pullRequests.setReaction",
];

/// Returns `true` when `panel_id` is allowed to hold the bundled-only `conn.*` `capability`
/// based on both the explicit `(panel_id, capability)` table and canonical bundle containment.
#[must_use]
pub(crate) fn bundled_host_capability_eligible(
    panel_id: &str,
    capability: &str,
    served_root: Option<&Path>,
    bundled_dir: Option<&Path>,
) -> bool {
    let pair_allowed = matches!(
        (panel_id, capability),
        (
            LINKED_ITEMS_ADDON_ID,
            CAPABILITY_CONN_RPC_LINKED_ITEMS
                | CAPABILITY_CONN_EVENTS_LINKED_ITEMS
                | CAPABILITY_CONN_HOST_ACTIONS
        ) | (
            TASKS_ADDON_ID,
            CAPABILITY_CONN_EVENTS_ORBIT_TASKS | CAPABILITY_CONN_HOST_ACTIONS
        ) | (
            PULL_REQUEST_ADDON_ID,
            CAPABILITY_CONN_RPC_PULL_REQUESTS
                | CAPABILITY_CONN_EVENTS_PULL_REQUESTS
                | CAPABILITY_CONN_HOST_ACTIONS
        )
    );
    if !pair_allowed {
        return false;
    }
    let (Some(root), Some(bundled_dir)) = (served_root, bundled_dir) else {
        return false;
    };
    let (Ok(root), Ok(bundled_dir)) = (root.canonicalize(), bundled_dir.canonicalize()) else {
        return false;
    };
    root.parent() == Some(bundled_dir.as_path())
}

/// Strictly allowlisted desktop shell intents dispatched by bundled panels via `POST /conn/host-action`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "camelCase")]
pub(crate) enum HostPanelAction {
    #[serde(rename_all = "camelCase")]
    OpenPullRequest {
        #[serde(default)]
        project_id: Option<String>,
        host: String,
        repository: String,
        number: i64,
        url: String,
    },
    OpenPullRequestsInbox,
    #[serde(rename_all = "camelCase")]
    OpenIssue {
        project_id: String,
        tracker: String,
        host: String,
        scope: String,
        key: String,
        display_key: String,
        url: String,
    },
    #[serde(rename_all = "camelCase")]
    OpenExternal {
        url: String,
    },
    #[serde(rename_all = "camelCase")]
    SendPrompt {
        prompt: String,
    },
    #[serde(rename_all = "camelCase")]
    OpenTaskAgent {
        environment_id: String,
        thread_id: String,
        #[serde(default)]
        task_id: Option<i64>,
        #[serde(default)]
        agent_label: Option<String>,
        #[serde(default)]
        agent_role: Option<String>,
    },
    CloseTaskAgent,
    #[serde(rename_all = "camelCase")]
    OpenTab {
        url: String,
        #[serde(default)]
        background: bool,
    },
}

/// Live host handles wired into [`super::web_bridge::WebBridge`] for trusted bundled panels.
#[derive(Clone, Default)]
pub(crate) struct HostBridgeRuntime {
    /// Dynamic owning thread [`Connection`] (`primary` or linked environment).
    pub(crate) connection: Option<watch::Receiver<Option<Connection>>>,
    /// App-owned Orbit Tasks NATS runtime for `conn.events.orbit_tasks`.
    pub(crate) orbit_tasks: Option<Arc<OrbitTasksRuntime>>,
    /// Channel delivering validated [`HostPanelAction`] intents to `WebPanelHost`.
    pub(crate) host_action_tx: Option<mpsc::Sender<HostPanelAction>>,
}

impl fmt::Debug for HostBridgeRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostBridgeRuntime")
            .field("has_connection", &self.connection.is_some())
            .field("has_orbit_tasks", &self.orbit_tasks.is_some())
            .field("has_host_action_tx", &self.host_action_tx.is_some())
            .finish()
    }
}

/// Shared state held inside `BridgeState` for `/conn/*` endpoints.
pub(crate) struct HostBridgeState {
    pub(crate) local_origin: String,
    pub(crate) runtime: HostBridgeRuntime,
    active_sse: Arc<AtomicUsize>,
}

impl HostBridgeState {
    pub(crate) fn new(local_origin: String, runtime: HostBridgeRuntime) -> Self {
        Self {
            local_origin,
            runtime,
            active_sse: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn origin_allowed(&self, origin: Option<&str>) -> bool {
        !origin.is_some_and(|o| o != self.local_origin)
    }

    fn current_connection(&self) -> Option<Connection> {
        self.runtime
            .connection
            .as_ref()
            .and_then(|rx| rx.borrow().clone())
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConnRpcRequest {
    method: String,
    #[serde(default)]
    payload: Value,
}

/// Checks whether `method` (and for `orchestration.dispatchCommand`, its `payload.type`) is
/// permitted by `capabilities`.
#[must_use]
pub(crate) fn is_conn_rpc_allowed(
    capabilities: &HashSet<String>,
    method: &str,
    payload: &Value,
) -> bool {
    if method == "orchestration.dispatchCommand" {
        if !capabilities.contains(CAPABILITY_CONN_RPC_LINKED_ITEMS) {
            return false;
        }
        return payload
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|cmd_type| LINKED_ITEMS_DISPATCH_COMMANDS.contains(&cmd_type));
    }
    if capabilities.contains(CAPABILITY_CONN_RPC_LINKED_ITEMS)
        && LINKED_ITEMS_RPC_METHODS.contains(&method)
    {
        return true;
    }
    if capabilities.contains(CAPABILITY_CONN_RPC_PULL_REQUESTS)
        && PULL_REQUESTS_RPC_METHODS.contains(&method)
    {
        return true;
    }
    false
}

/// Validates that `raw` is a clean `http://` or `https://` URL with a non-empty host,
/// rejecting leading/trailing whitespace and ASCII control characters so WHATWG URL parsing
/// cannot diverge from OS URL launchers (`open`).
#[must_use]
pub(crate) fn is_http_or_https_url(raw: &str) -> bool {
    if raw.is_empty() || raw != raw.trim() || raw.bytes().any(|b| b.is_ascii_control()) {
        return false;
    }
    let Ok(parsed) = url::Url::parse(raw) else {
        return false;
    };
    matches!(parsed.scheme(), "http" | "https") && parsed.host_str().is_some_and(|h| !h.is_empty())
}

/// Validates both capability authorization and payload invariants for a [`HostPanelAction`].
pub(crate) fn validate_host_action(
    capabilities: &HashSet<String>,
    action: &HostPanelAction,
) -> Result<(), (u16, &'static str)> {
    if !capabilities.contains(CAPABILITY_CONN_HOST_ACTIONS) {
        return Err((403, "Missing capability: conn.host.actions"));
    }
    match action {
        HostPanelAction::OpenPullRequest {
            project_id,
            host,
            repository,
            number,
            url,
        } => {
            let domain_ok = capabilities.contains(CAPABILITY_CONN_RPC_LINKED_ITEMS)
                || capabilities.contains(CAPABILITY_CONN_EVENTS_ORBIT_TASKS)
                || capabilities.contains(CAPABILITY_CONN_RPC_PULL_REQUESTS);
            if !domain_ok {
                return Err((403, "Panel is not permitted to open pull requests"));
            }
            if project_id.as_deref().is_some_and(|id| id.trim().is_empty()) {
                return Err((400, "Invalid pull request projectId"));
            }
            if host.trim().is_empty()
                || repository.trim().is_empty()
                || *number <= 0
                || !is_http_or_https_url(url)
            {
                return Err((400, "Invalid pull request target"));
            }
            Ok(())
        }
        HostPanelAction::OpenPullRequestsInbox => {
            if !capabilities.contains(CAPABILITY_CONN_RPC_PULL_REQUESTS) {
                return Err((403, "Panel is not permitted to open pull requests inbox"));
            }
            Ok(())
        }
        HostPanelAction::OpenIssue { url, .. } => {
            if !capabilities.contains(CAPABILITY_CONN_RPC_LINKED_ITEMS) {
                return Err((403, "Panel is not permitted to open issues"));
            }
            if !is_http_or_https_url(url) {
                return Err((400, "Invalid issue URL"));
            }
            Ok(())
        }
        HostPanelAction::OpenExternal { url } => {
            if !is_http_or_https_url(url) {
                return Err((400, "Only http:// and https:// URLs may be opened"));
            }
            Ok(())
        }
        HostPanelAction::SendPrompt { prompt } => {
            if !capabilities.contains(CAPABILITY_CONN_RPC_PULL_REQUESTS) {
                return Err((403, "Panel is not permitted to send chat prompts"));
            }
            if prompt.trim().is_empty() || prompt.len() > MAX_PROMPT_BYTES {
                return Err((400, "Invalid prompt payload"));
            }
            Ok(())
        }
        HostPanelAction::OpenTaskAgent {
            environment_id,
            thread_id,
            ..
        } => {
            if !capabilities.contains(CAPABILITY_CONN_EVENTS_ORBIT_TASKS) {
                return Err((403, "Panel is not permitted to open task agents"));
            }
            if environment_id.trim().is_empty() || thread_id.trim().is_empty() {
                return Err((400, "environmentId and threadId are required"));
            }
            Ok(())
        }
        HostPanelAction::CloseTaskAgent => {
            if !capabilities.contains(CAPABILITY_CONN_EVENTS_ORBIT_TASKS) {
                return Err((403, "Panel is not permitted to close task agents"));
            }
            Ok(())
        }
        HostPanelAction::OpenTab { url, .. } => {
            if !is_http_or_https_url(url) {
                return Err((400, "Only http:// and https:// URLs may be opened in a tab"));
            }
            Ok(())
        }
    }
}

/// Returns `true` if `capabilities` grants at least one `conn.rpc.*` capability.
#[must_use]
pub(crate) fn has_any_conn_rpc_capability(capabilities: &HashSet<String>) -> bool {
    capabilities.contains(CAPABILITY_CONN_RPC_LINKED_ITEMS)
        || capabilities.contains(CAPABILITY_CONN_RPC_PULL_REQUESTS)
}

/// Returns `true` if `capabilities` grants at least one `conn.events.*` subscription.
#[must_use]
pub(crate) fn has_any_conn_events_capability(capabilities: &HashSet<String>) -> bool {
    capabilities.contains(CAPABILITY_CONN_EVENTS_LINKED_ITEMS)
        || capabilities.contains(CAPABILITY_CONN_EVENTS_ORBIT_TASKS)
        || capabilities.contains(CAPABILITY_CONN_EVENTS_PULL_REQUESTS)
}

fn client_error_response(err: ClientError, cors: &str) -> Vec<u8> {
    let json_ct = Some("application/json; charset=utf-8");
    match err {
        ClientError::Rpc(rpc_err) => {
            let body = serde_json::to_vec(&json!({
                "ok": false,
                "kind": "rpc",
                "error": rpc_err,
            }))
            .unwrap_or_else(|_| json_error_body("RPC failed"));
            build_http_response(200, "OK", json_ct, cors, &body)
        }
        other => {
            let body = serde_json::to_vec(&json!({
                "ok": false,
                "kind": "connection",
                "error": other.to_string(),
            }))
            .unwrap_or_else(|_| json_error_body("Server connection error"));
            build_http_response(502, "Bad Gateway", json_ct, cors, &body)
        }
    }
}

/// Handles `POST /conn/rpc`.
pub(crate) async fn handle_conn_rpc(
    stream: &mut TcpStream,
    origin: Option<&str>,
    body_prefix: Vec<u8>,
    content_length: usize,
    capabilities: &HashSet<String>,
    host: &HostBridgeState,
    cors: &str,
) -> Vec<u8> {
    let json_ct = Some("application/json; charset=utf-8");
    if !host.origin_allowed(origin) {
        return build_http_response(
            403,
            "Forbidden",
            json_ct,
            cors,
            &json_error_body("Origin not allowed"),
        );
    }
    if !has_any_conn_rpc_capability(capabilities) {
        return build_http_response(
            403,
            "Forbidden",
            json_ct,
            cors,
            &json_error_body("Missing conn.rpc.* capability"),
        );
    }
    if content_length > MAX_HOST_JSON_BODY_BYTES {
        return build_http_response(
            413,
            "Payload Too Large",
            json_ct,
            cors,
            &json_error_body("Request payload too large"),
        );
    }
    let Some(raw) = read_exact_body_bytes(stream, body_prefix, content_length).await else {
        return build_http_response(
            400,
            "Bad Request",
            json_ct,
            cors,
            &json_error_body("Incomplete request body"),
        );
    };
    let req = match serde_json::from_slice::<ConnRpcRequest>(&raw) {
        Ok(req) => req,
        Err(err) => {
            return build_http_response(
                400,
                "Bad Request",
                json_ct,
                cors,
                &json_error_body(&format!("Invalid RPC payload: {err}")),
            );
        }
    };
    let payload = if req.payload.is_null() {
        json!({})
    } else {
        req.payload
    };
    if !is_conn_rpc_allowed(capabilities, &req.method, &payload) {
        return build_http_response(
            403,
            "Forbidden",
            json_ct,
            cors,
            &json_error_body("Method not allowed for this panel's capabilities"),
        );
    }
    let Some(conn) = host.current_connection() else {
        let body = serde_json::to_vec(&json!({
            "ok": false,
            "kind": "no_connection",
            "error": "Not connected to a Conn server",
        }))
        .unwrap_or_else(|_| json_error_body("Not connected to a Conn server"));
        return build_http_response(503, "Service Unavailable", json_ct, cors, &body);
    };
    match conn.call_json(&req.method, payload).await {
        Ok(result) => {
            let body = serde_json::to_vec(&json!({ "ok": true, "result": result }))
                .unwrap_or_else(|_| json_error_body("Failed to serialize RPC response"));
            build_http_response(200, "OK", json_ct, cors, &body)
        }
        Err(err) => client_error_response(err, cors),
    }
}

/// Handles `POST /conn/pull-requests/diff`, proxying `conn.pull_request_diff_page(...)`.
pub(crate) async fn handle_conn_pull_request_diff(
    stream: &mut TcpStream,
    origin: Option<&str>,
    body_prefix: Vec<u8>,
    content_length: usize,
    capabilities: &HashSet<String>,
    host: &HostBridgeState,
    cors: &str,
) -> Vec<u8> {
    let json_ct = Some("application/json; charset=utf-8");
    if !host.origin_allowed(origin) {
        return build_http_response(
            403,
            "Forbidden",
            json_ct,
            cors,
            &json_error_body("Origin not allowed"),
        );
    }
    if !capabilities.contains(CAPABILITY_CONN_RPC_PULL_REQUESTS) {
        return build_http_response(
            403,
            "Forbidden",
            json_ct,
            cors,
            &json_error_body("Missing capability: conn.rpc.pull_requests"),
        );
    }
    if content_length > MAX_HOST_JSON_BODY_BYTES {
        return build_http_response(
            413,
            "Payload Too Large",
            json_ct,
            cors,
            &json_error_body("Request payload too large"),
        );
    }
    let Some(raw) = read_exact_body_bytes(stream, body_prefix, content_length).await else {
        return build_http_response(
            400,
            "Bad Request",
            json_ct,
            cors,
            &json_error_body("Incomplete request body"),
        );
    };
    let input = match serde_json::from_slice::<conn_contract::PullRequestDiffInput>(&raw) {
        Ok(input) => input,
        Err(err) => {
            return build_http_response(
                400,
                "Bad Request",
                json_ct,
                cors,
                &json_error_body(&format!("Invalid pull request diff input: {err}")),
            );
        }
    };
    let Some(conn) = host.current_connection() else {
        let body = serde_json::to_vec(&json!({
            "ok": false,
            "kind": "no_connection",
            "error": "Not connected to a Conn server",
        }))
        .unwrap_or_else(|_| json_error_body("Not connected to a Conn server"));
        return build_http_response(503, "Service Unavailable", json_ct, cors, &body);
    };
    match conn.pull_request_diff_page(input).await {
        Ok(result) => {
            let body = serde_json::to_vec(&json!({ "ok": true, "result": result }))
                .unwrap_or_else(|_| json_error_body("Failed to serialize diff response"));
            build_http_response(200, "OK", json_ct, cors, &body)
        }
        Err(err) => client_error_response(err, cors),
    }
}

/// Handles `POST /conn/host-action`.
pub(crate) async fn handle_conn_host_action(
    stream: &mut TcpStream,
    origin: Option<&str>,
    body_prefix: Vec<u8>,
    content_length: usize,
    capabilities: &HashSet<String>,
    host: &HostBridgeState,
    cors: &str,
) -> Vec<u8> {
    let json_ct = Some("application/json; charset=utf-8");
    if !host.origin_allowed(origin) {
        return build_http_response(
            403,
            "Forbidden",
            json_ct,
            cors,
            &json_error_body("Origin not allowed"),
        );
    }
    if !capabilities.contains(CAPABILITY_CONN_HOST_ACTIONS) {
        return build_http_response(
            403,
            "Forbidden",
            json_ct,
            cors,
            &json_error_body("Missing capability: conn.host.actions"),
        );
    }
    if content_length > MAX_HOST_JSON_BODY_BYTES {
        return build_http_response(
            413,
            "Payload Too Large",
            json_ct,
            cors,
            &json_error_body("Request payload too large"),
        );
    }
    let Some(raw) = read_exact_body_bytes(stream, body_prefix, content_length).await else {
        return build_http_response(
            400,
            "Bad Request",
            json_ct,
            cors,
            &json_error_body("Incomplete request body"),
        );
    };
    let action = match serde_json::from_slice::<HostPanelAction>(&raw) {
        Ok(action) => action,
        Err(err) => {
            return build_http_response(
                400,
                "Bad Request",
                json_ct,
                cors,
                &json_error_body(&format!("Invalid host action: {err}")),
            );
        }
    };
    if let Err((status, msg)) = validate_host_action(capabilities, &action) {
        let reason = if status == 403 {
            "Forbidden"
        } else {
            "Bad Request"
        };
        return build_http_response(status, reason, json_ct, cors, &json_error_body(msg));
    }
    let Some(tx) = &host.runtime.host_action_tx else {
        return build_http_response(
            503,
            "Service Unavailable",
            json_ct,
            cors,
            &json_error_body("Host action channel is unavailable"),
        );
    };
    match tx.try_send(action) {
        Ok(()) => build_http_response(200, "OK", json_ct, cors, br#"{"ok":true}"#),
        Err(mpsc::error::TrySendError::Full(_)) => build_http_response(
            429,
            "Too Many Requests",
            json_ct,
            cors,
            &json_error_body("Host action queue is full"),
        ),
        Err(mpsc::error::TrySendError::Closed(_)) => build_http_response(
            503,
            "Service Unavailable",
            json_ct,
            cors,
            &json_error_body("Host action receiver closed"),
        ),
    }
}

struct SseClientGuard(Arc<AtomicUsize>);

impl Drop for SseClientGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

fn try_acquire_sse_slot(counter: &Arc<AtomicUsize>) -> Option<SseClientGuard> {
    let mut current = counter.load(Ordering::Relaxed);
    loop {
        if current >= MAX_SSE_CLIENTS {
            return None;
        }
        match counter.compare_exchange_weak(
            current,
            current + 1,
            Ordering::AcqRel,
            Ordering::Relaxed,
        ) {
            Ok(_) => return Some(SseClientGuard(Arc::clone(counter))),
            Err(next) => current = next,
        }
    }
}

fn live_status_str(status: TasksLiveStatus) -> &'static str {
    match status {
        TasksLiveStatus::Connecting => "connecting",
        TasksLiveStatus::Live => "live",
        TasksLiveStatus::Polling => "polling",
    }
}

fn format_sse_event(event: &str, data: &Value) -> Vec<u8> {
    let payload = serde_json::to_string(data).unwrap_or_else(|_| "null".to_owned());
    format!("event: {event}\ndata: {payload}\n\n").into_bytes()
}

async fn write_sse_with_timeout(
    write_half: &mut tokio::net::tcp::WriteHalf<'_>,
    bytes: &[u8],
) -> Result<(), ()> {
    match tokio::time::timeout(SSE_WRITE_TIMEOUT, write_half.write_all(bytes)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(_)) | Err(_) => Err(()),
    }
}

enum ServerStreamMsg {
    Event(&'static str, Value),
    /// A forwarded `conn-client` stream ended unexpectedly (for example, on WS reconnect), so the
    /// SSE response should close and let the panel's `EventSource` reconnect and re-subscribe.
    Ended,
}

struct ActiveServerStreams {
    connection: Option<Connection>,
    stream_ids: Vec<StreamId>,
    forward_tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl ActiveServerStreams {
    fn empty() -> Self {
        Self {
            connection: None,
            stream_ids: Vec::new(),
            forward_tasks: Vec::new(),
        }
    }

    fn has_active(&self) -> bool {
        !self.forward_tasks.is_empty()
    }

    fn cancel_all(&mut self) {
        for task in self.forward_tasks.drain(..) {
            task.abort();
        }
        if let Some(conn) = self.connection.take() {
            for id in self.stream_ids.drain(..) {
                conn.cancel_stream(id);
            }
        } else {
            self.stream_ids.clear();
        }
    }

    fn open_for(
        &mut self,
        conn: Option<Connection>,
        capabilities: &HashSet<String>,
        out_tx: &mpsc::Sender<ServerStreamMsg>,
    ) {
        self.cancel_all();
        let Some(conn) = conn else {
            return;
        };
        let want_linked = capabilities.contains(CAPABILITY_CONN_EVENTS_LINKED_ITEMS);
        let want_pr = capabilities.contains(CAPABILITY_CONN_EVENTS_PULL_REQUESTS);
        let mut subs: Vec<(&'static str, &'static str)> = Vec::new();
        if want_linked {
            subs.push((
                "pullRequests.subscribeLinkedThreadRefreshes",
                "pullRequests.linkedThreadRefresh",
            ));
        }
        if want_pr {
            subs.push(("pullRequests.subscribeRefreshes", "pullRequests.refresh"));
        }
        if want_linked || want_pr {
            subs.push(("orchestration.subscribeShell", "orchestration.shell"));
        }
        for (rpc_tag, sse_event) in subs {
            let (stream_id, mut rx) = conn.stream_json(rpc_tag, json!({}));
            self.stream_ids.push(stream_id);
            let tx = out_tx.clone();
            let handle = tokio::spawn(async move {
                while let Some(item) = rx.recv().await {
                    if tx
                        .send(ServerStreamMsg::Event(sse_event, item))
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
                // Only reached when `conn-client` drops the stream (e.g., WS disconnect/reconnect),
                // not when `cancel_all()` aborts this task.
                let _ = tx.send(ServerStreamMsg::Ended).await;
            });
            self.forward_tasks.push(handle);
        }
        self.connection = Some(conn);
    }
}

impl Drop for ActiveServerStreams {
    fn drop(&mut self) {
        self.cancel_all();
    }
}

/// Streams SSE events for `GET /conn/events`, handling auth/origin/capability checks, live
/// `Connection` swaps, Orbit Tasks NATS updates, and clean cancellation on disconnect or shutdown.
pub(crate) async fn handle_conn_events_sse(
    stream: &mut TcpStream,
    origin: Option<&str>,
    capabilities: &HashSet<String>,
    host: &HostBridgeState,
    mut shutdown_rx: watch::Receiver<bool>,
    cors: &str,
) {
    let json_ct = Some("application/json; charset=utf-8");
    if !host.origin_allowed(origin) {
        let resp = build_http_response(
            403,
            "Forbidden",
            json_ct,
            cors,
            &json_error_body("Origin not allowed"),
        );
        let _ = stream.write_all(&resp).await;
        let _ = stream.shutdown().await;
        return;
    }
    if !has_any_conn_events_capability(capabilities) {
        let resp = build_http_response(
            403,
            "Forbidden",
            json_ct,
            cors,
            &json_error_body("Missing conn.events.* capability"),
        );
        let _ = stream.write_all(&resp).await;
        let _ = stream.shutdown().await;
        return;
    }
    let Some(_sse_guard) = try_acquire_sse_slot(&host.active_sse) else {
        let resp = build_http_response(
            429,
            "Too Many Requests",
            json_ct,
            cors,
            &json_error_body("Too many concurrent event streams"),
        );
        let _ = stream.write_all(&resp).await;
        let _ = stream.shutdown().await;
        return;
    };

    let (mut read_half, mut write_half) = stream.split();

    let head = format!(
        "HTTP/1.1 200 OK\r\n\
         Content-Type: text/event-stream; charset=utf-8\r\n\
         Cache-Control: no-cache, no-transform\r\n\
         Connection: close\r\n\
         {cors}\r\n"
    );
    if write_sse_with_timeout(&mut write_half, head.as_bytes())
        .await
        .is_err()
    {
        return;
    }

    let want_server = capabilities.contains(CAPABILITY_CONN_EVENTS_LINKED_ITEMS)
        || capabilities.contains(CAPABILITY_CONN_EVENTS_PULL_REQUESTS);
    let (mut server_tx, mut server_rx) = mpsc::channel::<ServerStreamMsg>(128);
    let mut server_streams = ActiveServerStreams::empty();
    let mut conn_rx = if want_server {
        host.runtime.connection.clone()
    } else {
        None
    };

    if want_server {
        let initial_conn = conn_rx
            .as_mut()
            .and_then(|rx| rx.borrow_and_update().clone());
        let connected = initial_conn.is_some();
        if write_sse_with_timeout(
            &mut write_half,
            &format_sse_event("connection", &json!({ "connected": connected })),
        )
        .await
        .is_err()
        {
            return;
        }
        server_streams.open_for(initial_conn, capabilities, &server_tx);
    }

    let want_orbit = capabilities.contains(CAPABILITY_CONN_EVENTS_ORBIT_TASKS);
    let mut orbit_status_rx = if want_orbit {
        host.runtime
            .orbit_tasks
            .as_ref()
            .and_then(|rt| rt.live_status())
    } else {
        None
    };
    let mut orbit_inv_rx = if want_orbit {
        host.runtime
            .orbit_tasks
            .as_ref()
            .and_then(|rt| rt.subscribe_task_invalidations())
    } else {
        None
    };

    if want_orbit {
        let initial_status = orbit_status_rx
            .as_mut()
            .map_or("polling", |rx| live_status_str(*rx.borrow_and_update()));
        if write_sse_with_timeout(
            &mut write_half,
            &format_sse_event("orbit.tasks.status", &json!({ "status": initial_status })),
        )
        .await
        .is_err()
        {
            return;
        }
    }

    let mut keepalive = tokio::time::interval(SSE_KEEPALIVE_INTERVAL);
    keepalive.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Skip the immediate first tick so we don't emit a redundant keepalive on connect.
    keepalive.tick().await;
    let mut eof_buf = [0u8; 64];

    loop {
        if *shutdown_rx.borrow() {
            break;
        }
        tokio::select! {
            res = shutdown_rx.changed() => {
                if res.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
            read_res = read_half.read(&mut eof_buf) => {
                if matches!(read_res, Ok(0) | Err(_)) {
                    break;
                }
            }
            _ = keepalive.tick() => {
                if write_sse_with_timeout(&mut write_half, b": keepalive\n\n").await.is_err() {
                    break;
                }
            }
            Some(msg) = server_rx.recv() => {
                match msg {
                    ServerStreamMsg::Event(event_name, item) => {
                        if write_sse_with_timeout(&mut write_half, &format_sse_event(event_name, &item))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    ServerStreamMsg::Ended => {
                        if server_streams.has_active() {
                            break;
                        }
                    }
                }
            }
            changed = async {
                match conn_rx.as_mut() {
                    Some(rx) => rx.changed().await.is_ok(),
                    None => std::future::pending::<bool>().await,
                }
            } => {
                if !changed {
                    conn_rx = None;
                    continue;
                }
                let next_conn = conn_rx
                    .as_mut()
                    .and_then(|rx| rx.borrow_and_update().clone());
                if want_server {
                    server_streams.cancel_all();
                    let (next_tx, next_rx) = mpsc::channel::<ServerStreamMsg>(128);
                    server_tx = next_tx;
                    server_rx = next_rx;
                    let connected = next_conn.is_some();
                    if write_sse_with_timeout(
                        &mut write_half,
                        &format_sse_event("connection", &json!({ "connected": connected })),
                    )
                    .await
                    .is_err()
                    {
                        break;
                    }
                    server_streams.open_for(next_conn, capabilities, &server_tx);
                }
            }
            status_changed = async {
                match orbit_status_rx.as_mut() {
                    Some(rx) => rx.changed().await.is_ok(),
                    None => std::future::pending::<bool>().await,
                }
            } => {
                if !status_changed {
                    orbit_status_rx = None;
                    continue;
                }
                if let Some(rx) = orbit_status_rx.as_mut() {
                    let status = live_status_str(*rx.borrow_and_update());
                    if write_sse_with_timeout(
                        &mut write_half,
                        &format_sse_event("orbit.tasks.status", &json!({ "status": status })),
                    )
                    .await
                    .is_err()
                    {
                        break;
                    }
                }
            }
            inv = async {
                match orbit_inv_rx.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                let target = match inv {
                    Ok(target) => target,
                    Err(broadcast::error::RecvError::Lagged(_)) => TasksInvalidation::List,
                    Err(broadcast::error::RecvError::Closed) => {
                        orbit_inv_rx = None;
                        continue;
                    }
                };
                let data = match target {
                    TasksInvalidation::List => json!({ "kind": "list" }),
                    TasksInvalidation::Task(task_id) => json!({ "kind": "task", "taskId": task_id }),
                };
                if write_sse_with_timeout(
                    &mut write_half,
                    &format_sse_event("orbit.tasks.invalidation", &data),
                )
                .await
                .is_err()
                {
                    break;
                }
            }
        }
    }

    server_streams.cancel_all();
    let _ = write_half.shutdown().await;
}

#[cfg(test)]
mod tests {
    use std::fs;

    use conn_desktop::orbit::client::OrbitTasksClient;
    use conn_desktop::orbit::fixtures::{FixtureScenario, FixtureTransport};

    use super::*;
    use crate::panels::web_bridge::{WebBridge, WebBridgeConfig};

    #[test]
    fn bundled_host_capability_requires_exact_panel_and_canonical_bundle_dir() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bundled = dir.path().join("bundled");
        let user_dir = dir.path().join("user");
        let linked = bundled.join(LINKED_ITEMS_ADDON_ID);
        let tasks = bundled.join(TASKS_ADDON_ID);
        let pr = bundled.join(PULL_REQUEST_ADDON_ID);
        let imposter = user_dir.join(LINKED_ITEMS_ADDON_ID);
        for path in [&linked, &tasks, &pr, &imposter] {
            fs::create_dir_all(path).expect("create dir");
        }

        // Valid bundled pairs succeed.
        assert!(bundled_host_capability_eligible(
            LINKED_ITEMS_ADDON_ID,
            CAPABILITY_CONN_RPC_LINKED_ITEMS,
            Some(&linked),
            Some(&bundled),
        ));
        assert!(bundled_host_capability_eligible(
            TASKS_ADDON_ID,
            CAPABILITY_CONN_EVENTS_ORBIT_TASKS,
            Some(&tasks),
            Some(&bundled),
        ));
        assert!(bundled_host_capability_eligible(
            PULL_REQUEST_ADDON_ID,
            CAPABILITY_CONN_RPC_PULL_REQUESTS,
            Some(&pr),
            Some(&bundled),
        ));

        // Cross-panel capability escalation is rejected even inside the bundle.
        assert!(!bundled_host_capability_eligible(
            TASKS_ADDON_ID,
            CAPABILITY_CONN_RPC_PULL_REQUESTS,
            Some(&tasks),
            Some(&bundled),
        ));
        assert!(!bundled_host_capability_eligible(
            "api-addon",
            CAPABILITY_CONN_HOST_ACTIONS,
            Some(&linked),
            Some(&bundled),
        ));

        // User-installed copy with identical id is rejected.
        assert!(!bundled_host_capability_eligible(
            LINKED_ITEMS_ADDON_ID,
            CAPABILITY_CONN_RPC_LINKED_ITEMS,
            Some(&imposter),
            Some(&bundled),
        ));

        // Remote / external URL (served_root = None) is rejected.
        assert!(!bundled_host_capability_eligible(
            LINKED_ITEMS_ADDON_ID,
            CAPABILITY_CONN_RPC_LINKED_ITEMS,
            None,
            Some(&bundled),
        ));

        // Symlink inside bundled dir pointing outside bundle is rejected.
        #[cfg(unix)]
        {
            let link_path = bundled.join("symlinked-linked-items");
            std::os::unix::fs::symlink(&imposter, &link_path).expect("symlink");
            assert!(!bundled_host_capability_eligible(
                LINKED_ITEMS_ADDON_ID,
                CAPABILITY_CONN_RPC_LINKED_ITEMS,
                Some(&link_path),
                Some(&bundled),
            ));
        }
    }

    #[test]
    fn rpc_allowlist_enforces_methods_and_dispatch_command_types() {
        let linked: HashSet<String> = [CAPABILITY_CONN_RPC_LINKED_ITEMS.to_owned()]
            .into_iter()
            .collect();
        let pr: HashSet<String> = [CAPABILITY_CONN_RPC_PULL_REQUESTS.to_owned()]
            .into_iter()
            .collect();

        assert!(is_conn_rpc_allowed(&linked, "server.getConfig", &json!({})));
        assert!(is_conn_rpc_allowed(&linked, "issues.detail", &json!({})));
        assert!(is_conn_rpc_allowed(
            &linked,
            "orchestration.dispatchCommand",
            &json!({ "type": "thread.pull-request.link" })
        ));
        assert!(is_conn_rpc_allowed(
            &linked,
            "orchestration.dispatchCommand",
            &json!({ "type": "thread.pull-request.watch" })
        ));
        // Disallowed command types and cross-scope methods are rejected.
        assert!(!is_conn_rpc_allowed(
            &linked,
            "orchestration.dispatchCommand",
            &json!({ "type": "thread.turn.start" })
        ));
        assert!(!is_conn_rpc_allowed(
            &linked,
            "pullRequests.submitReview",
            &json!({})
        ));
        assert!(!is_conn_rpc_allowed(
            &linked,
            "testLogins.reveal",
            &json!({})
        ));

        // PR capability allows PR writes but NOT orchestration.dispatchCommand or unrelated RPCs.
        assert!(is_conn_rpc_allowed(
            &pr,
            "pullRequests.submitReview",
            &json!({})
        ));
        assert!(!is_conn_rpc_allowed(
            &pr,
            "orchestration.dispatchCommand",
            &json!({ "type": "thread.pull-request.link" })
        ));
        assert!(!is_conn_rpc_allowed(&pr, "testLogins.reveal", &json!({})));
    }

    #[test]
    fn host_action_validation_enforces_urls_and_per_panel_scoping() {
        let linked_caps: HashSet<String> = [
            CAPABILITY_CONN_HOST_ACTIONS.to_owned(),
            CAPABILITY_CONN_RPC_LINKED_ITEMS.to_owned(),
        ]
        .into_iter()
        .collect();
        let tasks_caps: HashSet<String> = [
            CAPABILITY_CONN_HOST_ACTIONS.to_owned(),
            CAPABILITY_CONN_EVENTS_ORBIT_TASKS.to_owned(),
        ]
        .into_iter()
        .collect();
        let pr_caps: HashSet<String> = [
            CAPABILITY_CONN_HOST_ACTIONS.to_owned(),
            CAPABILITY_CONN_RPC_PULL_REQUESTS.to_owned(),
        ]
        .into_iter()
        .collect();

        // Rejects dangerous URL schemes.
        assert!(
            validate_host_action(
                &linked_caps,
                &HostPanelAction::OpenExternal {
                    url: "javascript:alert(1)".to_owned()
                }
            )
            .is_err()
        );
        assert!(
            validate_host_action(
                &linked_caps,
                &HostPanelAction::OpenTab {
                    url: "file:///etc/passwd".to_owned(),
                    background: false,
                }
            )
            .is_err()
        );
        assert!(
            validate_host_action(
                &linked_caps,
                &HostPanelAction::OpenExternal {
                    url: "https://github.com/nckrtl/conn/pull/1".to_owned()
                }
            )
            .is_ok()
        );

        // Cross-domain actions rejected.
        assert!(
            validate_host_action(
                &linked_caps,
                &HostPanelAction::SendPrompt {
                    prompt: "hi".to_owned()
                }
            )
            .is_err()
        );
        assert!(
            validate_host_action(
                &pr_caps,
                &HostPanelAction::SendPrompt {
                    prompt: "Fix CI".to_owned()
                }
            )
            .is_ok()
        );
        assert!(
            validate_host_action(
                &pr_caps,
                &HostPanelAction::OpenTaskAgent {
                    environment_id: "e1".to_owned(),
                    thread_id: "t1".to_owned(),
                    task_id: None,
                    agent_label: None,
                    agent_role: None,
                }
            )
            .is_err()
        );
        assert!(
            validate_host_action(
                &tasks_caps,
                &HostPanelAction::OpenTaskAgent {
                    environment_id: "e1".to_owned(),
                    thread_id: "t1".to_owned(),
                    task_id: Some(7),
                    agent_label: None,
                    agent_role: None,
                }
            )
            .is_ok()
        );
    }

    async fn raw_http(
        port: u16,
        method: &str,
        path: &str,
        token: &str,
        origin: Option<&str>,
        body: Option<&str>,
    ) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("connect");
        let payload = body.unwrap_or("");
        let mut req = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\n"
        );
        if let Some(o) = origin {
            req.push_str(&format!("Origin: {o}\r\n"));
        }
        if body.is_some() {
            req.push_str(&format!(
                "Content-Type: application/json\r\nContent-Length: {}\r\n",
                payload.len()
            ));
        }
        req.push_str("\r\n");
        req.push_str(payload);
        stream.write_all(req.as_bytes()).await.expect("write");
        let mut resp = Vec::new();
        stream.read_to_end(&mut resp).await.expect("read");
        String::from_utf8_lossy(&resp).into_owned()
    }

    #[tokio::test]
    async fn bridge_enforces_origin_allowlist_host_actions_and_orbit_sse() {
        let client =
            OrbitTasksClient::new(Arc::new(FixtureTransport::new(FixtureScenario::Default)));
        let orbit_tasks = Arc::new(OrbitTasksRuntime::for_test_client(client.clone()));
        let (_conn_tx, conn_rx) = watch::channel(None);
        let (action_tx, mut action_rx) = mpsc::channel(8);

        let capabilities: HashSet<String> = [
            CAPABILITY_CONN_RPC_LINKED_ITEMS.to_owned(),
            CAPABILITY_CONN_EVENTS_ORBIT_TASKS.to_owned(),
            CAPABILITY_CONN_HOST_ACTIONS.to_owned(),
        ]
        .into_iter()
        .collect();

        let bridge = WebBridge::start_with_config(WebBridgeConfig {
            capabilities,
            host_runtime: Some(HostBridgeRuntime {
                connection: Some(conn_rx),
                orbit_tasks: Some(orbit_tasks),
                host_action_tx: Some(action_tx),
            }),
            ..WebBridgeConfig::default()
        })
        .expect("start bridge");

        let port = bridge.port();
        let token = bridge.token().to_owned();
        let good_origin = bridge.url();

        // Foreign origin is rejected on /conn/rpc.
        let resp = raw_http(
            port,
            "POST",
            "/conn/rpc",
            &token,
            Some("http://127.0.0.1:9999"),
            Some(r#"{"method":"server.getConfig","payload":{}}"#),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 403"), "foreign origin: {resp}");

        // Disallowed RPC method is rejected with 403.
        let resp = raw_http(
            port,
            "POST",
            "/conn/rpc",
            &token,
            Some(&good_origin),
            Some(r#"{"method":"testLogins.reveal","payload":{}}"#),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 403"), "disallowed rpc: {resp}");

        // Allowed RPC without an active Connection returns 503 no_connection.
        let resp = raw_http(
            port,
            "POST",
            "/conn/rpc",
            &token,
            Some(&good_origin),
            Some(r#"{"method":"server.getConfig","payload":{}}"#),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 503"), "no connection: {resp}");
        assert!(resp.contains("no_connection"), "body: {resp}");

        // Valid host action reaches host_action_rx.
        let resp = raw_http(
            port,
            "POST",
            "/conn/host-action",
            &token,
            Some(&good_origin),
            Some(r#"{"action":"openExternal","url":"https://github.com/nckrtl/conn/pull/702"}"#),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 200"), "host action: {resp}");
        assert_eq!(
            action_rx.try_recv().ok(),
            Some(HostPanelAction::OpenExternal {
                url: "https://github.com/nckrtl/conn/pull/702".to_owned(),
            })
        );

        // SSE stream delivers initial status and subsequent Orbit task invalidations.
        let mut sse = TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("connect sse");
        let req = format!(
            "GET /conn/events HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nOrigin: {good_origin}\r\n\r\n"
        );
        sse.write_all(req.as_bytes()).await.expect("write sse");

        async fn read_until_contains(stream: &mut TcpStream, accum: &mut String, needle: &str) {
            let mut chunk = [0u8; 4096];
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            while !accum.contains(needle) {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                assert!(
                    !remaining.is_zero(),
                    "timed out waiting for `{needle}` in `{accum}`"
                );
                let n = tokio::time::timeout(remaining, stream.read(&mut chunk))
                    .await
                    .expect("sse read timeout")
                    .expect("read sse");
                assert!(n > 0, "sse closed before `{needle}` in `{accum}`");
                accum.push_str(&String::from_utf8_lossy(&chunk[..n]));
            }
        }

        let mut sse_buf = String::new();
        read_until_contains(&mut sse, &mut sse_buf, "event: orbit.tasks.status").await;
        assert!(
            sse_buf.contains("text/event-stream"),
            "initial SSE head: {sse_buf}"
        );

        client.invalidate(TasksInvalidation::Task(42));
        read_until_contains(&mut sse, &mut sse_buf, "\"taskId\":42").await;
        assert!(
            sse_buf.contains("event: orbit.tasks.invalidation"),
            "invalidation SSE frame: {sse_buf}"
        );

        drop(bridge);
    }

    #[test]
    fn url_validation_rejects_whitespace_and_control_chars_and_empty_project_id() {
        assert!(is_http_or_https_url(
            "https://github.com/nckrtl/conn/pull/1"
        ));
        assert!(is_http_or_https_url("http://localhost:3000/test"));
        assert!(!is_http_or_https_url(" https://github.com/nckrtl/conn"));
        assert!(!is_http_or_https_url("https://github.com/nckrtl/conn "));
        assert!(!is_http_or_https_url("ht\ttp://example.com"));
        assert!(!is_http_or_https_url("https://example.com/a\nb"));
        assert!(!is_http_or_https_url("https://example.com/a\rb"));
        assert!(!is_http_or_https_url("file:///etc/passwd"));
        assert!(!is_http_or_https_url("javascript:alert(1)"));

        let pr_caps: HashSet<String> = [
            CAPABILITY_CONN_HOST_ACTIONS.to_owned(),
            CAPABILITY_CONN_RPC_PULL_REQUESTS.to_owned(),
        ]
        .into_iter()
        .collect();
        assert_eq!(
            validate_host_action(
                &pr_caps,
                &HostPanelAction::OpenPullRequest {
                    project_id: Some("   ".to_owned()),
                    host: "github.com".to_owned(),
                    repository: "nckrtl/conn".to_owned(),
                    number: 1,
                    url: "https://github.com/nckrtl/conn/pull/1".to_owned(),
                },
            ),
            Err((400, "Invalid pull request projectId"))
        );
        assert_eq!(
            validate_host_action(
                &pr_caps,
                &HostPanelAction::SendPrompt {
                    prompt: "a".repeat(MAX_PROMPT_BYTES + 1),
                },
            ),
            Err((400, "Invalid prompt payload"))
        );
    }

    #[tokio::test]
    async fn pull_request_diff_auth_limits_and_sse_capacity_and_connection_watch() {
        // Pre-seed the watch channel with a send so its version is > 0 before the SSE client
        // subscribes; borrow_and_update() must prevent duplicate initial `connection` frames.
        let (conn_tx, conn_rx) = watch::channel(None);
        let _ = conn_tx.send(None);

        let capabilities: HashSet<String> = [
            CAPABILITY_CONN_RPC_PULL_REQUESTS.to_owned(),
            CAPABILITY_CONN_EVENTS_PULL_REQUESTS.to_owned(),
        ]
        .into_iter()
        .collect();

        let bridge = WebBridge::start_with_config(WebBridgeConfig {
            capabilities,
            host_runtime: Some(HostBridgeRuntime {
                connection: Some(conn_rx),
                orbit_tasks: None,
                host_action_tx: None,
            }),
            ..WebBridgeConfig::default()
        })
        .expect("start bridge");

        let port = bridge.port();
        let token = bridge.token().to_owned();
        let good_origin = bridge.url();

        // Missing/wrong bearer token returns 401 on /conn/*.
        let resp = raw_http(
            port,
            "POST",
            "/conn/pull-requests/diff",
            "wrong-token",
            Some(&good_origin),
            Some("{}"),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 401"), "wrong bearer: {resp}");

        // Foreign origin is rejected on /conn/pull-requests/diff.
        let resp = raw_http(
            port,
            "POST",
            "/conn/pull-requests/diff",
            &token,
            Some("http://127.0.0.1:9999"),
            Some("{}"),
        )
        .await;
        assert!(resp.starts_with("HTTP/1.1 403"), "foreign origin: {resp}");

        // Missing conn.host.actions fails with 403 before reading/parsing the body.
        let resp = raw_http(
            port,
            "POST",
            "/conn/host-action",
            &token,
            Some(&good_origin),
            Some("not-even-json"),
        )
        .await;
        assert!(
            resp.starts_with("HTTP/1.1 403"),
            "missing host action cap: {resp}"
        );

        // Invalid diff payload returns 400.
        let resp = raw_http(
            port,
            "POST",
            "/conn/pull-requests/diff",
            &token,
            Some(&good_origin),
            Some(r#"{"bad":true}"#),
        )
        .await;
        assert!(
            resp.starts_with("HTTP/1.1 400"),
            "invalid diff input: {resp}"
        );

        // Valid diff payload without Connection returns 503 no_connection.
        let diff_req = json!({
            "projectId": "p1",
            "host": "github.com",
            "repository": "nckrtl/conn",
            "number": 715,
            "page": 0,
            "pageSize": 25
        })
        .to_string();
        let resp = raw_http(
            port,
            "POST",
            "/conn/pull-requests/diff",
            &token,
            Some(&good_origin),
            Some(&diff_req),
        )
        .await;
        assert!(
            resp.starts_with("HTTP/1.1 503"),
            "diff no_connection: {resp}"
        );
        assert!(resp.contains("no_connection"), "body: {resp}");

        async fn read_sse_until(stream: &mut TcpStream, buf: &mut String, needle: &str) {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            let mut chunk = [0u8; 1024];
            while !buf.contains(needle) {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                assert!(
                    !remaining.is_zero(),
                    "timed out waiting for `{needle}` in SSE stream: {buf}"
                );
                let n = tokio::time::timeout(remaining, stream.read(&mut chunk))
                    .await
                    .expect("sse read timeout")
                    .expect("sse read");
                assert!(n > 0, "unexpected EOF waiting for `{needle}`: {buf}");
                buf.push_str(&String::from_utf8_lossy(&chunk[..n]));
            }
        }

        // Open MAX_SSE_CLIENTS concurrent SSE streams; verify each gets exactly ONE initial
        // `connection` frame (no duplicate from the pre-bumped watch version).
        let mut streams = Vec::with_capacity(MAX_SSE_CLIENTS);
        let sse_req = format!(
            "GET /conn/events HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nOrigin: {good_origin}\r\n\r\n"
        );
        for _ in 0..MAX_SSE_CLIENTS {
            let mut s = TcpStream::connect(("127.0.0.1", port))
                .await
                .expect("connect sse");
            s.write_all(sse_req.as_bytes()).await.expect("write sse");
            let mut text = String::new();
            read_sse_until(&mut s, &mut text, "event: connection\n").await;
            let mut extra = [0u8; 512];
            if let Ok(Ok(n)) =
                tokio::time::timeout(Duration::from_millis(30), s.read(&mut extra)).await
            {
                text.push_str(&String::from_utf8_lossy(&extra[..n]));
            }
            assert_eq!(
                text.matches("event: connection").count(),
                1,
                "must not emit duplicate initial connection event: {text}"
            );
            streams.push(s);
        }

        // 9th concurrent stream hits 429 Too Many Requests.
        let overflow = raw_http(
            port,
            "GET",
            "/conn/events",
            &token,
            Some(&good_origin),
            None,
        )
        .await;
        assert!(
            overflow.starts_with("HTTP/1.1 429"),
            "9th SSE stream must return 429: {overflow}"
        );

        // Dropping one client releases its slot immediately via read_half EOF detection.
        drop(streams.pop());
        let mut reacquired = false;
        for _ in 0..20 {
            let mut s = TcpStream::connect(("127.0.0.1", port))
                .await
                .expect("connect sse after drop");
            s.write_all(sse_req.as_bytes()).await.expect("write sse");
            let mut text = String::new();
            read_sse_until(&mut s, &mut text, "\r\n\r\n").await;
            if text.starts_with("HTTP/1.1 200") {
                read_sse_until(&mut s, &mut text, "event: connection\n").await;
                // Verify live watch update delivers a fresh `connection` frame.
                let _ = conn_tx.send(None);
                let mut next = String::new();
                read_sse_until(&mut s, &mut next, "event: connection\n").await;
                reacquired = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            reacquired,
            "closing a peer SSE socket must promptly release its slot"
        );

        drop(streams);
        drop(bridge);
    }
}
