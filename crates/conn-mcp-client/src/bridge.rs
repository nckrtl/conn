//! The host side of the web MCP panel: the actions its page may ask the native bridge for.
//!
//! The page never sees a saved server's header or env values, URL user info or query, or
//! command arguments, so Vault references and tokens stay in the native store; errors are
//! redacted the same way. The host reads the store fresh on every action, and a session only
//! serves the saved settings it connected with. A call runs once per action: nothing reruns a
//! tool.
//!
//! Each action needs one manifest capability ([`McpBridgeAction::capability`]); an agent call
//! that has to connect first also needs `mcp.connect`.

mod catalog;
mod config;
mod protocol_log;

use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::manager::McpSessions;
use super::servers::{
    McpServerDraft, McpTransport, agent_tool_call_result, split_command_line, to_desktop_mcp_server,
};
use super::store::{
    McpProjectServers, McpPrompt, McpResource, McpServerStore, McpSession, McpTool,
    agent_connect_summary, find_agent_server, list_of, mcp_session_key,
};
use super::types::{McpConnectRequest, McpEvent, McpEventKind, McpMethod, McpRequest};

/// Lists saved servers without their secret values.
pub const CAPABILITY_MCP_CONFIGURE: &str = "mcp.configure";
/// Lists the public server picker.
pub const CAPABILITY_MCP_SERVERS: &str = "mcp.servers";
/// Connects, lists tools, and disconnects.
pub const CAPABILITY_MCP_CONNECT: &str = "mcp.connect";
/// Calls a tool.
pub const CAPABILITY_MCP_CALL: &str = "mcp.call";

/// The bundled MCP Client panel (`apps/gpui/panels/mcp/conn-panel.json`), the only panel that
/// may hold `mcp.*` grants.
pub const MCP_PANEL_ID: &str = "mcp-addon";

/// Whether a panel may keep `mcp.*` grants: only [`MCP_PANEL_ID`], served by the host from
/// its own files (`served_root`, `None` at a loopback, dev or remote URL), and only when that
/// folder sits directly inside the running app bundle's panels folder (`bundled_dir`). Both
/// paths are resolved first, so a copy under `~/.conn/panels`, `CONN_PANELS_DIR` or a profile,
/// or a link out of the bundle, gets none even with this id.
pub fn mcp_capability_eligible(
    panel_id: &str,
    served_root: Option<&Path>,
    bundled_dir: Option<&Path>,
) -> bool {
    let (Some(root), Some(bundled_dir)) = (served_root, bundled_dir) else {
        return false;
    };
    let (Ok(root), Ok(bundled_dir)) = (root.canonicalize(), bundled_dir.canonicalize()) else {
        return false;
    };
    panel_id == MCP_PANEL_ID && root.parent() == Some(bundled_dir.as_path())
}

/// The saved-server scope of a thread without a project (General), as the native panel keys
/// it: MCP servers are the app's, not a project's.
pub const DEFAULT_PROJECT_KEY: &str = "default";

/// The legacy bucket explicitly selected for recovery into the host-bound project.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum LegacyAssignmentSource {
    #[default]
    Project,
    /// Scratch/General threads used this shared bucket before environment-scoped storage.
    Default,
}

/// Prefix for the bridge's session ids, so they never collide with the native panel's.
const SESSION_PREFIX: &str = "web:";
const NOT_CONNECTED: &str = "The server is not connected.";
const REDACTED: &str = "[redacted]";

/// One request to `POST /mcp`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "action", rename_all = "camelCase")]
pub enum McpBridgeAction {
    #[serde(rename_all = "camelCase")]
    Servers {
        #[serde(default)]
        project_key: String,
    },
    #[serde(rename_all = "camelCase")]
    Connect {
        #[serde(default)]
        project_key: String,
        server_id: String,
        #[serde(default)]
        workspace_root: Option<String>,
    },
    AssignLegacyServers {
        #[serde(flatten)]
        scope: config::ConfigScope,
        #[serde(default)]
        source: LegacyAssignmentSource,
        #[serde(default)]
        confirm: bool,
    },
    ServerConfig(config::ConfigScope),
    ConfigureServer {
        #[serde(flatten)]
        scope: config::ConfigScope,
        change: config::Change,
    },
    ProtocolLog(catalog::CatalogSession),
    ClearProtocolLog(catalog::CatalogSession),
    Resources(catalog::CatalogSession),
    Prompts(catalog::CatalogSession),
    ReadResource(catalog::CatalogRequest),
    GetPrompt(catalog::CatalogRequest),
    #[serde(rename_all = "camelCase")]
    Tools {
        #[serde(default)]
        project_key: String,
        server_id: String,
        /// The session generation the page validated ([`McpBridgeReply::generation`]); a
        /// request for a replaced generation is refused. `None` takes the current session.
        #[serde(default)]
        generation: Option<u64>,
    },
    #[serde(rename_all = "camelCase")]
    Call {
        #[serde(default)]
        project_key: String,
        server_id: String,
        tool: String,
        #[serde(default)]
        arguments: Map<String, Value>,
        /// As for [`Self::Tools`].
        #[serde(default)]
        generation: Option<u64>,
    },
    #[serde(rename_all = "camelCase")]
    Disconnect {
        #[serde(default)]
        project_key: String,
        server_id: String,
    },
    /// An agent's `connect_server`. `serverId` wins; else `server` by name, saved URL, id, or
    /// the picker's public URL or command; else the server this panel connected last, the
    /// native selection, or the first.
    #[serde(rename_all = "camelCase")]
    AgentConnect {
        #[serde(default)]
        project_key: String,
        #[serde(default)]
        server: Option<String>,
        #[serde(default)]
        server_id: Option<String>,
        #[serde(default)]
        workspace_root: Option<String>,
    },
    /// An agent's `call_tool`, resolved as [`Self::AgentConnect`]. Connects first, with
    /// `mcp.connect`, when the server is not connected with its current saved settings.
    #[serde(rename_all = "camelCase")]
    AgentCall {
        #[serde(default)]
        project_key: String,
        #[serde(default)]
        server: Option<String>,
        #[serde(default)]
        server_id: Option<String>,
        tool: String,
        #[serde(default)]
        arguments: Map<String, Value>,
        #[serde(default)]
        workspace_root: Option<String>,
        /// As for [`Self::Tools`]; with it the call never connects or reconnects.
        #[serde(default)]
        generation: Option<u64>,
    },
}

impl McpBridgeAction {
    /// The action with a missing or blank `projectKey` set to [`DEFAULT_PROJECT_KEY`], the key
    /// the native panel uses for a thread without a project (General).
    fn in_scope(mut self) -> Self {
        let key = match &mut self {
            Self::AssignLegacyServers { scope, .. }
            | Self::ServerConfig(scope)
            | Self::ConfigureServer { scope, .. } => &mut scope.project_key,
            Self::ProtocolLog(session)
            | Self::ClearProtocolLog(session)
            | Self::Resources(session)
            | Self::Prompts(session) => &mut session.project_key,
            Self::ReadResource(request) | Self::GetPrompt(request) => {
                &mut request.session.project_key
            }
            Self::Servers { project_key }
            | Self::Connect { project_key, .. }
            | Self::Tools { project_key, .. }
            | Self::Call { project_key, .. }
            | Self::Disconnect { project_key, .. }
            | Self::AgentConnect { project_key, .. }
            | Self::AgentCall { project_key, .. } => project_key,
        };
        if key.trim().is_empty() {
            DEFAULT_PROJECT_KEY.clone_into(key);
        }
        self
    }

    /// The manifest capability this action needs.
    pub fn capability(&self) -> &'static str {
        match self {
            Self::AssignLegacyServers { .. }
            | Self::ServerConfig(_)
            | Self::ConfigureServer { .. } => CAPABILITY_MCP_CONFIGURE,
            Self::Servers { .. } => CAPABILITY_MCP_SERVERS,
            Self::ProtocolLog(_)
            | Self::ClearProtocolLog(_)
            | Self::Resources(_)
            | Self::Prompts(_) => CAPABILITY_MCP_CONNECT,
            Self::ReadResource(_) | Self::GetPrompt(_) => CAPABILITY_MCP_CALL,
            Self::Connect { .. }
            | Self::Tools { .. }
            | Self::Disconnect { .. }
            | Self::AgentConnect { .. } => CAPABILITY_MCP_CONNECT,
            Self::Call { .. } | Self::AgentCall { .. } => CAPABILITY_MCP_CALL,
        }
    }
}

/// A saved server as the page sees it: names of headers and env vars, never their values.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpPublicServer {
    pub id: String,
    pub label: String,
    pub transport: McpTransport,
    /// http and sse: the URL without user info, query, or fragment.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// stdio: the program, without its arguments.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    pub header_names: Vec<String>,
    pub env_names: Vec<String>,
    pub selected: bool,
    /// Connected with the server's current saved settings.
    pub connected: bool,
    /// That connection's session generation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generation: Option<u64>,
    /// Latest Log generation available to this panel owner, including after disconnect.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log_generation: Option<u64>,
}

/// The answer to one action. `error` is set when it failed; `result` otherwise.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpBridgeReply {
    pub error: Option<String>,
    pub result: Value,
    pub duration_ms: f64,
    /// The session generation the action connected or ran on. Each connect starts a new one,
    /// with its own native session, so a request bound to it never reaches a replacement.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub generation: Option<u64>,
}

impl McpBridgeReply {
    fn ok(result: Value, duration_ms: f64) -> Self {
        Self {
            error: None,
            result,
            duration_ms,
            generation: None,
        }
    }

    fn failed(error: impl Into<String>, duration_ms: f64) -> Self {
        Self {
            error: Some(error.into()),
            result: Value::Null,
            duration_ms,
            generation: None,
        }
    }

    fn on(mut self, generation: u64) -> Self {
        self.generation = Some(generation);
        self
    }
}

/// Reads the native saved-server store. Called on every action.
pub type McpStoreLoader = Arc<dyn Fn() -> McpServerStore + Send + Sync>;

/// What one live session was opened with.
#[derive(Debug, Clone)]
struct Connection {
    /// This connect's generation, and the native session it opened (`<key>#<generation>`).
    generation: u64,
    live_id: String,
    /// A hash of the settings it connected with; the settings themselves stay in the store.
    fingerprint: u64,
    workspace_root: Option<String>,
    /// `None` until listed, and again after `notifications/tools/list_changed`.
    tools: Option<Vec<McpTool>>,
    catalogs: catalog::Catalogs,
}

/// An in-flight `sessions.connect` call, tracked so per-row disconnect, whole-bridge teardown,
/// or a replacement connect can cancel it and wait until its native session is gone.
struct PendingOpener {
    live_id: String,
    cancel: tokio::sync::watch::Sender<bool>,
    done: tokio::sync::watch::Receiver<bool>,
}

impl std::fmt::Debug for PendingOpener {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PendingOpener")
            .field("live_id", &self.live_id)
            .finish_non_exhaustive()
    }
}

/// Signals `done` when a pending opener exits (on completion, cancellation, or drop).
struct OpenerDone(Option<tokio::sync::watch::Sender<bool>>);

impl OpenerDone {
    fn finish(mut self) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(true);
        }
    }
}

impl Drop for OpenerDone {
    fn drop(&mut self) {
        if let Some(tx) = self.0.take() {
            let _ = tx.send(true);
        }
    }
}

#[derive(Debug, Default)]
struct BridgeState {
    connections: HashMap<String, Connection>,
    logs: HashMap<String, protocol_log::ProtocolLog>,
    /// The server this panel connected last, by project key.
    active: HashMap<String, String>,
    /// The last session generation handed out.
    generation: u64,
    /// Generation at which `disconnect_all` ran; any connect with `generation <= teardown_generation`
    /// is revoked and must not register or report success.
    teardown_generation: u64,
    /// The newest connect (or disconnect) of each server, by session key. A connect that
    /// finishes after a newer one, or after a disconnect, ends its own session instead.
    claims: HashMap<String, u64>,
    /// Native session openers currently in-flight (`sessions.connect` running), by session key,
    /// so per-row disconnect, whole-bridge teardown, or replacement connect can cancel them and
    /// wait for teardown before returning.
    pending: HashMap<String, Vec<PendingOpener>>,
    /// The folder each session last connected in. Outlives the session, so a reconnect that
    /// names no folder keeps the one the server ran in.
    roots: HashMap<String, String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConnectMode {
    FullCatalog,
    ToolsOnly,
}

enum Liveness {
    Current,
    Stale,
    Disconnected,
}

/// One web panel's MCP host. Its sessions end when the last clone drops (see
/// [`McpBridge::disconnect_all`]).
#[derive(Clone)]
pub struct McpBridge {
    sessions: McpSessions,
    load_store: McpStoreLoader,
    editor: config::Editor,
    state: Arc<Mutex<BridgeState>>,
}

impl std::fmt::Debug for McpBridge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpBridge").finish_non_exhaustive()
    }
}

impl McpBridge {
    /// A bridge over `sessions`. The caller drains the sessions' events into
    /// [`Self::event_observer`].
    pub fn new(sessions: McpSessions, load_store: McpStoreLoader) -> Self {
        Self {
            sessions,
            load_store,
            editor: config::Editor::default(),
            state: Arc::default(),
        }
    }

    /// Forgets a session's tool list when its server says the list changed, and the session
    /// when it closes. Holds no session, so the event channel still ends with the bridge.
    pub fn event_observer(&self) -> impl Fn(&McpEvent) + Send + Sync + 'static {
        let state = Arc::clone(&self.state);
        move |event: &McpEvent| {
            let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some((base, generation)) = event.session_id.rsplit_once('#')
                && let Some(log) = state.logs.get_mut(base)
                && generation.parse::<u64>() == Ok(log.generation)
            {
                log.record(event);
            }
            match &event.kind {
                McpEventKind::Receive { message } => {
                    let Some(method) = message.get("method").and_then(Value::as_str) else {
                        return;
                    };
                    if let Some(connection) = state
                        .connections
                        .values_mut()
                        .find(|c| c.live_id == event.session_id)
                    {
                        match method {
                            "notifications/tools/list_changed" => connection.tools = None,
                            "notifications/resources/list_changed" => {
                                connection.catalogs.invalidate(catalog::Kind::Resources)
                            }
                            "notifications/prompts/list_changed" => {
                                connection.catalogs.invalidate(catalog::Kind::Prompts)
                            }
                            _ => {}
                        }
                    }
                }
                McpEventKind::Closed => {
                    state
                        .connections
                        .retain(|_, connection| connection.live_id != event.session_id);
                }
                _ => {}
            }
        }
    }

    pub(super) fn load_store_checked(&self) -> Result<McpServerStore, String> {
        match self.editor.load_store() {
            Some(result) => result,
            None => Ok((self.load_store)()),
        }
    }

    /// Runs `action` when `granted` holds its capability. Never fails: the reply carries it.
    pub async fn dispatch(
        &self,
        action: McpBridgeAction,
        granted: &HashSet<String>,
    ) -> McpBridgeReply {
        let capability = action.capability();
        if !granted.contains(capability) {
            return McpBridgeReply::failed(format!("Missing capability: {capability}"), 0.0);
        }
        let mut action = action.in_scope();
        match &mut action {
            McpBridgeAction::Servers { project_key }
            | McpBridgeAction::Tools { project_key, .. }
            | McpBridgeAction::Call { project_key, .. }
            | McpBridgeAction::Disconnect { project_key, .. } => {
                if let Err(error) = self.editor.runtime_root(project_key) {
                    return McpBridgeReply::failed(error, 0.0);
                }
            }
            McpBridgeAction::Connect {
                project_key,
                workspace_root,
                ..
            }
            | McpBridgeAction::AgentConnect {
                project_key,
                workspace_root,
                ..
            }
            | McpBridgeAction::AgentCall {
                project_key,
                workspace_root,
                ..
            } => match self.editor.runtime_root(project_key) {
                Ok(Some(root)) => *workspace_root = root,
                Ok(None) => {}
                Err(error) => return McpBridgeReply::failed(error, 0.0),
            },
            _ => {}
        }
        match action {
            McpBridgeAction::AssignLegacyServers {
                scope,
                source,
                confirm,
            } => {
                return match self.assign_legacy(scope, source, confirm) {
                    Ok(result) => McpBridgeReply::ok(result, 0.0),
                    Err(error) => McpBridgeReply::failed(error, 0.0),
                };
            }
            McpBridgeAction::ServerConfig(scope) => return self.configure(scope, None).await,
            McpBridgeAction::ConfigureServer { scope, change } => {
                return self.configure(scope, Some(change)).await;
            }
            McpBridgeAction::Disconnect {
                project_key,
                server_id,
            } => {
                self.end(&project_key, &server_id).await;
                return McpBridgeReply::ok(json!({ "disconnected": true }), 0.0);
            }
            _ => {}
        }
        let store = match self.load_store_checked() {
            Ok(store) => store,
            Err(error) => return McpBridgeReply::failed(error, 0.0),
        };
        match action {
            McpBridgeAction::AssignLegacyServers { .. }
            | McpBridgeAction::ServerConfig(_)
            | McpBridgeAction::ConfigureServer { .. }
            | McpBridgeAction::Disconnect { .. } => unreachable!(),
            McpBridgeAction::ProtocolLog(session) => self.protocol_log(&store, &session, false),
            McpBridgeAction::ClearProtocolLog(session) => self.protocol_log(&store, &session, true),
            McpBridgeAction::Resources(session) => {
                self.browse(&store, session, catalog::Kind::Resources).await
            }
            McpBridgeAction::Prompts(session) => {
                self.browse(&store, session, catalog::Kind::Prompts).await
            }
            McpBridgeAction::ReadResource(request) => {
                self.run_catalog_item(&store, request, catalog::Kind::Resources)
                    .await
            }
            McpBridgeAction::GetPrompt(request) => {
                self.run_catalog_item(&store, request, catalog::Kind::Prompts)
                    .await
            }
            McpBridgeAction::Servers { project_key } => {
                let servers = self.editor.with_owner(&project_key, |owner, root| {
                    self.servers(&store, &project_key, owner.map(AsRef::as_ref), root)
                });
                McpBridgeReply::ok(json!({ "servers": servers }), 0.0)
            }
            McpBridgeAction::Connect {
                project_key,
                server_id,
                workspace_root,
            } => match find(&store, &project_key, &server_id) {
                Ok(draft) => {
                    match self
                        .connect(
                            &project_key,
                            draft,
                            workspace_root.as_deref(),
                            ConnectMode::FullCatalog,
                        )
                        .await
                    {
                        Ok(connected) => McpBridgeReply::ok(
                            json!({
                                "serverId": draft.id,
                                "generation": connected.live.generation,
                                "status": connected.status(),
                                "info": connected.info,
                                "tools": connected
                                    .tools
                                    .as_ref()
                                    .map_or(Some(&Vec::new()), |tools| tools.as_ref().ok()),
                                "toolsError": connected.tools_error(),
                                "catalog": connected.catalog(),
                            }),
                            connected.duration_ms,
                        )
                        .on(connected.live.generation),
                        Err(reply) => reply,
                    }
                }
                Err(error) => McpBridgeReply::failed(error, 0.0),
            },
            McpBridgeAction::Tools {
                project_key,
                server_id,
                generation,
            } => {
                let (draft, live) = match self
                    .current(&store, &project_key, &server_id, generation)
                    .await
                {
                    Ok(current) => current,
                    Err(error) => return McpBridgeReply::failed(error, 0.0),
                };
                match self.list_tools(&project_key, draft, &live).await {
                    (Ok(tools), duration_ms) => {
                        McpBridgeReply::ok(json!({ "tools": tools }), duration_ms)
                            .on(live.generation)
                    }
                    (Err(error), duration_ms) => {
                        McpBridgeReply::failed(error, duration_ms).on(live.generation)
                    }
                }
            }
            McpBridgeAction::Call {
                project_key,
                server_id,
                tool,
                arguments,
                generation,
            } => {
                let (draft, live) = match self
                    .current(&store, &project_key, &server_id, generation)
                    .await
                {
                    Ok(current) => current,
                    Err(error) => return McpBridgeReply::failed(error, 0.0),
                };
                let base = session_id(&project_key, &server_id);
                let tools = self
                    .connection(&base)
                    .filter(|connection| connection.live_id == live.id)
                    .and_then(|connection| connection.tools);
                let Some(tools) = tools else {
                    return McpBridgeReply::failed(
                        format!(
                            "Tools for {} are not loaded. Refresh tools before calling.",
                            public_label(draft)
                        ),
                        0.0,
                    )
                    .on(live.generation);
                };
                if !tools.iter().any(|known| known.name == tool) {
                    return McpBridgeReply::failed(
                        format!(
                            "Tool \"{tool}\" is not in {}'s current tool list. Refresh tools before calling.",
                            public_label(draft)
                        ),
                        0.0,
                    )
                    .on(live.generation);
                }
                // The validated generation's own session: if it is replaced meanwhile, this
                // fails as not connected instead of reaching the replacement.
                let response = self
                    .sessions
                    .request(McpRequest {
                        session_id: live.id.clone(),
                        method: McpMethod::ToolsCall,
                        params: json!({ "name": tool, "arguments": arguments }),
                    })
                    .await;
                match response.error {
                    Some(error) => {
                        McpBridgeReply::failed(redact(draft, &error), response.duration_ms)
                            .on(live.generation)
                    }
                    None => {
                        let mut result = response.result;
                        redact_tool_error(draft, &mut result);
                        McpBridgeReply::ok(result, response.duration_ms).on(live.generation)
                    }
                }
            }
            McpBridgeAction::AgentConnect {
                project_key,
                server,
                server_id,
                workspace_root,
            } => {
                let draft = match self.agent_server(
                    &store,
                    &project_key,
                    server.as_deref(),
                    server_id.as_deref(),
                ) {
                    Ok(draft) => draft,
                    Err(error) => return McpBridgeReply::failed(error, 0.0),
                };
                let connected = match self
                    .connect(
                        &project_key,
                        draft,
                        workspace_root.as_deref(),
                        ConnectMode::FullCatalog,
                    )
                    .await
                {
                    Ok(connected) => connected,
                    Err(reply) => return reply,
                };
                // Native-equivalent legacy counts: every list the connect loaded, zero when a
                // kind failed or is not offered. The typed catalog says which.
                let mut session = McpSession::default();
                session.tools = Some(
                    connected
                        .tools
                        .as_ref()
                        .and_then(|tools| tools.as_ref().ok().cloned())
                        .unwrap_or_default(),
                );
                session.resources = Some(
                    connected
                        .resources
                        .as_ref()
                        .and_then(|list| list.as_ref().ok().cloned())
                        .unwrap_or_default(),
                );
                session.prompts = Some(
                    connected
                        .prompts
                        .as_ref()
                        .and_then(|list| list.as_ref().ok().cloned())
                        .unwrap_or_default(),
                );
                session.info = connected.info.clone();
                let result = json!({
                    "serverId": draft.id,
                    "generation": connected.live.generation,
                    "status": connected.status(),
                    "toolsError": connected.tools_error(),
                    "catalog": connected.catalog(),
                    "agent": agent_connect_summary(public_label(draft), &session),
                });
                // Successful initialization delivers the typed summary (including partial
                // catalog errors) without a top-level error that would cause legacy callers
                // to discard `result`.
                McpBridgeReply::ok(result, connected.duration_ms).on(connected.live.generation)
            }
            McpBridgeAction::AgentCall {
                project_key,
                server,
                server_id,
                tool,
                arguments,
                workspace_root,
                generation,
            } => {
                let draft = match self.agent_server(
                    &store,
                    &project_key,
                    server.as_deref(),
                    server_id.as_deref(),
                ) {
                    Ok(draft) => draft,
                    Err(error) => return McpBridgeReply::failed(error, 0.0),
                };
                let mut duration_ms = 0.0;
                let liveness = match self.liveness(&project_key, draft, workspace_root.as_deref()) {
                    Ok(liveness) => liveness,
                    Err(error) => return McpBridgeReply::failed(error, 0.0),
                };
                let base = session_id(&project_key, &draft.id);
                let current = match liveness {
                    Liveness::Current => self.live(&base),
                    Liveness::Stale | Liveness::Disconnected => None,
                };
                if let Some(wanted) = generation
                    && current.as_ref().map(|live| live.generation) != Some(wanted)
                {
                    return McpBridgeReply::failed(replaced(draft, wanted), 0.0);
                }
                let live = match current {
                    Some(live) => live,
                    None => {
                        if !granted.contains(CAPABILITY_MCP_CONNECT) {
                            return McpBridgeReply::failed(
                                format!(
                                    "{} is not connected, and connecting needs the {CAPABILITY_MCP_CONNECT} capability.",
                                    public_label(draft)
                                ),
                                0.0,
                            );
                        }
                        match self
                            .connect(
                                &project_key,
                                draft,
                                workspace_root.as_deref(),
                                ConnectMode::ToolsOnly,
                            )
                            .await
                        {
                            Ok(connected) => {
                                duration_ms += connected.duration_ms;
                                connected.live
                            }
                            Err(reply) => return reply,
                        }
                    }
                };
                let cached = self
                    .connection(&base)
                    .filter(|connection| connection.live_id == live.id)
                    .and_then(|connection| connection.tools)
                    .filter(|tools| tools.iter().any(|known| known.name == tool));
                // An unknown list, or one without the tool, is listed again once: a
                // `list_changed` notice may still be on its way to the observer.
                let tools = match cached {
                    Some(tools) => tools,
                    None => match self.list_tools(&project_key, draft, &live).await {
                        (Ok(tools), listed_ms) => {
                            duration_ms += listed_ms;
                            tools
                        }
                        (Err(error), listed_ms) => {
                            return McpBridgeReply::failed(error, duration_ms + listed_ms)
                                .on(live.generation);
                        }
                    },
                };
                if !tools.iter().any(|known| known.name == tool) {
                    let names = tools
                        .iter()
                        .map(|known| known.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ");
                    let names = if names.is_empty() { "none" } else { &names };
                    return McpBridgeReply::failed(
                        format!(
                            "{} has no tool \"{tool}\". Tools: {names}.",
                            public_label(draft)
                        ),
                        duration_ms,
                    )
                    .on(live.generation);
                }
                let params = json!({ "name": tool, "arguments": arguments });
                let mut response = self
                    .sessions
                    .request(McpRequest {
                        session_id: live.id.clone(),
                        method: McpMethod::ToolsCall,
                        params: params.clone(),
                    })
                    .await;
                redact_tool_error(draft, &mut response.result);
                duration_ms += response.duration_ms;
                if let Some(error) = response.error {
                    return McpBridgeReply::failed(redact(draft, &error), duration_ms)
                        .on(live.generation);
                }
                let agent = agent_tool_call_result(&public_label(draft), &tool, &response);
                McpBridgeReply::ok(
                    json!({
                        "serverId": draft.id,
                        "params": params,
                        "result": response.result,
                        "agent": agent,
                    }),
                    duration_ms,
                )
                .on(live.generation)
            }
        }
    }

    /// Cancels `pending` openers, disconnects their native sessions, and waits until each
    /// opener has finished cleaning up.
    async fn abort_pending(&self, pending: Vec<PendingOpener>) {
        for opener in &pending {
            let _ = opener.cancel.send(true);
        }
        for mut opener in pending {
            self.sessions.disconnect(&opener.live_id).await;
            while !*opener.done.borrow() {
                if opener.done.changed().await.is_err() {
                    break;
                }
            }
        }
    }

    /// Ends every session this bridge opened, revoking and awaiting any in-flight connects.
    pub async fn disconnect_all(&self) {
        let pending = {
            let mut state = self.state();
            state.generation += 1;
            state.teardown_generation = state.generation;
            state.claims.clear();
            state.connections.clear();
            state.logs.clear();
            state.active.clear();
            state
                .pending
                .drain()
                .flat_map(|(_, openers)| openers)
                .collect::<Vec<_>>()
        };
        for opener in &pending {
            let _ = opener.cancel.send(true);
        }
        self.sessions.disconnect_all().await;
        self.abort_pending(pending).await;
    }

    fn state(&self) -> MutexGuard<'_, BridgeState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn connection(&self, session_id: &str) -> Option<Connection> {
        self.state().connections.get(session_id).cloned()
    }

    fn live(&self, base: &str) -> Option<Live> {
        self.connection(base).map(|connection| Live {
            id: connection.live_id,
            generation: connection.generation,
        })
    }

    fn servers(
        &self,
        store: &McpServerStore,
        project_key: &str,
        owner: Option<&str>,
        bound_root: Option<Option<&str>>,
    ) -> Vec<McpPublicServer> {
        let Some(project) = store.project(project_key) else {
            return Vec::new();
        };
        project
            .servers
            .iter()
            .map(|draft| {
                let current = matches!(
                    self.liveness_for_root(project_key, draft, bound_root),
                    Ok(Liveness::Current)
                );
                let mut public = public_server(
                    draft,
                    project.selected_id.as_deref() == Some(draft.id.as_str()),
                    current,
                );
                if current {
                    public.generation = self
                        .live(&session_id(project_key, &draft.id))
                        .map(|live| live.generation);
                }
                public.log_generation = self
                    .state()
                    .logs
                    .get(&session_id(project_key, &draft.id))
                    .filter(|log| Some(log.owner.as_str()) == owner)
                    .map(|log| log.generation);
                public
            })
            .collect()
    }

    /// Whether the session for `draft` runs its current saved settings, in `workspace_root`
    /// when given, else in the folder it connected with.
    fn liveness(
        &self,
        project_key: &str,
        draft: &McpServerDraft,
        workspace_root: Option<&str>,
    ) -> Result<Liveness, String> {
        let bound = self.editor.runtime_root(project_key)?;
        self.liveness_for_root(
            project_key,
            draft,
            bound
                .as_ref()
                .map(|root| root.as_deref())
                .or(workspace_root.map(Some)),
        )
    }

    fn liveness_for_root(
        &self,
        project_key: &str,
        draft: &McpServerDraft,
        root: Option<Option<&str>>,
    ) -> Result<Liveness, String> {
        let Some(connection) = self.connection(&session_id(project_key, &draft.id)) else {
            return Ok(Liveness::Disconnected);
        };
        if !self.sessions.is_connected(&connection.live_id) {
            return Ok(Liveness::Disconnected);
        }
        let root = root.unwrap_or(connection.workspace_root.as_deref());
        Ok(match settings(draft, root) {
            Ok((_, fingerprint)) if fingerprint == connection.fingerprint => Liveness::Current,
            Ok(_) => Liveness::Stale,
            Err(error) if root.is_some() => return Err(error),
            Err(_) => Liveness::Stale,
        })
    }

    /// The saved server behind a page action, and the live session it runs on. A deleted or
    /// changed server's session is ended, not used; a request for a replaced `generation` is
    /// refused.
    async fn current<'a>(
        &self,
        store: &'a McpServerStore,
        project_key: &str,
        server_id: &str,
        generation: Option<u64>,
    ) -> Result<(&'a McpServerDraft, Live), String> {
        let draft = match find(store, project_key, server_id) {
            Ok(draft) => draft,
            Err(error) => {
                self.end(project_key, server_id).await;
                return Err(error);
            }
        };
        let live = match self.liveness(project_key, draft, None)? {
            Liveness::Current => self.live(&session_id(project_key, server_id)),
            Liveness::Disconnected => None,
            Liveness::Stale => {
                self.end(project_key, server_id).await;
                return Err(format!(
                    "The saved settings of {} changed since it connected. Connect again.",
                    public_label(draft)
                ));
            }
        };
        match (live, generation) {
            (Some(live), Some(wanted)) if live.generation != wanted => Err(replaced(draft, wanted)),
            (Some(live), _) => Ok((draft, live)),
            (None, Some(wanted)) => Err(replaced(draft, wanted)),
            (None, None) => Err(NOT_CONNECTED.to_owned()),
        }
    }

    async fn end(&self, project_key: &str, server_id: &str) {
        let base = session_id(project_key, server_id);
        let (removed, pending) = {
            let mut state = self.state();
            state.generation += 1;
            let claim = state.generation;
            state.claims.insert(base.clone(), claim);
            if state.active.get(project_key).map(String::as_str) == Some(server_id) {
                state.active.remove(project_key);
            }
            (state.connections.remove(&base), state.pending.remove(&base))
        };
        if let Some(connection) = removed {
            self.sessions.disconnect(&connection.live_id).await;
        }
        if let Some(pending) = pending {
            self.abort_pending(pending).await;
        }
    }

    fn agent_server<'a>(
        &self,
        store: &'a McpServerStore,
        project_key: &str,
        wanted: Option<&str>,
        server_id: Option<&str>,
    ) -> Result<&'a McpServerDraft, String> {
        let project = store.project(project_key);
        if let Some(hint) = store.legacy_assignment_hint(project_key)
            && self.editor.with_owner(project_key, |owner, _| {
                project_key.split_once(':').is_some_and(|(env, _)| {
                    owner
                        .and_then(|owner| owner.split_once(':'))
                        .is_some_and(|(bound_env, _)| bound_env == env)
                })
            })
        {
            return Err(hint.into());
        }
        if let Some(server_id) = server_id.filter(|id| !id.trim().is_empty()) {
            return find(store, project_key, server_id.trim());
        }
        let wanted = wanted.map(str::trim).filter(|wanted| !wanted.is_empty());
        if wanted.is_none() {
            let active = self.state().active.get(project_key).cloned();
            if let Some(draft) = active.and_then(|id| find(store, project_key, &id).ok()) {
                return Ok(draft);
            }
        }
        resolve_agent_server(project, wanted)
    }

    /// Opens a new generation of `draft`'s session, ending the one before it.
    async fn connect(
        &self,
        project_key: &str,
        draft: &McpServerDraft,
        workspace_root: Option<&str>,
        mode: ConnectMode,
    ) -> Result<Connected, McpBridgeReply> {
        let base = session_id(project_key, &draft.id);
        let remembered = self.state().roots.get(&base).cloned();
        let bound = self
            .editor
            .runtime_root(project_key)
            .map_err(|error| McpBridgeReply::failed(error, 0.0))?;
        let workspace_root = bound
            .as_ref()
            .map(|root| root.as_deref())
            .unwrap_or_else(|| workspace_root.or(remembered.as_deref()));
        let (server, fingerprint) =
            settings(draft, workspace_root).map_err(|error| McpBridgeReply::failed(error, 0.0))?;
        let (cancel_tx, mut cancel_rx) = tokio::sync::watch::channel(false);
        let (done_tx, done_rx) = tokio::sync::watch::channel(false);
        let opener_done = OpenerDone(Some(done_tx));
        let (generation, live_id, previous, previous_pending) =
            self.editor.with_owner(project_key, |owner, _| {
                let mut state = self.state();
                state.generation += 1;
                let generation = state.generation;
                let live_id = format!("{base}#{generation}");
                if let Some(owner) = owner {
                    state.logs.insert(
                        base.clone(),
                        protocol_log::ProtocolLog::new(owner, generation),
                    );
                } else {
                    state.logs.remove(&base);
                }
                state.claims.insert(base.clone(), generation);
                let previous_pending = state.pending.remove(&base).unwrap_or_default();
                state.pending.insert(
                    base.clone(),
                    vec![PendingOpener {
                        live_id: live_id.clone(),
                        cancel: cancel_tx,
                        done: done_rx,
                    }],
                );
                (
                    generation,
                    live_id,
                    state.connections.remove(&base),
                    previous_pending,
                )
            });
        if let Some(previous) = previous {
            self.sessions.disconnect(&previous.live_id).await;
        }
        if !previous_pending.is_empty() {
            self.abort_pending(previous_pending).await;
        }
        let live = Live {
            id: live_id,
            generation,
        };
        let already_revoked = *cancel_rx.borrow() || {
            let state = self.state();
            state.teardown_generation >= generation || state.claims.get(&base) != Some(&generation)
        };
        if already_revoked {
            let mut state = self.state();
            if let Some(pending) = state.pending.get_mut(&base) {
                pending.retain(|opener| opener.live_id != live.id);
                if pending.is_empty() {
                    state.pending.remove(&base);
                }
            }
            drop(state);
            opener_done.finish();
            return Err(McpBridgeReply::failed(
                format!(
                    "A newer connect or a disconnect replaced this {} connection before it \
                     finished. Nothing ran.",
                    public_label(draft)
                ),
                0.0,
            )
            .on(generation));
        }
        let connected = tokio::select! {
            biased;
            _ = cancel_rx.changed() => {
                self.sessions.disconnect(&live.id).await;
                let mut state = self.state();
                if let Some(pending) = state.pending.get_mut(&base) {
                    pending.retain(|opener| opener.live_id != live.id);
                    if pending.is_empty() {
                        state.pending.remove(&base);
                    }
                }
                drop(state);
                opener_done.finish();
                return Err(McpBridgeReply::failed(
                    format!(
                        "A newer connect or a disconnect replaced this {} connection before it \
                         finished. Nothing ran.",
                        public_label(draft)
                    ),
                    0.0,
                )
                .on(generation));
            }
            res = self.sessions.connect(McpConnectRequest {
                session_id: live.id.clone(),
                server,
            }) => res,
        };
        let superseded = {
            let mut state = self.state();
            if let Some(pending) = state.pending.get_mut(&base) {
                pending.retain(|opener| opener.live_id != live.id);
                if pending.is_empty() {
                    state.pending.remove(&base);
                }
            }
            let current = state.teardown_generation < generation
                && state.claims.get(&base) == Some(&generation);
            if current && connected.error.is_none() {
                state.connections.insert(
                    base.clone(),
                    Connection {
                        generation,
                        live_id: live.id.clone(),
                        fingerprint,
                        workspace_root: workspace_root.map(str::to_owned),
                        tools: None,
                        catalogs: catalog::Catalogs::default(),
                    },
                );
                state
                    .active
                    .insert(project_key.to_owned(), draft.id.clone());
                if let Some(root) = workspace_root {
                    state.roots.insert(base.clone(), root.to_owned());
                }
            }
            !current
        };
        if superseded {
            // A newer connect, a disconnect, or whole-bridge teardown owns this server now:
            // end the session this connect opened, so no session outlives its owner.
            self.sessions.disconnect(&live.id).await;
            opener_done.finish();
            return Err(McpBridgeReply::failed(
                format!(
                    "A newer connect or a disconnect replaced this {} connection before it \
                     finished. Nothing ran.",
                    public_label(draft)
                ),
                connected.duration_ms,
            )
            .on(generation));
        }
        opener_done.finish();
        if connected.error.is_some() {
            // Native connection errors can include a request URL or the child process's stderr.
            return Err(McpBridgeReply::failed(
                format!("Could not connect to {}.", public_label(draft)),
                connected.duration_ms,
            ));
        }
        // The legacy catalog, loaded as the native panel does: each list on its own, all at
        // once, without capability-gating out servers that answer lists they didn't advertise.
        // Reserve `unsupported` for a confirmed unsupported method (-32601 / Method not found)
        // on an unadvertised kind; preserve all other discovery failures in the typed result.
        let offered = |kind: fn(&super::types::McpCapabilities) -> bool| {
            connected
                .info
                .as_ref()
                .is_none_or(|info| kind(&info.capabilities))
        };
        let (tools, resources, prompts) = match mode {
            ConnectMode::FullCatalog => {
                tokio::join!(
                    async {
                        let (tools, ms) =
                            self.list_tools_with_code(project_key, draft, &live).await;
                        match tools {
                            Ok(list) => (Some(Ok(list)), ms),
                            Err((_, true)) if !offered(|c| c.tools) => {
                                self.remember_tools(&base, &live, Some(Vec::new()));
                                (None, ms)
                            }
                            Err((err, _)) => (Some(Err(err)), ms),
                        }
                    },
                    async {
                        let (list, ms) = self
                            .catalog::<McpResource>(
                                draft,
                                &live,
                                McpMethod::ResourcesList,
                                "resources",
                            )
                            .await;
                        match list {
                            Ok(items) => (Some(Ok(items)), ms),
                            Err((_, true)) if !offered(|c| c.resources) => (None, ms),
                            Err((err, _)) => (Some(Err(err)), ms),
                        }
                    },
                    async {
                        let (list, ms) = self
                            .catalog::<McpPrompt>(draft, &live, McpMethod::PromptsList, "prompts")
                            .await;
                        match list {
                            Ok(items) => (Some(Ok(items)), ms),
                            Err((_, true)) if !offered(|c| c.prompts) => (None, ms),
                            Err((err, _)) => (Some(Err(err)), ms),
                        }
                    },
                )
            }
            ConnectMode::ToolsOnly => {
                let (tools, ms) = self.list_tools_with_code(project_key, draft, &live).await;
                let tools = match tools {
                    Ok(list) => (Some(Ok(list)), ms),
                    Err((_, true)) if !offered(|c| c.tools) => {
                        self.remember_tools(&base, &live, Some(Vec::new()));
                        (None, ms)
                    }
                    Err((err, _)) => (Some(Err(err)), ms),
                };
                (tools, (None, 0.0), (None, 0.0))
            }
        };
        let listed_ms = tools.1.max(resources.1).max(prompts.1);
        let revoked_during_catalog = {
            let state = self.state();
            state.teardown_generation >= generation || state.claims.get(&base) != Some(&generation)
        };
        if revoked_during_catalog {
            self.sessions.disconnect(&live.id).await;
            return Err(McpBridgeReply::failed(
                format!(
                    "A newer connect or a disconnect replaced this {} connection before it \
                     finished. Nothing ran.",
                    public_label(draft)
                ),
                connected.duration_ms + listed_ms,
            )
            .on(generation));
        }
        if !self.sessions.is_connected(&live.id) {
            {
                let mut state = self.state();
                if state
                    .connections
                    .get(&base)
                    .is_some_and(|c| c.live_id == live.id)
                {
                    state.connections.remove(&base);
                }
                if state.active.get(project_key).map(String::as_str) == Some(draft.id.as_str()) {
                    state.active.remove(project_key);
                }
            }
            self.sessions.disconnect(&live.id).await;
            return Err(McpBridgeReply::failed(
                format!("{} disconnected during connect.", public_label(draft)),
                connected.duration_ms + listed_ms,
            )
            .on(generation));
        }
        // What the server says about itself reaches the page and the agent, so it is a
        // diagnostic too: a server may echo the URL or a credential it was started with.
        let info = connected.info.map(|mut info| {
            for text in [&mut info.name, &mut info.version] {
                *text = redact(draft, text);
            }
            for text in [&mut info.title, &mut info.instructions]
                .into_iter()
                .flatten()
            {
                *text = redact(draft, text);
            }
            info
        });
        Ok(Connected {
            info,
            tools: tools.0,
            resources: resources.0,
            prompts: prompts.0,
            duration_ms: connected.duration_ms + listed_ms,
            live,
        })
    }

    /// One catalog list on `live`'s session (following pages); its error is redacted, and the
    /// boolean records whether the raw JSON-RPC error was `-32601` (Method not found) before
    /// adding the server label or redacting.
    async fn catalog<T: serde::de::DeserializeOwned>(
        &self,
        draft: &McpServerDraft,
        live: &Live,
        method: McpMethod,
        name: &str,
    ) -> (Result<Vec<T>, (String, bool)>, f64) {
        let response = self
            .sessions
            .request(McpRequest {
                session_id: live.id.clone(),
                method,
                params: json!({}),
            })
            .await;
        let list = match &response.error {
            Some(error) => {
                let method_not_found = is_method_not_found(error);
                Err((
                    format!(
                        "Could not list the {name} of {}: {}",
                        public_label(draft),
                        redact(draft, error)
                    ),
                    method_not_found,
                ))
            }
            None => Ok(list_of::<T>(&response, name)),
        };
        (list, response.duration_ms)
    }

    /// Sets the remembered tool list, if `live` is still the server's session.
    fn remember_tools(&self, base: &str, live: &Live, tools: Option<Vec<McpTool>>) {
        if let Some(connection) = self.state().connections.get_mut(base)
            && connection.live_id == live.id
        {
            connection.tools = tools;
        }
    }

    /// Lists the tools on `live`'s session and remembers them; a failure is redacted and
    /// leaves the list unknown.
    async fn list_tools(
        &self,
        project_key: &str,
        draft: &McpServerDraft,
        live: &Live,
    ) -> (Result<Vec<McpTool>, String>, f64) {
        let (result, ms) = self.list_tools_with_code(project_key, draft, live).await;
        (result.map_err(|(err, _)| err), ms)
    }

    async fn list_tools_with_code(
        &self,
        project_key: &str,
        draft: &McpServerDraft,
        live: &Live,
    ) -> (Result<Vec<McpTool>, (String, bool)>, f64) {
        let base = session_id(project_key, &draft.id);
        let listed = self
            .sessions
            .request(McpRequest {
                session_id: live.id.clone(),
                method: McpMethod::ToolsList,
                params: json!({}),
            })
            .await;
        if let Some(error) = &listed.error {
            self.remember_tools(&base, live, None);
            let method_not_found = is_method_not_found(error);
            return (
                Err((
                    format!(
                        "Could not list the tools of {}: {}",
                        public_label(draft),
                        redact(draft, error)
                    ),
                    method_not_found,
                )),
                listed.duration_ms,
            );
        }
        let tools = list_of::<McpTool>(&listed, "tools");
        self.remember_tools(&base, live, Some(tools.clone()));
        (Ok(tools), listed.duration_ms)
    }
}

/// One generation's native session.
#[derive(Debug, Clone)]
struct Live {
    id: String,
    generation: u64,
}

/// The error for a request bound to a session generation that is no longer the server's.
fn replaced(draft: &McpServerDraft, generation: u64) -> String {
    format!(
        "The {} session this request was made for (generation {generation}) was replaced or \
         closed. Nothing ran; connect again.",
        public_label(draft)
    )
}

/// A connect, with its catalog: `None` for a kind the server does not offer.
struct Connected {
    info: Option<super::types::McpServerInfo>,
    tools: Option<Result<Vec<McpTool>, String>>,
    resources: Option<Result<Vec<McpResource>, String>>,
    prompts: Option<Result<Vec<McpPrompt>, String>>,
    duration_ms: f64,
    live: Live,
}

impl Connected {
    /// Per kind: `ok` with its count, `unsupported`, or `error` with the redacted reason.
    fn catalog(&self) -> Value {
        fn entry<T>(list: Option<&Result<Vec<T>, String>>) -> Value {
            match list {
                None => json!({ "status": "unsupported", "count": 0 }),
                Some(Ok(items)) => json!({ "status": "ok", "count": items.len() }),
                Some(Err(error)) => json!({ "status": "error", "count": 0, "error": error }),
            }
        }
        json!({
            "tools": entry(self.tools.as_ref()),
            "resources": entry(self.resources.as_ref()),
            "prompts": entry(self.prompts.as_ref()),
        })
    }

    /// `partial` when the connection is up but a catalog list failed, else `connected`.
    fn status(&self) -> &'static str {
        let failed = self.tools.as_ref().is_some_and(Result::is_err)
            || self.resources.as_ref().is_some_and(Result::is_err)
            || self.prompts.as_ref().is_some_and(Result::is_err);
        if failed { "partial" } else { "connected" }
    }

    fn tools_error(&self) -> Option<&String> {
        self.tools.as_ref().and_then(|tools| tools.as_ref().err())
    }
}

/// What `draft` connects to in `workspace_root`, and a hash of it. A requested workspace that
/// is not a folder is an error, never a silent fallback.
fn settings(
    draft: &McpServerDraft,
    workspace_root: Option<&str>,
) -> Result<(super::types::McpServer, u64), String> {
    let uses_root = draft.transport == McpTransport::Stdio && draft.cwd.trim().is_empty();
    let workspace_root = workspace_root.filter(|_| uses_root);
    if let Some(root) = workspace_root
        && !Path::new(root).is_dir()
    {
        return Err(format!(
            "The workspace folder for {} is not available.",
            public_label(draft)
        ));
    }
    let server = to_desktop_mcp_server(draft, workspace_root)?;
    let mut hasher = DefaultHasher::new();
    crate::servers::effective_server_fingerprint(&server).hash(&mut hasher);
    Ok((server, hasher.finish()))
}

fn session_id(project_key: &str, server_id: &str) -> String {
    format!(
        "{SESSION_PREFIX}{}",
        mcp_session_key(project_key, server_id)
    )
}

fn find<'a>(
    store: &'a McpServerStore,
    project_key: &str,
    server_id: &str,
) -> Result<&'a McpServerDraft, String> {
    store
        .project(project_key)
        .and_then(|project| project.servers.iter().find(|draft| draft.id == server_id))
        .ok_or_else(|| format!("No saved MCP server with id \"{server_id}\"."))
}

/// A legacy name can equal another row's ID. Native callers with an explicit ID use `find`.
fn resolve_agent_server<'a>(
    project: Option<&'a McpProjectServers>,
    wanted: Option<&str>,
) -> Result<&'a McpServerDraft, String> {
    let servers = project.map_or(&[][..], |project| project.servers.as_slice());
    if let Some(wanted) = wanted {
        // Names keep the legacy lookup: case-insensitive, first match, ahead of another row's
        // id. An exact id is for `serverId`, or for a string no name matches.
        let wanted_lower = wanted.to_lowercase();
        if let Some(draft) = servers
            .iter()
            .find(|draft| draft.name.trim().to_lowercase() == wanted_lower)
        {
            return Ok(draft);
        }
        if let Some(draft) = servers.iter().find(|draft| draft.id == wanted) {
            return Ok(draft);
        }
        // URL paths and commands are case-sensitive, so an exact target wins over the legacy
        // case-insensitive URL lookup, and must name one server.
        let exact = servers
            .iter()
            .filter(|draft| {
                draft.url.trim() == wanted || public_target(draft).as_deref() == Some(wanted)
            })
            .collect::<Vec<_>>();
        match exact.as_slice() {
            [draft] => return Ok(draft),
            [] => {}
            several => return Err(ambiguous(several)),
        }
        // The legacy saved-URL lookup ignores case; it must still name one server.
        let same_url = servers
            .iter()
            .filter(|draft| draft.url.trim().to_lowercase() == wanted_lower)
            .collect::<Vec<_>>();
        if same_url.len() > 1 {
            return Err(ambiguous(&same_url));
        }
    }
    if let Some(draft) = find_agent_server(project, wanted) {
        return Ok(draft);
    }
    let names = servers
        .iter()
        .map(|draft| format!("{} ({})", public_label(draft), draft.id))
        .collect::<Vec<_>>()
        .join(", ");
    let names = if names.is_empty() { "none" } else { &names };
    Err(format!(
        "No matching saved MCP server. Servers: {names}. Add one with mcp_connect."
    ))
}

/// True only when the raw JSON-RPC error string from `rpc.rs` carries code `-32601`
/// (Method not found). Must be called on the raw `McpResponse::error` before adding the
/// server label or redacting display text.
fn is_method_not_found(raw_error: &str) -> bool {
    raw_error.starts_with("MCP error -32601:") || raw_error == "MCP error -32601"
}

/// Scans a URL or relative request target token up to whitespace or hard delimiters
/// (`<`, `>`, `"`, `` ` ``, `{`, `}`). Single quotes and parentheses are allowed anywhere
/// inside the token (including paths like `/O'Brien`, `/items('blue')`, `/a)b` and query
/// values containing `'` or `)`), and any matching enclosing delimiter is peeled only from
/// the end of the token by [`split_trailing`].
fn scan_url_token(tail: &str) -> usize {
    tail.find(|ch: char| ch.is_whitespace() || "<>\"`{}".contains(ch))
        .unwrap_or(tail.len())
}

/// Splits trailing sentence punctuation and any matching closing delimiter (`'` for `'`,
/// `)` for `(`) off the end of a scanned URL/target token so internal `'` or `)` inside
/// paths or queries never terminate scrubbing early.
fn split_trailing(raw: &str, quote_char: Option<char>) -> (&str, &str) {
    let mut cut = raw.trim_end_matches([',', '.', ';', ':']).len();
    let head = &raw[..cut];
    match quote_char {
        Some('(') if head.ends_with(')') => {
            cut -= 1;
        }
        Some('\'') if head.ends_with("')") => {
            cut -= 2;
        }
        Some('\'') if head.ends_with('\'') => {
            cut -= 1;
        }
        _ => {}
    }
    (&raw[..cut], &raw[cut..])
}

/// `text` with every quoted `http(s)` URL (including IPv6 literals, comma-containing paths,
/// apostrophes, and parentheses) and relative request target (`/path?query`, `/path#frag`)
/// cut to its public form: no user info, query or fragment. A transport names the URL or
/// request target it failed on, and a negotiated SSE endpoint carries its session in the
/// query, which no saved value covers.
fn scrub_urls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest
        .find("http://")
        .into_iter()
        .chain(rest.find("https://"))
        .min()
    {
        out.push_str(&rest[..start]);
        let quote_char = out.chars().next_back().filter(|c| matches!(c, '\'' | '('));
        let tail = &rest[start..];
        let end = scan_url_token(tail);
        let raw = &tail[..end];
        let (trimmed, trailing) = split_trailing(raw, quote_char);
        match url::Url::parse(trimmed) {
            Ok(mut url) => {
                let _ = url.set_username("");
                let _ = url.set_password(None);
                url.set_query(None);
                url.set_fragment(None);
                out.push_str(url.as_str());
                out.push_str(trailing);
            }
            Err(_) if trimmed.contains(['?', '#', '@']) => {
                out.push_str(REDACTED);
                out.push_str(trailing);
            }
            Err(_) => out.push_str(raw),
        }
        rest = &tail[end..];
    }
    out.push_str(rest);
    scrub_relative_targets(&out)
}

/// Strips `?query` and `#fragment` from relative request targets like `/messages?session=xyz`,
/// `endpoint=/sse#frag`, or `/items('blue')?session=xyz`.
fn scrub_relative_targets(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < bytes.len() {
        let prev = if i == 0 {
            None
        } else {
            text[..i].chars().next_back()
        };
        let is_start = bytes[i] == b'/'
            && prev.is_none_or(|c| c.is_whitespace() || "()<>\"'`{[:,=".contains(c));
        if is_start {
            let quote_char = prev.filter(|c| matches!(c, '\'' | '('));
            let tail = &text[i..];
            let end = scan_url_token(tail);
            let raw = &tail[..end];
            let (trimmed, trailing) = split_trailing(raw, quote_char);
            if let Some(cut) = trimmed.find(['?', '#']) {
                out.push_str(&trimmed[..cut]);
                out.push_str(trailing);
                i += end;
                continue;
            }
        }
        let Some(ch) = text[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// The error for a `server` that names several rows. It never repeats what was asked, which
/// may be a saved URL with a token in it; it names the rows by public label and id.
fn ambiguous(servers: &[&McpServerDraft]) -> String {
    let rows = servers
        .iter()
        .map(|draft| format!("{} ({})", public_label(draft), draft.id))
        .collect::<Vec<_>>()
        .join(", ");
    format!("More than one saved MCP server matches. Pass serverId for one of: {rows}.")
}

/// Words that start a header value but carry no secret; skipped only when split out of one.
const AUTH_SCHEMES: [&str; 3] = ["bearer", "basic", "token"];
/// Values shorter than this are matched only as whole words, so they do not blank ordinary
/// text; a short value glued inside other text hides the whole message instead.
const SHORT_SECRET_CHARS: usize = 4;
const HIDDEN_MESSAGE: &str = "The message quoted a saved setting, so it is hidden.";

/// What to hide in diagnostics: long values with what stands in for them (the URL becomes
/// its public form, the command line its program, every other saved value `[redacted]`),
/// longest first, and the short values.
#[derive(Debug, Default)]
struct Secrets {
    long: Vec<(String, String)>,
    short: Vec<String>,
}

impl Secrets {
    fn hide(&mut self, value: &str, replacement: &str) {
        let value = value.trim();
        if value.is_empty() || value == replacement {
            return;
        }
        let escaped = serde_json::to_string(value).unwrap_or_default();
        let escaped = escaped.trim_matches('"').to_owned();
        let encoded: String = url::form_urlencoded::byte_serialize(value.as_bytes()).collect();
        // URL parts arrive percent-encoded; diagnostics may quote them decoded.
        let decoded = percent_decode(value);
        for form in [value.to_owned(), escaped, encoded, decoded] {
            if form.is_empty() {
                continue;
            }
            if form.chars().count() < SHORT_SECRET_CHARS {
                self.short.push(form);
            } else {
                self.long.push((form, replacement.to_owned()));
            }
        }
    }

    /// True when the member's name or value (as JSON) quotes a saved value.
    fn quotes_member(&self, name: &str, value: &Value) -> bool {
        self.apply(name).as_deref() != Some(name) || self.quoted_in(value)
    }

    /// True when `value`, as JSON (member names and numbers included), quotes a saved value.
    fn quoted_in(&self, value: &Value) -> bool {
        let json = serde_json::to_string(value).unwrap_or_default();
        self.apply(&json).as_deref() != Some(json.as_str())
    }

    /// `text` with every saved value replaced, or `None` when a short one is glued inside
    /// other text and cannot be cut out cleanly.
    fn apply(&self, text: &str) -> Option<String> {
        let mut out = text.to_owned();
        for (secret, replacement) in &self.long {
            if out.contains(secret.as_str()) {
                out = out.replace(secret.as_str(), replacement);
            }
        }
        for secret in &self.short {
            out = replace_word(&out, secret);
        }
        (!self
            .short
            .iter()
            .any(|secret| out.contains(secret.as_str())))
        .then_some(out)
    }
}

/// `text` with each standalone occurrence of `word` (not touching a letter, digit or `_`)
/// replaced by `[redacted]`.
fn replace_word(text: &str, word: &str) -> String {
    let is_word = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
    let mut out = String::with_capacity(text.len());
    let mut rest = 0;
    for (at, _) in text.match_indices(word) {
        if at < rest {
            continue;
        }
        let before = text[..at].chars().next_back();
        let after = text[at + word.len()..].chars().next();
        if is_word(before) || is_word(after) {
            continue;
        }
        out.push_str(&text[rest..at]);
        out.push_str(REDACTED);
        rest = at + word.len();
    }
    out.push_str(&text[rest..]);
    out
}

fn secrets(draft: &McpServerDraft) -> Secrets {
    let mut secrets = Secrets::default();
    let raw_url = draft.url.trim();
    if !raw_url.is_empty() {
        let public = public_url(raw_url).unwrap_or_else(|| REDACTED.to_owned());
        secrets.hide(raw_url, &public);
        if let Ok(parsed) = url::Url::parse(raw_url) {
            secrets.hide(parsed.as_str(), &public);
            for part in [parsed.query(), parsed.fragment(), parsed.password()]
                .into_iter()
                .flatten()
            {
                secrets.hide(part, REDACTED);
            }
            secrets.hide(parsed.username(), REDACTED);
            for (_, value) in parsed.query_pairs() {
                secrets.hide(&value, REDACTED);
            }
        }
    }
    let command_line = draft.command_line.trim();
    let words = split_command_line(command_line);
    let program = words.first().cloned().unwrap_or_default();
    if !program.is_empty() {
        secrets.hide(command_line, &program);
    }
    for word in words.iter().skip(1) {
        // A short flag such as `-y` is not a credential; its value after `=` may be.
        if !(word.starts_with('-') && word.chars().count() < SHORT_SECRET_CHARS) {
            secrets.hide(word, REDACTED);
        }
        if let Some((_, value)) = word.split_once('=') {
            secrets.hide(value, REDACTED);
        }
    }
    for row in draft.headers.iter().chain(&draft.env) {
        secrets.hide(&row.value, REDACTED);
        let tokens = row.value.split_whitespace().collect::<Vec<_>>();
        if tokens.len() > 1 {
            for token in tokens {
                if !AUTH_SCHEMES.contains(&token.to_ascii_lowercase().as_str()) {
                    secrets.hide(token, REDACTED);
                }
            }
        }
    }
    secrets
        .long
        .sort_by_key(|(secret, _)| std::cmp::Reverse(secret.len()));
    secrets.long.dedup_by(|a, b| a.0 == b.0);
    secrets.short.sort();
    secrets.short.dedup();
    secrets
}

/// `text` without the draft's saved connection details: its URL's user info, query and
/// fragment, its command arguments, and its header and env values. When a value cannot be
/// cut out cleanly the message is replaced, keeping an `MCP error <code>:` prefix.
fn redact(draft: &McpServerDraft, text: &str) -> String {
    let text = &scrub_urls(text);
    secrets(draft).apply(text).unwrap_or_else(|| {
        let prefix = text
            .strip_prefix("MCP error ")
            .and_then(|rest| rest.split_once(": "))
            .filter(|(code, _)| code.parse::<i64>().is_ok())
            .map(|(code, _)| format!("MCP error {code}: "))
            .unwrap_or_default();
        format!("{prefix}{HIDDEN_MESSAGE}")
    })
}

/// A tool's error result without saved values, keeping its MCP shape. `isError` stays.
/// `content` is read block by block as MCP defines them ([`redact_block`]). Any other member,
/// such as `structuredContent` or `_meta`, is kept whole when neither its name nor its value
/// quotes a saved value, and dropped when either does, since an unknown payload cannot be cut
/// safely. Ordinary results pass through untouched.
fn redact_tool_error(draft: &McpServerDraft, result: &mut Value) {
    if result.get("isError").and_then(Value::as_bool) != Some(true) {
        return;
    }
    let secrets = secrets(draft);
    let Value::Object(members) = result else {
        return;
    };
    members.retain(|name, value| {
        if name == "isError" {
            return true;
        }
        if let ("content", Value::Array(blocks)) = (name.as_str(), &mut *value) {
            blocks
                .iter_mut()
                .for_each(|block| redact_block(&secrets, block));
            return true;
        }
        !secrets.quotes_member(name, value)
    });
}

/// What an unknown block that quotes a saved value becomes.
fn hidden_block() -> Value {
    json!({ "type": "text", "text": REDACTED })
}

/// One `content` block of a known MCP type keeps `type` and that type's own fields: media
/// `data`, `mimeType` and a resource's `blob` as sent, its text fields redacted. Its other
/// members (`annotations`, `_meta`, anything else) follow the unknown-member rule. A block
/// of an unknown type is kept when it quotes nothing saved, else replaced by a fixed one.
fn redact_block(secrets: &Secrets, block: &mut Value) {
    let kind = block
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let fields: &[&str] = match kind {
        "text" => &["text"],
        "image" | "audio" => &["data", "mimeType"],
        "resource_link" => &["uri", "name", "title", "description", "mimeType", "size"],
        "resource" => &["resource"],
        _ => {
            if secrets.quoted_in(block) {
                *block = hidden_block();
            }
            return;
        }
    };
    let Value::Object(map) = block else {
        return;
    };
    map.retain(|name, value| {
        if name == "type" {
            true
        } else if fields.contains(&name.as_str()) {
            redact_field(secrets, name, value)
        } else {
            !secrets.quotes_member(name, value)
        }
    });
}

/// Redacts one protocol field in place; `false` drops it.
fn redact_field(secrets: &Secrets, name: &str, value: &mut Value) -> bool {
    match (name, value) {
        ("data" | "mimeType" | "blob", Value::String(_)) => true,
        ("text" | "uri" | "name" | "title" | "description", Value::String(text)) => {
            *text = secrets.apply(text).unwrap_or_else(|| REDACTED.to_owned());
            true
        }
        ("resource", Value::Object(resource)) => {
            resource.retain(|name, value| match name.as_str() {
                "uri" | "text" | "mimeType" | "blob" => redact_field(secrets, name, value),
                _ => !secrets.quotes_member(name, value),
            });
            true
        }
        (name, value) => !secrets.quotes_member(name, value),
    }
}

/// `%XX` sequences decoded; invalid ones are left as written.
fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let hex = bytes
            .get(index + 1..index + 3)
            .and_then(|hex| std::str::from_utf8(hex).ok())
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match (bytes[index], hex) {
            (b'%', Some(byte)) => {
                out.push(byte);
                index += 3;
            }
            (byte, _) => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn public_target(draft: &McpServerDraft) -> Option<String> {
    match draft.transport {
        McpTransport::Stdio => split_command_line(&draft.command_line)
            .into_iter()
            .next()
            .filter(|program| !program.is_empty()),
        McpTransport::Http | McpTransport::Sse => public_url(&draft.url),
    }
}

fn display_label(name: &str, target: Option<&str>) -> String {
    let name = name.trim();
    if name.is_empty() {
        target.unwrap_or("New server")
    } else {
        name
    }
    .to_owned()
}

fn public_label(draft: &McpServerDraft) -> String {
    display_label(&draft.name, public_target(draft).as_deref())
}

/// The draft with every header and env value left out.
pub fn public_server(draft: &McpServerDraft, selected: bool, connected: bool) -> McpPublicServer {
    let names = |rows: &[super::servers::McpRow]| {
        rows.iter()
            .filter(|row| row.enabled && !row.name.trim().is_empty())
            .map(|row| row.name.trim().to_owned())
            .collect::<Vec<_>>()
    };
    let target = public_target(draft);
    let label = display_label(&draft.name, target.as_deref());
    let (url, command) = match draft.transport {
        McpTransport::Stdio => (None, target),
        McpTransport::Http | McpTransport::Sse => (target, None),
    };
    McpPublicServer {
        id: draft.id.clone(),
        label,
        transport: draft.transport,
        url,
        command,
        header_names: names(&draft.headers),
        env_names: names(&draft.env),
        selected,
        connected,
        generation: None,
        log_generation: None,
    }
}

/// The URL without user info, query, or fragment, which can carry a token.
fn public_url(raw: &str) -> Option<String> {
    let mut url = super::transport::parse_server_url(raw.trim()).ok()?;
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_query(None);
    url.set_fragment(None);
    Some(url.to_string())
}

#[cfg(test)]
mod tests {
    use super::super::servers::McpRow;
    use super::*;

    fn store_with(draft: McpServerDraft) -> McpServerStore {
        let mut store = McpServerStore::default();
        store.project_mut("p").add(draft);
        store
    }

    fn bridge(store: McpServerStore) -> McpBridge {
        let (sessions, _events) = McpSessions::new();
        McpBridge::new(sessions, Arc::new(move || store.clone()))
    }

    fn all_caps() -> HashSet<String> {
        [
            CAPABILITY_MCP_SERVERS,
            CAPABILITY_MCP_CONNECT,
            CAPABILITY_MCP_CALL,
        ]
        .into_iter()
        .map(str::to_owned)
        .collect()
    }

    fn secret_http_server() -> McpServerDraft {
        McpServerDraft {
            id: "s1".into(),
            name: "Laravel".into(),
            transport: McpTransport::Http,
            url: "https://user:pw@app.test/mcp?token=abc#frag".into(),
            headers: vec![McpRow::new("Authorization", "Bearer {{vault:app/token}}")],
            env: vec![McpRow::new("API_KEY", "vault://key")],
            ..McpServerDraft::default()
        }
    }

    #[test]
    fn actions_decode_from_the_page_and_need_their_capability() {
        let cases = [
            (
                json!({"action":"servers","projectKey":"p"}),
                CAPABILITY_MCP_SERVERS,
            ),
            (
                json!({"action":"connect","projectKey":"p","serverId":"s"}),
                CAPABILITY_MCP_CONNECT,
            ),
            (
                json!({"action":"call","projectKey":"p","serverId":"s","tool":"t","arguments":{"a":1}}),
                CAPABILITY_MCP_CALL,
            ),
            (
                json!({"action":"agentCall","projectKey":"p","tool":"t"}),
                CAPABILITY_MCP_CALL,
            ),
            (
                json!({"action":"agentConnect","projectKey":"p","server":"Laravel"}),
                CAPABILITY_MCP_CONNECT,
            ),
        ];
        for (raw, capability) in cases {
            let action: McpBridgeAction = serde_json::from_value(raw.clone()).expect("decodes");
            assert_eq!(action.capability(), capability, "{raw}");
        }
        assert!(
            serde_json::from_value::<McpBridgeAction>(json!({"action":"rawRpc"})).is_err(),
            "unknown actions are rejected"
        );
    }

    #[test]
    fn public_server_never_carries_secret_values() {
        let server = public_server(&secret_http_server(), true, false);
        let text = serde_json::to_string(&server).expect("json");
        for secret in ["Bearer", "vault", "pw", "token=abc", "frag", "user"] {
            assert!(!text.contains(secret), "private field in public server");
        }
        assert_eq!(server.label, "Laravel");
        assert_eq!(server.url.as_deref(), Some("https://app.test/mcp"));
        assert_eq!(server.header_names, vec!["Authorization"]);
        assert_eq!(server.env_names, vec!["API_KEY"]);
    }

    #[tokio::test]
    async fn unnamed_servers_expose_only_public_targets() {
        let http = McpServerDraft {
            name: String::new(),
            ..secret_http_server()
        };
        let mut store = store_with(http.clone());
        store.project_mut("p").add(McpServerDraft {
            id: "s2".into(),
            transport: McpTransport::Stdio,
            command_line: "'/test tools/runner' --private-argument".into(),
            ..McpServerDraft::default()
        });
        assert!(
            resolve_agent_server(store.project("p"), Some(&http.url))
                .is_ok_and(|draft| draft.id == http.id),
            "full URL lookup must still select the original draft"
        );
        store.project_mut("p").add(McpServerDraft {
            id: "s3".into(),
            name: http.id.clone(),
            ..McpServerDraft::default()
        });
        let bridge = bridge(store.clone());
        assert_eq!(
            bridge
                .agent_server(&store, "p", Some(&http.id), None)
                .unwrap()
                .id,
            "s3"
        );
        assert_eq!(
            bridge
                .agent_server(&store, "p", Some(&http.id), Some(&http.id))
                .unwrap()
                .id,
            http.id
        );
        assert!(
            bridge
                .agent_server(&store, "p", Some(&http.id), Some("missing"))
                .is_err()
        );
        let listed = bridge
            .dispatch(
                McpBridgeAction::Servers {
                    project_key: "p".into(),
                },
                &all_caps(),
            )
            .await;
        let servers = listed.result["servers"].as_array().expect("server list");
        for (id, field, expected) in [
            ("s1", "url", "https://app.test/mcp"),
            ("s2", "command", "/test tools/runner"),
        ] {
            let server = servers
                .iter()
                .find(|row| row["id"] == id)
                .expect("saved server");
            assert!(
                server[field] == expected && server["label"] == expected,
                "unexpected public target or label"
            );
        }
        let missing = bridge
            .dispatch(
                McpBridgeAction::AgentConnect {
                    project_key: "p".into(),
                    server: Some("https://other.test/?private-marker".into()),
                    server_id: None,
                    workspace_root: None,
                },
                &all_caps(),
            )
            .await;
        let error = missing.error.expect("unknown server");
        assert!(
            error.contains("https://app.test/mcp") && error.contains("/test tools/runner"),
            "saved labels missing"
        );
        assert!(
            ["private-", "user:", "token=", "#frag"]
                .iter()
                .all(|part| !error.contains(part)),
            "lookup error exposed a private value"
        );
    }

    #[tokio::test]
    async fn failed_connection_keeps_child_diagnostics_on_the_host() {
        let bridge = bridge(store_with(McpServerDraft {
            id: "s".into(),
            transport: McpTransport::Stdio,
            command_line: "sh -c 'echo private-diagnostic >&2; exit 1'".into(),
            ..McpServerDraft::default()
        }));
        let reply = bridge
            .dispatch(
                McpBridgeAction::Connect {
                    project_key: "p".into(),
                    server_id: "s".into(),
                    workspace_root: None,
                },
                &all_caps(),
            )
            .await;
        assert!(
            reply.error.as_deref() == Some("Could not connect to sh."),
            "connection failure exposed native diagnostics"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn missing_capability_is_refused_before_anything_runs() {
        let bridge = bridge(store_with(secret_http_server()));
        let granted = HashSet::from([CAPABILITY_MCP_SERVERS.to_owned()]);
        let reply = bridge
            .dispatch(
                McpBridgeAction::Call {
                    project_key: "p".into(),
                    server_id: "s1".into(),
                    tool: "t".into(),
                    arguments: Map::new(),
                    generation: None,
                },
                &granted,
            )
            .await;
        assert_eq!(reply.error.as_deref(), Some("Missing capability: mcp.call"));
        let listed = bridge
            .dispatch(
                McpBridgeAction::Servers {
                    project_key: "p".into(),
                },
                &granted,
            )
            .await;
        assert_eq!(listed.result["servers"][0]["id"], json!("s1"));
        assert_eq!(listed.result["servers"][0]["connected"], json!(false));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_call_without_a_session_fails_instead_of_reconnecting() {
        let bridge = bridge(store_with(secret_http_server()));
        let reply = bridge
            .dispatch(
                McpBridgeAction::Call {
                    project_key: "p".into(),
                    server_id: "s1".into(),
                    tool: "t".into(),
                    arguments: Map::new(),
                    generation: None,
                },
                &all_caps(),
            )
            .await;
        assert_eq!(reply.error.as_deref(), Some("The server is not connected."));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn unknown_servers_name_the_saved_ones() {
        let bridge = bridge(store_with(secret_http_server()));
        let reply = bridge
            .dispatch(
                McpBridgeAction::AgentConnect {
                    project_key: "p".into(),
                    server: Some("nope".into()),
                    server_id: None,
                    workspace_root: None,
                },
                &all_caps(),
            )
            .await;
        assert_eq!(
            reply.error.as_deref(),
            Some("No matching saved MCP server. Servers: Laravel (s1). Add one with mcp_connect.")
        );
        let reply = bridge
            .dispatch(
                McpBridgeAction::Connect {
                    project_key: "p".into(),
                    server_id: "missing".into(),
                    workspace_root: None,
                },
                &all_caps(),
            )
            .await;
        assert_eq!(
            reply.error.as_deref(),
            Some("No saved MCP server with id \"missing\".")
        );
    }

    #[test]
    fn errors_lose_saved_connection_details() {
        let http = secret_http_server();
        let raw = format!(
            "error sending request for url ({}): refused",
            http.url.trim()
        );
        let redacted = redact(
            &http,
            &format!("{raw} Bearer {{{{vault:app/token}}}} vault://key"),
        );
        for secret in ["user", "pw", "token=abc", "frag", "vault"] {
            assert!(!redacted.contains(secret), "{secret} leaked: {redacted}");
        }
        assert!(redacted.contains("https://app.test/mcp"), "{redacted}");
        let stdio = McpServerDraft {
            transport: McpTransport::Stdio,
            command_line: "npx server --api-key sk-private-123".into(),
            ..McpServerDraft::default()
        };
        let redacted = redact(&stdio, "npx server --api-key sk-private-123 exited");
        assert!(!redacted.contains("sk-private-123"), "{redacted}");
        assert!(!redacted.contains("--api-key"), "{redacted}");
    }

    fn http(id: &str, url: &str) -> McpServerDraft {
        McpServerDraft {
            id: id.into(),
            transport: McpTransport::Http,
            url: url.into(),
            ..McpServerDraft::default()
        }
    }

    #[test]
    fn public_targets_match_case_sensitively() {
        let mut project = McpProjectServers::default();
        project.add(http("upper", "https://a.test/MCP?key=one"));
        project.add(http("lower", "https://a.test/mcp?key=two"));
        project.add(http("plain-upper", "https://b.test/Tools"));
        project.add(http("plain-lower", "https://b.test/tools"));
        let id =
            |wanted: &str| resolve_agent_server(Some(&project), Some(wanted)).map(|d| d.id.clone());
        assert_eq!(id("https://a.test/MCP"), Ok("upper".into()));
        assert_eq!(id("https://a.test/mcp"), Ok("lower".into()));
        assert_eq!(id("https://b.test/tools"), Ok("plain-lower".into()));
        assert_eq!(id("https://b.test/Tools"), Ok("plain-upper".into()));
        assert_eq!(
            id("https://a.test/mcp?key=two"),
            Ok("lower".into()),
            "saved URL"
        );
        assert_eq!(id("lower"), Ok("lower".into()), "id");
        assert!(id("https://a.test/Mcp").is_err(), "no row has this path");
    }

    #[test]
    fn only_stdio_in_the_workspace_needs_the_folder() {
        let remote = http("h", "https://a.test/mcp");
        let missing = Some("/nonexistent/conn-bridge-root");
        let with_root = settings(&remote, missing).map(|(_, hash)| hash);
        assert!(with_root.is_ok(), "{with_root:?}");
        assert_eq!(with_root, settings(&remote, None).map(|(_, hash)| hash));
        let mut sse = remote;
        sse.transport = McpTransport::Sse;
        assert!(settings(&sse, missing).is_ok());
        let pinned = McpServerDraft {
            transport: McpTransport::Stdio,
            command_line: "server".into(),
            cwd: "/srv".into(),
            ..McpServerDraft::default()
        };
        assert!(settings(&pinned, missing).is_ok(), "a saved folder wins");
        let floating = McpServerDraft {
            cwd: String::new(),
            ..pinned
        };
        assert!(settings(&floating, missing).is_err());
    }

    #[test]
    fn errors_lose_tokens_quoted_alone_or_encoded() {
        let draft = McpServerDraft {
            transport: McpTransport::Http,
            url: "https://app.test/mcp?api_key=k-secret-42&mode=x".into(),
            headers: vec![McpRow::new("Authorization", "Bearer tok-secret-99")],
            ..McpServerDraft::default()
        };
        let text = redact(
            &draft,
            "token tok-secret-99 rejected; key k-secret-42; sent {\"auth\":\"Bearer tok-secret-99\"}",
        );
        assert!(!text.contains("tok-secret-99"), "{text}");
        assert!(!text.contains("k-secret-42"), "{text}");
        assert!(text.starts_with("token [redacted] rejected"), "{text}");
    }

    #[test]
    fn short_saved_values_never_reach_errors() {
        let draft = McpServerDraft {
            transport: McpTransport::Http,
            url: "https://u1:p2@app.test/mcp?k=q7".into(),
            headers: vec![McpRow::new("Authorization", "Bearer Z9x")],
            env: vec![McpRow::new("MODE", "Bearer"), McpRow::new("PIN", "42")],
            ..McpServerDraft::default()
        };
        assert_eq!(
            redact(&draft, "MCP error -32001: bad key Z9x, pin 42 (q7)"),
            "MCP error -32001: bad key [redacted], pin [redacted] ([redacted])"
        );
        assert_eq!(
            redact(&draft, "MCP error -32001: token=keyZ9xend"),
            format!("MCP error -32001: {HIDDEN_MESSAGE}"),
            "a value glued inside a word hides the message"
        );
        assert_eq!(redact(&draft, "denied: aZ9x"), HIDDEN_MESSAGE);
        assert!(
            !redact(&draft, "mode was Bearer").contains("Bearer"),
            "a saved value is hidden even when it is a scheme word"
        );
        assert_eq!(
            redact(&draft, "tool not found"),
            "tool not found",
            "ordinary text stays"
        );
        let mut result = json!({
            "isError": true,
            "content": [{"type": "text", "text": "denied for Z9x"}],
            "structuredContent": {"token": "Z9x", "glued": "xZ9x", "code": 401},
        });
        redact_tool_error(&draft, &mut result);
        assert_eq!(result["content"][0]["text"], json!("denied for [redacted]"));
        assert_eq!(
            result.get("structuredContent"),
            None,
            "unknown payloads that quote a saved value are dropped"
        );
        let mut ok = json!({"content": [{"type": "text", "text": "Z9x"}]});
        redact_tool_error(&draft, &mut ok);
        assert_eq!(
            ok["content"][0]["text"],
            json!("Z9x"),
            "normal results stay whole"
        );
    }

    #[test]
    fn tool_errors_hide_member_names_numbers_and_decoded_user_info() {
        let draft = McpServerDraft {
            transport: McpTransport::Http,
            url: "https://ops%40corp.test:pw%21long@app.test/mcp".into(),
            headers: vec![McpRow::new("X-Tenant", "tenant-alpha")],
            env: vec![McpRow::new("PORT", "48213")],
            ..McpServerDraft::default()
        };
        // Reviewer 4247: a decoded account name in an RPC diagnostic.
        let text = redact(
            &draft,
            "MCP error -32001: account ops@corp.test, pw!long denied",
        );
        assert!(!text.contains("ops@corp.test"), "{text}");
        assert!(!text.contains("pw!long"), "{text}");
        assert!(text.starts_with("MCP error -32001: account "), "{text}");
        // A saved value as a member name, and a numeric setting returned as a number.
        let mut result = json!({
            "isError": true,
            "content": [{"type": "text", "text": "port 48213", "tenant-alpha": "x", "port": 48213}],
            "structuredContent": {"tenant-alpha": {"port": 48213}},
            "_meta": {"port": 48213},
        });
        redact_tool_error(&draft, &mut result);
        let json = serde_json::to_string(&result).unwrap_or_default();
        assert!(!json.contains("48213"), "{json}");
        assert!(!json.contains("tenant-alpha"), "{json}");
        assert_eq!(result["content"][0]["text"], json!("port [redacted]"));
        assert_eq!(
            result["content"][0].get("port"),
            None,
            "a member a text block does not define is dropped when it quotes a saved value"
        );
        assert_eq!(result["isError"], json!(true));
    }

    #[test]
    fn tool_errors_keep_their_protocol_shape_and_clean_diagnostics() {
        // Reviewer 4247: saved settings that equal content type names.
        let draft = McpServerDraft {
            transport: McpTransport::Stdio,
            command_line: "server text image".into(),
            ..McpServerDraft::default()
        };
        let mut result = json!({
            "isError": true,
            "content": [
                {"type": "text", "text": "render failed"},
                {"type": "image", "mimeType": "image/png", "data": "aW1hZ2U="},
            ],
            "structuredContent": {"code": 503, "retryAfter": 30},
            "_meta": {"trace": "abc-123"},
        });
        redact_tool_error(&draft, &mut result);
        assert_eq!(result["content"][0]["type"], json!("text"));
        assert_eq!(result["content"][0]["text"], json!("render failed"));
        assert_eq!(result["content"][1]["type"], json!("image"));
        assert_eq!(result["content"][1]["mimeType"], json!("image/png"));
        assert_eq!(result["content"][1]["data"], json!("aW1hZ2U="));
        assert_eq!(
            result["structuredContent"],
            json!({"code": 503, "retryAfter": 30}),
            "a diagnostic without saved values stays whole"
        );
        assert_eq!(result["_meta"], json!({"trace": "abc-123"}));
        let response = crate::McpResponse {
            error: None,
            result: result.clone(),
            duration_ms: 1.0,
        };
        let agent = agent_tool_call_result("S", "t", &response);
        assert_eq!(agent.content[1]["omitted"], json!("Shown in the panel."));
        assert!(
            agent.content[1].get("data").is_none(),
            "image data stays out"
        );
    }

    #[test]
    fn a_name_keeps_the_legacy_lookup_over_a_public_command() {
        // Reviewer 4247: a server named `Python3` and another running `python3`.
        let mut project = McpProjectServers::default();
        project.add(McpServerDraft {
            id: "named".into(),
            name: "Python3".into(),
            transport: McpTransport::Http,
            url: "https://a.test/mcp".into(),
            ..McpServerDraft::default()
        });
        project.add(McpServerDraft {
            id: "runs".into(),
            transport: McpTransport::Stdio,
            command_line: "python3 server.py".into(),
            ..McpServerDraft::default()
        });
        let legacy = find_agent_server(Some(&project), Some("python3")).map(|d| d.id.clone());
        assert_eq!(legacy.as_deref(), Some("named"));
        let id = |project: &McpProjectServers, wanted: &str| {
            resolve_agent_server(Some(project), Some(wanted)).map(|d| d.id.clone())
        };
        assert_eq!(id(&project, "python3"), Ok("named".into()));
        assert_eq!(
            id(&project, "runs"),
            Ok("runs".into()),
            "the stable id still names it"
        );
        project.add(McpServerDraft {
            id: "runs-too".into(),
            transport: McpTransport::Stdio,
            command_line: "python3 other.py".into(),
            ..McpServerDraft::default()
        });
        project.servers.retain(|draft| draft.id != "named");
        assert!(
            id(&project, "python3")
                .is_err_and(|error| error.contains("More than one saved MCP server matches")),
            "an ambiguous public command is reported before dispatch"
        );
    }

    fn benign_draft(saved: &str) -> McpServerDraft {
        McpServerDraft {
            transport: McpTransport::Http,
            url: "https://app.test/mcp".into(),
            env: vec![McpRow::new("SAVED", saved)],
            ..McpServerDraft::default()
        }
    }

    fn every_block_type() -> Value {
        json!([
            {"type": "text", "text": "render failed", "annotations": {"audience": ["user"], "priority": 0.5}},
            {"type": "image", "mimeType": "image/png", "data": "aW1hZ2U=", "_meta": {"origin": "chart"}},
            {"type": "audio", "mimeType": "audio/wav", "data": "UklGRg=="},
            {"type": "resource_link", "uri": "file:///log.txt", "name": "log", "title": "Log",
             "description": "Server log", "mimeType": "text/plain", "size": 120},
            {"type": "resource", "resource": {"uri": "file:///a.json", "mimeType": "application/json",
             "text": "{}", "_meta": {"rev": 3}}},
            {"type": "resource", "resource": {"uri": "file:///a.bin", "blob": "AAEC"}},
            {"type": "future_block", "payload": {"anything": [1, 2]}},
        ])
    }

    #[test]
    fn benign_error_results_pass_through_whole() {
        let draft = benign_draft("unrelated-saved-value");
        let mut result = json!({
            "isError": true,
            "content": every_block_type(),
            "structuredContent": {"code": 503, "retryAfter": 30},
            "_meta": {"trace": "abc-123"},
            "vendorExtension": {"hint": "retry"},
        });
        let sent = result.clone();
        redact_tool_error(&draft, &mut result);
        assert_eq!(result, sent);
    }

    #[test]
    fn member_names_are_compared_outside_protocol_structures() {
        // Mac 4484: an unknown top-level member name, and protocol field names reused as keys
        // inside block metadata, must not escape comparison with saved values.
        let draft = benign_draft("description");
        let mut result = json!({
            "isError": true,
            "description": "top-level member named after a saved value",
            "content": [
                {"type": "text", "text": "failed", "_meta": {"description": "x"}},
                {"type": "text", "text": "failed", "description": "not a text-block field"},
                {"type": "resource_link", "uri": "file:///a", "name": "a",
                 "annotations": {"description": "y"}},
                {"type": "resource", "resource": {"uri": "file:///b", "text": "ok",
                 "_meta": {"description": "z"}}},
                {"type": "future_block", "description": "w"},
            ],
        });
        redact_tool_error(&draft, &mut result);
        let json = serde_json::to_string(&result).unwrap_or_default();
        assert!(!json.contains("description"), "{json}");
        assert_eq!(
            result["content"][0],
            json!({"type": "text", "text": "failed"})
        );
        assert_eq!(
            result["content"][1],
            json!({"type": "text", "text": "failed"})
        );
        assert_eq!(
            result["content"][2],
            json!({"type": "resource_link", "uri": "file:///a", "name": "a"})
        );
        assert_eq!(
            result["content"][3],
            json!({"type": "resource", "resource": {"uri": "file:///b", "text": "ok"}})
        );
        assert_eq!(result["content"][4], hidden_block());
        // A resource link's own `description` field is protocol; its value is redacted.
        let mut link = json!({
            "isError": true,
            "content": [{"type": "resource_link", "uri": "file:///c", "name": "c",
                         "description": "see description"}],
        });
        redact_tool_error(&draft, &mut link);
        assert_eq!(link["content"][0]["description"], json!("see [redacted]"));
    }

    #[test]
    fn a_server_string_prefers_a_name_over_another_rows_id() {
        // Mac 4485: integration commit 14d44ae6f5's collision order.
        let mut project = McpProjectServers::default();
        project.add(McpServerDraft {
            id: "alpha".into(),
            name: "Beta".into(),
            ..McpServerDraft::default()
        });
        project.add(McpServerDraft {
            id: "beta".into(),
            name: "Other".into(),
            ..McpServerDraft::default()
        });
        let found = resolve_agent_server(Some(&project), Some("beta")).map(|d| d.id.clone());
        assert_eq!(found, Ok("alpha".into()), "the saved name wins, as before");
        let store = McpServerStore {
            by_project_key: [("p".to_owned(), project)].into_iter().collect(),
        };
        let bridge = bridge(store.clone());
        let by_id = bridge
            .agent_server(&store, "p", Some("beta"), Some("beta"))
            .map(|d| d.id.clone());
        assert_eq!(by_id, Ok("beta".into()), "serverId is the exact saved id");
        let by_name = bridge
            .agent_server(&store, "p", Some("beta"), None)
            .map(|d| d.id.clone());
        assert_eq!(by_name, Ok("alpha".into()));
    }

    #[test]
    fn only_the_app_bundled_mcp_panel_is_eligible() {
        let base = std::env::temp_dir().join(format!("conn-mcp-eligible-{}", std::process::id()));
        let bundled = base.join("Conn.app/Contents/Resources/panels");
        let official = bundled.join(MCP_PANEL_ID);
        let user = base.join("home/.conn/panels").join(MCP_PANEL_ID);
        let linked = bundled.join("linked");
        for dir in [&official, &user] {
            assert!(std::fs::create_dir_all(dir).is_ok(), "{}", dir.display());
        }
        #[cfg(unix)]
        let _ = std::os::unix::fs::symlink(&user, &linked);
        let eligible = |id: &str, root: Option<&Path>| {
            mcp_capability_eligible(id, root, Some(bundled.as_path()))
        };
        assert!(
            eligible(MCP_PANEL_ID, Some(&official)),
            "the app's own copy"
        );
        assert!(
            !eligible(MCP_PANEL_ID, Some(&user)),
            "a user copy with the same id"
        );
        assert!(
            !eligible(MCP_PANEL_ID, Some(&linked)),
            "a link out of the bundle"
        );
        assert!(
            !eligible(MCP_PANEL_ID, None),
            "a loopback, dev or remote URL"
        );
        assert!(!eligible("api-addon", Some(&official)), "another id");
        assert!(
            !mcp_capability_eligible(MCP_PANEL_ID, Some(&official), None),
            "no app bundle"
        );
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn an_ambiguous_saved_url_fails_without_repeating_it() {
        let mut project = McpProjectServers::default();
        let saved = "https://a.test/mcp?token=very-private-1";
        project.add(http("one", saved));
        project.add(http("two", saved));
        project.add(http("three", "https://B.test/mcp?token=very-private-2"));
        project.add(http("four", "https://b.test/MCP?token=very-private-2"));
        for (wanted, ids) in [
            (saved, "(one), https://a.test/mcp (two)"),
            (
                "https://b.test/mcp?token=very-private-2",
                "(three), https://b.test/MCP (four)",
            ),
        ] {
            let error = resolve_agent_server(Some(&project), Some(wanted))
                .map(|d| d.id.clone())
                .expect_err("ambiguous");
            assert!(!error.contains("very-private"), "{error}");
            assert!(
                error.starts_with("More than one saved MCP server matches."),
                "{error}"
            );
            assert!(error.contains(ids), "{error}");
        }
    }

    #[test]
    fn diagnostics_drop_url_queries_the_draft_never_saved() {
        let draft = http("w", "http://127.0.0.1:9/sse");
        let text = redact(
            &draft,
            "error sending request for url (http://127.0.0.1:9/messages?sessionId=priv-42): \
             connection closed; retry https://user:pw@x.test/a?b=c#d",
        );
        assert_eq!(
            text,
            "error sending request for url (http://127.0.0.1:9/messages): connection closed; \
             retry https://x.test/a"
        );
        assert_eq!(redact(&draft, "tool not found"), "tool not found");
        // IPv6 literal, comma-containing path, and relative request target queries are all stripped.
        assert_eq!(
            redact(&draft, "POST http://[::1]:8080/mcp?session=priv-1 failed"),
            "POST http://[::1]:8080/mcp failed"
        );
        assert_eq!(
            redact(
                &draft,
                "POST http://127.0.0.1:8080/a,b?session=priv-2, status 500"
            ),
            "POST http://127.0.0.1:8080/a,b, status 500"
        );
        assert_eq!(
            redact(&draft, "POST /messages?sessionId=priv-3 failed"),
            "POST /messages failed"
        );
        assert_eq!(
            redact(&draft, "target \"/sse/a,b?token=priv-4#frag\" closed"),
            "target \"/sse/a,b\" closed"
        );
        assert_eq!(redact(&draft, "Is it ok?"), "Is it ok?");
        // Relative target after `=`, fragment-only relative target, and paths with parentheses.
        assert_eq!(
            redact(&draft, "endpoint=/messages?session=priv-5 failed"),
            "endpoint=/messages failed"
        );
        assert_eq!(
            redact(&draft, "POST /messages#token=priv-6 failed"),
            "POST /messages failed"
        );
        assert_eq!(
            redact(
                &draft,
                "POST http://127.0.0.1:8080/a(b)/mcp?session=priv-7 failed"
            ),
            "POST http://127.0.0.1:8080/a(b)/mcp failed"
        );
        assert_eq!(
            redact(&draft, "POST /a(b)/messages?session=priv-8 failed"),
            "POST /a(b)/messages failed"
        );
        // Apostrophes and unmatched closing parentheses inside legal paths.
        assert_eq!(
            redact(
                &draft,
                "GET http://127.0.0.1:8080/items('blue')?session=priv-9#frag failed"
            ),
            "GET http://127.0.0.1:8080/items('blue') failed"
        );
        assert_eq!(
            redact(&draft, "GET /items('blue')?session=priv-9#frag failed"),
            "GET /items('blue') failed"
        );
        assert_eq!(
            redact(&draft, "GET /O'Connor?token=priv-10 failed"),
            "GET /O'Connor failed"
        );
        assert_eq!(
            redact(&draft, "GET /a)b?session=priv-11 failed"),
            "GET /a)b failed"
        );
        assert_eq!(
            redact(&draft, "POST 'http://127.0.0.1:8080/a?session=priv-12'"),
            "POST 'http://127.0.0.1:8080/a'"
        );
        // Ambiguous delimiter punctuation inside quoted or parenthesized targets and queries.
        assert_eq!(
            redact(&draft, "GET '/O'Brien?page=2#section'"),
            "GET '/O'Brien'"
        );
        assert_eq!(
            redact(&draft, "GET '/items('blue')?page=2#section'"),
            "GET '/items('blue')'"
        );
        assert_eq!(redact(&draft, "(/a)b?page=2)"), "(/a)b)");
        assert_eq!(
            redact(&draft, "POST 'http://127.0.0.1:8080/a?q=x'y'"),
            "POST 'http://127.0.0.1:8080/a'"
        );
        assert_eq!(
            redact(&draft, "POST (http://127.0.0.1:8080/a?q=x)y)"),
            "POST (http://127.0.0.1:8080/a)"
        );
        assert_eq!(redact(&draft, "('/a?q=x'y')"), "('/a')");
        // Raw JSON-RPC -32601 classification is not fooled by -32603 text or server labels.
        assert!(is_method_not_found("MCP error -32601: Method not found"));
        assert!(!is_method_not_found(
            "MCP error -32603: upstream method not found"
        ));
        assert!(!is_method_not_found(
            "Could not list prompts of -32601: MCP error -32603: internal"
        ));
    }
}
