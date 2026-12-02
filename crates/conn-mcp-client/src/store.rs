//! The MCP panel's state, without the UI (Conn's `apps/web/src/mcp/mcpStore.ts`): saved
//! servers per project, and per session its status, lists, log, calls, and forms. The panel
//! owns one [`McpServerStore`] (persisted) and one [`McpSession`] per session key; it calls the
//! reducers here as [`McpSessions`](super::McpSessions) answers and its events arrive.

use std::collections::HashMap;
use std::io::{self, Write as _};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use super::servers::{
    AgentMcpCallResult, AgentMcpServer, McpServerDraft, agent_server_draft, agent_tool_call_result,
    fields_from_schema, form_from_arguments, mcp_server_label,
};
use super::types::{
    McpCapabilities, McpConnectResponse, McpEvent, McpEventKind, McpMethod, McpResponse,
    McpServerInfo,
};

/// The persisted store's name in Conn's `localStorage`.
pub const SERVER_STORE_NAME: &str = "t3code:mcp-servers:v1";
/// The most log rows a session keeps.
pub const MAX_LOG_ENTRIES: usize = 1_000;

// ─── What servers list ──────────────────────────────────────────────────────

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpToolAnnotations {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only_hint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destructive_hint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotent_hint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_world_hint: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpTool {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub input_schema: Value,
    #[serde(default)]
    pub output_schema: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotations: Option<McpToolAnnotations>,
    /// `_meta`, where MCP Apps put `ui.resourceUri`.
    #[serde(default, rename = "_meta", skip_serializing_if = "Value::is_null")]
    pub meta: Value,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpResource {
    pub uri: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpResourceTemplate {
    pub uri_template: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpPromptArgument {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpPrompt {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments: Option<Vec<McpPromptArgument>>,
}

/// The items of `response.result[name]` that parse; others are skipped.
pub fn list_of<T: serde::de::DeserializeOwned>(response: &McpResponse, name: &str) -> Vec<T> {
    response
        .result
        .get(name)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|item| serde_json::from_value(item.clone()).ok())
                .collect()
        })
        .unwrap_or_default()
}

// ─── Saved servers ──────────────────────────────────────────────────────────

/// One project's saved servers.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpProjectServers {
    pub servers: Vec<McpServerDraft>,
    pub selected_id: Option<String>,
    /// Durable environment ownership marker for legacy raw-key entries; prevents a linked
    /// environment from claiming an unproven primary raw entry if primary is temporarily absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_environment: Option<String>,
}

impl McpProjectServers {
    /// Adds the server (replacing one with its id) and selects it.
    pub fn add(&mut self, server: McpServerDraft) {
        self.servers.retain(|candidate| candidate.id != server.id);
        self.selected_id = Some(server.id.clone());
        self.servers.push(server);
    }

    /// Adds or replaces the server with its id, leaving `selected_id` untouched.
    pub fn upsert(&mut self, server: McpServerDraft) {
        self.servers.retain(|candidate| candidate.id != server.id);
        self.servers.push(server);
    }

    /// Edits the server with `id`; its id stays.
    pub fn change(&mut self, id: &str, patch: impl FnOnce(&mut McpServerDraft)) {
        if let Some(server) = self.servers.iter_mut().find(|server| server.id == id) {
            patch(server);
            server.id = id.to_owned();
        }
    }

    pub fn select(&mut self, id: &str) {
        self.selected_id = Some(id.to_owned());
    }

    /// Removes the server; when it was selected, its neighbour is.
    pub fn remove(&mut self, id: &str) {
        let index = self.servers.iter().position(|server| server.id == id);
        self.servers.retain(|server| server.id != id);
        if self.selected_id.as_deref() == Some(id) {
            let neighbour = index.and_then(|index| {
                self.servers
                    .get(index.min(self.servers.len().saturating_sub(1)))
            });
            self.selected_id = neighbour.map(|server| server.id.clone());
        }
    }

    /// The selected server, if any.
    pub fn selected(&self) -> Option<&McpServerDraft> {
        let id = self.selected_id.as_deref()?;
        self.servers.iter().find(|server| server.id == id)
    }
}

/// Saved servers by project key; persist it as JSON under [`SERVER_STORE_NAME`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpServerStore {
    pub by_project_key: HashMap<String, McpProjectServers>,
}

impl McpServerStore {
    pub fn project(&self, project_key: &str) -> Option<&McpProjectServers> {
        self.by_project_key.get(project_key)
    }

    pub fn project_mut(&mut self, project_key: &str) -> &mut McpProjectServers {
        self.by_project_key
            .entry(project_key.to_owned())
            .or_default()
    }

    /// Saves an agent's server in the project (updating the one with its name, else its URL or
    /// command) and selects it, without connecting. Returns the saved server.
    pub fn prepare_agent_server(
        &mut self,
        project_key: &str,
        request: &AgentMcpServer,
    ) -> McpServerDraft {
        let existing = self
            .project(project_key)
            .map_or(&[][..], |project| project.servers.as_slice());
        let (draft, _) = agent_server_draft(existing, request);
        self.project_mut(project_key).add(draft.clone());
        draft
    }

    /// As [`Self::prepare_agent_server`], but leaves the project's `selected_id` untouched so a
    /// background thread sharing the project does not change the visible thread's picker.
    pub fn upsert_agent_server(
        &mut self,
        project_key: &str,
        request: &AgentMcpServer,
    ) -> McpServerDraft {
        let existing = self
            .project(project_key)
            .map_or(&[][..], |project| project.servers.as_slice());
        let (draft, _) = agent_server_draft(existing, request);
        self.project_mut(project_key).upsert(draft.clone());
        draft
    }

    pub fn legacy_assignment_hint(&self, scoped_key: &str) -> Option<&'static str> {
        let (environment, raw_key) = scoped_key.split_once(':')?;
        if environment.is_empty() {
            return None;
        }
        if self
            .unclaimed_legacy_project(environment, raw_key, scoped_key)
            .is_some()
        {
            return Some(
                "Use assign_legacy_servers or the MCP Client legacy saved servers banner to assign the servers to this environment. Then retry.",
            );
        }
        self.unclaimed_legacy_project(environment, crate::bridge::DEFAULT_PROJECT_KEY, scoped_key)
            .map(|_| "Legacy scratch/General MCP servers are available for explicit recovery. If they belong to this thread, preview assign_legacy_servers with source=default, then confirm the same source. No servers have been assigned yet.")
    }

    /// Resolves a named native agent call using its host-selected storage scope.
    pub fn agent_call_server(
        &self,
        project_key: &str,
        wanted: Option<&str>,
    ) -> Result<&McpServerDraft, String> {
        if let Some(hint) = self.legacy_assignment_hint(project_key) {
            return Err(hint.into());
        }
        agent_call_server(self.project(project_key), wanted)
    }

    /// Returns the number of saved servers in an unassigned legacy raw-key entry (`raw_key`)
    /// when `scoped_key` does not yet hold any servers and `raw_key` is not marked for a different
    /// environment. Never exposes URLs, headers, or env.
    pub fn unclaimed_legacy_project(
        &self,
        env: &str,
        raw_key: &str,
        scoped_key: &str,
    ) -> Option<usize> {
        if raw_key == scoped_key {
            return None;
        }
        if self
            .by_project_key
            .get(scoped_key)
            .is_some_and(|existing| !existing.servers.is_empty())
        {
            return None;
        }
        let legacy = self.by_project_key.get(raw_key)?;
        if legacy
            .owner_environment
            .as_deref()
            .is_some_and(|marked| marked != env)
        {
            return None;
        }
        (!legacy.servers.is_empty()).then_some(legacy.servers.len())
    }

    /// Explicitly assigns (moves) an unassigned legacy raw-key entry (`raw_key`) to `scoped_key`
    /// after local human confirmation, preserving exact server IDs, `selected_id`, headers, and
    /// env. Refuses if `scoped_key` already holds saved servers, `raw_key` is marked for another
    /// environment, or `raw_key` is absent.
    pub fn assign_legacy_project(
        &mut self,
        env: &str,
        raw_key: &str,
        scoped_key: &str,
    ) -> Result<bool, String> {
        if raw_key == scoped_key {
            return Ok(false);
        }
        if self
            .by_project_key
            .get(scoped_key)
            .is_some_and(|existing| !existing.servers.is_empty())
        {
            return Err("This environment already has saved MCP servers for this project.".into());
        }
        if self
            .by_project_key
            .get(raw_key)
            .and_then(|entry| entry.owner_environment.as_deref())
            .is_some_and(|marked| marked != env)
        {
            return Err("These legacy MCP servers belong to a different environment.".into());
        }
        let Some(entry) = self.by_project_key.remove(raw_key) else {
            return Ok(false);
        };
        self.by_project_key.insert(scoped_key.to_owned(), entry);
        Ok(true)
    }

    /// Changes after a committed in-process edit, so mounted native editors can reload.
    pub fn file_revision() -> u64 {
        STORE_REVISION.load(Ordering::Acquire)
    }

    /// Serializes concurrent in-process writers, loads the latest store from `path` (failing on
    /// unreadable/malformed files), applies `change`, and atomically writes the result.
    pub fn transact_file<T>(
        path: &Path,
        project_key: &str,
        change: impl FnOnce(&mut Self, &str) -> Result<T, String>,
    ) -> Result<(Self, T), String> {
        let _guard = STORE_WRITE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut store = Self::load_from_file(path)?;
        let value = store.commit_to_file(path, project_key, change)?;
        STORE_REVISION.fetch_add(1, Ordering::Release);
        Ok((store, value))
    }

    /// Atomically moves a pre-existing native raw-key entry (`raw_key`) to its permanent
    /// environment-scoped key (`scoped_key`) ONLY when `raw_key` carries durable ownership
    /// evidence matching `env` (`owner_environment == Some(env)`) and `scoped_key` does not yet
    /// exist. Unproven raw entries (`owner_environment: None`) are never reassigned.
    pub fn claim_legacy_project(&mut self, env: &str, raw_key: &str, scoped_key: &str) -> bool {
        if raw_key == scoped_key || self.by_project_key.contains_key(scoped_key) {
            return false;
        }
        let owned_by_env = self
            .by_project_key
            .get(raw_key)
            .is_some_and(|entry| entry.owner_environment.as_deref() == Some(env));
        if !owned_by_env {
            return false;
        }
        let Some(entry) = self.by_project_key.remove(raw_key) else {
            return false;
        };
        self.by_project_key.insert(scoped_key.to_owned(), entry);
        true
    }
    /// Reads the store from `path`. Only a genuinely absent file (`NotFound`) returns an empty
    /// store; unreadable files (e.g. mode `0200`), malformed JSON, and dangling or unreadable
    /// symlinks return an error so a caller never overwrites existing projects with an empty store.
    pub fn load_from_file(path: &Path) -> Result<Self, String> {
        let target = match std::fs::symlink_metadata(path) {
            Ok(meta) if meta.file_type().is_symlink() => {
                std::fs::canonicalize(path).map_err(|e| format!("could not read servers: {e}"))?
            }
            Ok(_) => path.to_path_buf(),
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(err) => return Err(format!("could not read servers: {err}")),
        };
        let text =
            std::fs::read_to_string(&target).map_err(|e| format!("could not read servers: {e}"))?;
        serde_json::from_str(&text).map_err(|e| format!("could not read servers: {e}"))
    }

    /// Writes the store to `path` whole or not at all: a private file beside it, then a rename
    /// over it. On any failure the file keeps its old bytes and no temporary file is left.
    pub fn write_to_file(&self, path: &Path) -> Result<(), String> {
        self.write_to_file_with(path, |file, json| file.write_all(json))
    }

    /// Applies `change` to the project's servers and writes the store. When the write fails the
    /// change is undone, so nothing acts on servers that were not saved.
    pub fn commit_to_file<T>(
        &mut self,
        path: &Path,
        project_key: &str,
        change: impl FnOnce(&mut Self, &str) -> Result<T, String>,
    ) -> Result<T, String> {
        self.commit_to_file_with(path, project_key, change, |file, json| file.write_all(json))
    }

    fn commit_to_file_with<T>(
        &mut self,
        path: &Path,
        project_key: &str,
        change: impl FnOnce(&mut Self, &str) -> Result<T, String>,
        write: impl FnOnce(&mut std::fs::File, &[u8]) -> io::Result<()>,
    ) -> Result<T, String> {
        let before = self.clone();
        let value = change(self, project_key)?;
        if let Err(error) = self.write_to_file_with(path, write) {
            *self = before;
            return Err(error);
        }
        Ok(value)
    }

    fn write_to_file_with(
        &self,
        path: &Path,
        write: impl FnOnce(&mut std::fs::File, &[u8]) -> io::Result<()>,
    ) -> Result<(), String> {
        let json =
            serde_json::to_vec_pretty(self).map_err(|e| format!("could not save servers: {e}"))?;
        replace_file(path, &json, write).map_err(|e| format!("could not save servers: {e}"))
    }
}

static STORE_REVISION: AtomicU64 = AtomicU64::new(0);
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
static STORE_WRITE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Replaces `path` with `bytes` through a same-folder temporary file created owner-only (saved
/// servers carry headers and env). An existing file's permissions carry over.
///
/// Respects real write permissions on an existing file (refusing to overwrite a read-only file via
/// directory-level `rename`) and preserves an existing symlink by atomically replacing its
/// resolved target (failing cleanly on dangling or unwritable symlink targets).
fn replace_file(
    path: &Path,
    bytes: &[u8],
    write: impl FnOnce(&mut std::fs::File, &[u8]) -> io::Result<()>,
) -> io::Result<()> {
    let target = match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => {
            let resolved = std::fs::canonicalize(path)?;
            std::fs::OpenOptions::new().write(true).open(&resolved)?;
            resolved
        }
        Ok(_) => {
            std::fs::OpenOptions::new().write(true).open(path)?;
            path.to_path_buf()
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => path.to_path_buf(),
        Err(err) => return Err(err),
    };
    let dir = target
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let name = target.file_name().map_or_else(
        || "store".into(),
        |name| name.to_string_lossy().into_owned(),
    );
    let tmp = dir.join(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        TMP_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let existing = std::fs::metadata(&target)
        .ok()
        .map(|meta| meta.permissions());
    let result = (|| {
        let mut file = create_private(&tmp)?;
        write(&mut file, bytes)?;
        file.sync_all()?;
        drop(file);
        if let Some(permissions) = existing {
            std::fs::set_permissions(&tmp, permissions)?;
        }
        std::fs::rename(&tmp, &target)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

#[cfg(unix)]
fn create_private(path: &Path) -> io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt as _;
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

#[cfg(not(unix))]
fn create_private(path: &Path) -> io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
}

// ─── Sessions ───────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum McpStatus {
    #[default]
    Disconnected,
    Connecting,
    Connected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum McpListKind {
    Tools,
    Resources,
    Prompts,
}

impl McpListKind {
    pub const ALL: [Self; 3] = [Self::Tools, Self::Resources, Self::Prompts];

    /// The `list_changed` notification that marks this list stale.
    fn from_notification(method: &str) -> Option<Self> {
        match method {
            "notifications/tools/list_changed" => Some(Self::Tools),
            "notifications/resources/list_changed" => Some(Self::Resources),
            "notifications/prompts/list_changed" => Some(Self::Prompts),
            _ => None,
        }
    }

    fn offered(self, capabilities: &McpCapabilities) -> bool {
        match self {
            Self::Tools => capabilities.tools,
            Self::Resources => capabilities.resources,
            Self::Prompts => capabilities.prompts,
        }
    }

    /// The requests that load this list (resources also loads templates).
    pub fn methods(self) -> &'static [McpMethod] {
        match self {
            Self::Tools => &[McpMethod::ToolsList],
            Self::Resources => &[McpMethod::ResourcesList, McpMethod::ResourceTemplatesList],
            Self::Prompts => &[McpMethod::PromptsList],
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum McpDetailTab {
    #[default]
    Overview,
    Playground,
}

/// A JSON-RPC id.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RpcId {
    Number(i64),
    String(String),
}

impl RpcId {
    fn from_value(value: Option<&Value>) -> Option<Self> {
        match value? {
            Value::String(id) => Some(Self::String(id.clone())),
            Value::Number(id) => id.as_i64().map(Self::Number),
            _ => None,
        }
    }
}

/// One row of the Log tab.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpLogEntry {
    pub id: u64,
    pub at: u64,
    /// `send`, `receive`, `stderr`, or `closed`.
    pub kind: String,
    /// The request's method, also on its response.
    pub method: Option<String>,
    pub rpc_id: Option<RpcId>,
    pub is_error: bool,
    pub message: Value,
    pub text: Option<String>,
}

/// One call's last result.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct McpCall {
    pub response: Option<McpResponse>,
    pub running: bool,
}

/// One session's panel state.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct McpSession {
    pub status: McpStatus,
    pub error: Option<String>,
    pub info: Option<McpServerInfo>,
    pub tools: Option<Vec<McpTool>>,
    pub resources: Option<Vec<McpResource>>,
    pub templates: Option<Vec<McpResourceTemplate>>,
    pub prompts: Option<Vec<McpPrompt>>,
    pub list_errors: HashMap<McpListKind, String>,
    pub log: Vec<McpLogEntry>,
    /// The last result per tool call, resource read, or prompt get, by the panel's call key
    /// (for example `tool:search`).
    pub calls: HashMap<String, McpCall>,
    /// Form text per call key, so arguments survive switching tools and tabs.
    pub forms: HashMap<String, HashMap<String, String>>,
    /// The tool the Tools tab shows; `None` for the first.
    pub selected_tool: Option<String>,
    /// The selected item's tab, kept across items.
    pub detail_tab: McpDetailTab,
    /// Request ids to methods, so a response's log row names its method.
    pending_methods: HashMap<RpcId, String>,
    next_log_id: u64,
}

/// One session per saved server of a project.
pub fn mcp_session_key(project_key: &str, server_id: &str) -> String {
    format!("{project_key}\u{0}{server_id}")
}

impl McpSession {
    /// Starts a connect: typed arguments, the picked tool, and the tab survive; the rest
    /// starts over.
    pub fn begin_connect(&mut self) {
        *self = Self {
            status: McpStatus::Connecting,
            forms: std::mem::take(&mut self.forms),
            selected_tool: self.selected_tool.take(),
            detail_tab: self.detail_tab,
            next_log_id: self.next_log_id,
            ..Self::default()
        };
    }

    /// Applies `connect`'s answer; true when connected, and the lists should load. An answer
    /// for a connect the user already left (disconnected) is ignored.
    pub fn finish_connect(&mut self, response: McpConnectResponse) -> bool {
        if self.status != McpStatus::Connecting {
            return false;
        }
        match (response.error, response.info) {
            (None, Some(info)) => {
                self.status = McpStatus::Connected;
                self.error = None;
                self.info = Some(info);
                true
            }
            (error, _) => {
                self.status = McpStatus::Disconnected;
                self.error = error;
                false
            }
        }
    }

    pub fn disconnect(&mut self) {
        self.status = McpStatus::Disconnected;
        self.error = None;
        self.pending_methods.clear();
    }

    /// The lists to load among `kinds`: those the server offers.
    pub fn lists_to_load(&self, kinds: &[McpListKind]) -> Vec<McpListKind> {
        let Some(info) = &self.info else {
            return Vec::new();
        };
        kinds
            .iter()
            .copied()
            .filter(|kind| kind.offered(&info.capabilities))
            .collect()
    }

    /// Applies a tools or prompts list answer.
    pub fn apply_list(&mut self, kind: McpListKind, response: &McpResponse) {
        match kind {
            McpListKind::Tools => self.tools = Some(list_of(response, "tools")),
            McpListKind::Prompts => self.prompts = Some(list_of(response, "prompts")),
            McpListKind::Resources => {
                self.resources = Some(list_of(response, "resources"));
            }
        }
        self.set_list_error(kind, response.error.clone());
    }

    /// Applies the resources and templates answers. Templates are optional; a server without
    /// them may answer with an error.
    pub fn apply_resources(&mut self, resources: &McpResponse, templates: &McpResponse) {
        self.resources = Some(list_of(resources, "resources"));
        self.templates = Some(if templates.error.is_some() {
            Vec::new()
        } else {
            list_of(templates, "resourceTemplates")
        });
        self.set_list_error(McpListKind::Resources, resources.error.clone());
    }

    fn set_list_error(&mut self, kind: McpListKind, error: Option<String>) {
        match error {
            Some(error) => self.list_errors.insert(kind, error),
            None => self.list_errors.remove(&kind),
        };
    }

    /// Adds the event to the log. Returns a list the server says changed, to reload.
    pub fn receive_event(&mut self, event: &McpEvent) -> Option<McpListKind> {
        let message = event.kind.message();
        let field = |name: &str| message.and_then(|message| message.get(name));
        let rpc_id = RpcId::from_value(field("id"));
        let mut method = field("method").and_then(Value::as_str).map(str::to_owned);
        if let (Some(method), Some(id), McpEventKind::Send { .. }) = (&method, &rpc_id, &event.kind)
        {
            self.pending_methods.insert(id.clone(), method.clone());
        }
        if method.is_none()
            && let Some(id) = &rpc_id
        {
            method = self.pending_methods.remove(id);
        }
        self.next_log_id += 1;
        let entry = McpLogEntry {
            id: self.next_log_id,
            at: event.at,
            kind: event.kind.as_str().to_owned(),
            method: method.clone(),
            rpc_id,
            is_error: field("error").is_some(),
            message: message.cloned().unwrap_or(Value::Null),
            text: event.kind.text().map(str::to_owned),
        };
        if self.log.len() >= MAX_LOG_ENTRIES {
            let excess = self.log.len() + 1 - MAX_LOG_ENTRIES;
            self.log.drain(..excess);
        }
        self.log.push(entry);
        if event.kind == McpEventKind::Closed {
            self.status = McpStatus::Disconnected;
            self.error = Some("The server closed the connection.".into());
            self.pending_methods.clear();
        }
        match (&event.kind, method) {
            (McpEventKind::Receive { .. }, Some(method)) => McpListKind::from_notification(&method),
            _ => None,
        }
    }

    /// Marks a call running, keeping its last result on screen.
    pub fn start_call(&mut self, call_key: &str) {
        let call = self.calls.entry(call_key.to_owned()).or_default();
        call.running = true;
    }

    pub fn finish_call(&mut self, call_key: &str, response: McpResponse) {
        self.calls.insert(
            call_key.to_owned(),
            McpCall {
                response: Some(response),
                running: false,
            },
        );
    }

    /// Shows a validation problem in the result area, as a failed call would.
    pub fn fail_call(&mut self, call_key: &str, error: impl Into<String>) {
        self.finish_call(call_key, McpResponse::failed(error, 0.0));
    }

    pub fn set_form(&mut self, call_key: &str, values: HashMap<String, String>) {
        self.forms.insert(call_key.to_owned(), values);
    }

    pub fn clear_log(&mut self) {
        self.log.clear();
    }

    /// The tool the Tools tab shows: the selected one, else the first.
    pub fn shown_tool(&self) -> Option<&McpTool> {
        let tools = self.tools.as_deref()?;
        self.selected_tool
            .as_deref()
            .and_then(|name| tools.iter().find(|tool| tool.name == name))
            .or_else(|| tools.first())
    }
}

// ─── Agent requests ─────────────────────────────────────────────────────────

const AGENT_DESCRIPTION_CHARS: usize = 200;

/// A tool as an agent sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentMcpTool {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// What an agent gets after connecting a server (Conn's `AgentPanelMcpResult`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentMcpResult {
    pub server: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_info: Option<String>,
    pub tools: Vec<AgentMcpTool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource_count: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_count: Option<usize>,
}

/// The connected session's summary for the agent that asked for it.
pub fn agent_connect_result(draft: &McpServerDraft, session: &McpSession) -> AgentMcpResult {
    agent_connect_summary(mcp_server_label(draft), session)
}

pub(crate) fn agent_connect_summary(server: String, session: &McpSession) -> AgentMcpResult {
    AgentMcpResult {
        server,
        server_info: session.info.as_ref().map(|info| {
            format!(
                "{} {}",
                info.title.as_deref().unwrap_or(&info.name),
                info.version
            )
        }),
        tools: session
            .tools
            .iter()
            .flatten()
            .map(|tool| AgentMcpTool {
                name: tool.name.clone(),
                description: tool
                    .description
                    .as_deref()
                    .filter(|description| !description.is_empty())
                    .map(|description| description.chars().take(AGENT_DESCRIPTION_CHARS).collect()),
            })
            .collect(),
        resource_count: session.resources.as_ref().map(Vec::len),
        prompt_count: session.prompts.as_ref().map(Vec::len),
    }
}

/// The saved server an agent's call names (by name or URL), else the selected or first one.
pub fn agent_call_server<'a>(
    project: Option<&'a McpProjectServers>,
    wanted: Option<&str>,
) -> Result<&'a McpServerDraft, String> {
    find_agent_server(project, wanted).ok_or_else(|| {
        let servers = project.map_or(&[][..], |project| project.servers.as_slice());
        let names = servers.iter().map(mcp_server_label).collect::<Vec<_>>();
        let names = if names.is_empty() {
            "none".to_owned()
        } else {
            names.join(", ")
        };
        let named = wanted
            .filter(|name| !name.is_empty())
            .map(|name| format!(" named \"{name}\""))
            .unwrap_or_default();
        format!("No saved MCP server{named}. Servers: {names}. Add one with mcp_connect.")
    })
}

pub(crate) fn find_agent_server<'a>(
    project: Option<&'a McpProjectServers>,
    wanted: Option<&str>,
) -> Option<&'a McpServerDraft> {
    let servers = project.map_or(&[][..], |project| project.servers.as_slice());
    let wanted_lower = wanted
        .map(|name| name.trim().to_lowercase())
        .filter(|name| !name.is_empty());
    match &wanted_lower {
        Some(wanted) => servers.iter().find(|server| {
            server.name.trim().to_lowercase() == *wanted
                || server.url.trim().to_lowercase() == *wanted
        }),
        None => project
            .and_then(McpProjectServers::selected)
            .or_else(|| servers.first()),
    }
}

/// Prepares an agent's tool call the way a user makes one: selects the tool, fills its form,
/// and opens the playground. Returns the call key and `tools/call` params to run.
pub fn prepare_agent_tool_call(
    draft: &McpServerDraft,
    session: &mut McpSession,
    tool_name: &str,
    arguments: &Map<String, Value>,
) -> Result<(String, Value), String> {
    let tools = session.tools.as_deref().unwrap_or_default();
    let Some(tool) = tools.iter().find(|tool| tool.name == tool_name) else {
        let names = tools
            .iter()
            .map(|tool| tool.name.as_str())
            .collect::<Vec<_>>();
        let names = if names.is_empty() {
            "none".to_owned()
        } else {
            names.join(", ")
        };
        return Err(format!(
            "{} has no tool \"{tool_name}\". Tools: {names}.",
            mcp_server_label(draft)
        ));
    };
    let call_key = format!("tool:{}", tool.name);
    let form = form_from_arguments(&fields_from_schema(&tool.input_schema), arguments);
    let name = tool.name.clone();
    session.set_form(&call_key, form);
    session.selected_tool = Some(name.clone());
    session.detail_tab = McpDetailTab::Playground;
    let params = serde_json::json!({ "name": name, "arguments": arguments });
    Ok((call_key, params))
}

/// The agent's answer once the call's response is in.
pub fn agent_tool_call_outcome(
    draft: &McpServerDraft,
    tool_name: &str,
    response: &McpResponse,
) -> Result<AgentMcpCallResult, String> {
    if let Some(error) = &response.error {
        return Err(error.clone());
    }
    Ok(agent_tool_call_result(
        &mcp_server_label(draft),
        tool_name,
        response,
    ))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn event(kind: McpEventKind) -> McpEvent {
        McpEvent {
            session_id: "s".into(),
            at: 7,
            kind,
        }
    }

    fn draft(id: &str, name: &str) -> McpServerDraft {
        McpServerDraft {
            id: id.into(),
            name: name.into(),
            ..McpServerDraft::default()
        }
    }

    #[test]
    fn saved_servers_add_select_and_remove() {
        let mut project = McpProjectServers::default();
        project.add(draft("a", "A"));
        project.add(draft("b", "B"));
        project.add(draft("c", "C"));
        assert_eq!(project.selected_id.as_deref(), Some("c"), "added selects");
        project.change("b", |server| {
            server.name = "Bee".into();
            server.id = "evil".into();
        });
        assert_eq!(project.servers[1].id, "b", "id kept");
        assert_eq!(project.servers[1].name, "Bee", "patched");
        project.select("b");
        project.remove("b");
        assert_eq!(project.selected_id.as_deref(), Some("c"), "neighbour");
        project.remove("c");
        assert_eq!(project.selected_id.as_deref(), Some("a"), "last neighbour");
        project.remove("a");
        assert_eq!(project.selected_id, None, "empty");
        let mut store = McpServerStore::default();
        store.project_mut("p").add(draft("x", "X"));
        let json = serde_json::to_value(&store).expect("json");
        assert_eq!(
            json["byProjectKey"]["p"]["selectedId"],
            json!("x"),
            "Conn's persisted shape"
        );
    }

    #[test]
    fn a_failed_save_keeps_every_projects_saved_servers() {
        use crate::servers::{McpPairs, McpRow};
        let dir = std::env::temp_dir().join(format!(
            "conn-mcp-store-{}-{}",
            std::process::id(),
            TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("dir");
        let path = dir.join("mcp.json");
        let mut store = McpServerStore::default();
        let mut laravel = draft("a1", "Laravel");
        laravel.url = "https://a.test/mcp".into();
        laravel.headers = vec![McpRow::new("Authorization", "Bearer a")];
        store.project_mut("project-a").add(laravel);
        let mut artisan = draft("b1", "Artisan");
        artisan.env = vec![McpRow::new("APP_KEY", "base64:b")];
        store.project_mut("project-b").add(artisan);
        store.project_mut("project-b").add(draft("b2", "Other"));
        store.project_mut("project-b").select("b1");
        store.write_to_file(&path).expect("first save");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).expect("mode");
        }
        let original = std::fs::read(&path).expect("saved");
        assert!(original.len() > 64);
        // Writes 64 bytes of the new store, then fails: a full disk or a killed write.
        let torn = |file: &mut std::fs::File, json: &[u8]| -> io::Result<()> {
            file.write_all(&json[..64])?;
            Err(io::Error::other("disk full"))
        };
        let unchanged = |store: &McpServerStore| {
            assert_eq!(
                std::fs::read(&path).expect("file"),
                original,
                "old bytes kept"
            );
            let reopened: McpServerStore =
                serde_json::from_slice(&std::fs::read(&path).expect("file")).expect("parses");
            assert_eq!(&reopened, store, "a restart reads every project back");
            let leftovers: Vec<_> = std::fs::read_dir(&dir)
                .expect("dir")
                .filter_map(Result::ok)
                .map(|entry| entry.file_name())
                .filter(|name| name != "mcp.json")
                .collect();
            assert!(
                leftovers.is_empty(),
                "no temporary file left: {leftovers:?}"
            );
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let mode = std::fs::metadata(&path).expect("meta").permissions().mode();
                assert_eq!(mode & 0o777, 0o640, "permissions kept");
            }
        };
        let before = store.clone();

        // mcp_connect: an upsert in project A.
        let connect = store.commit_to_file_with(
            &path,
            "project-a",
            |store, key| {
                Ok(store
                    .prepare_agent_server(
                        key,
                        &AgentMcpServer {
                            name: Some("New".into()),
                            url: Some("https://new.test/mcp".into()),
                            headers: Some(McpPairs(vec![("X-Key".into(), "k".into())])),
                            ..AgentMcpServer::default()
                        },
                    )
                    .id)
            },
            torn,
        );
        assert!(connect.is_err_and(|e| e.contains("could not save servers: disk full")));
        assert_eq!(store, before, "in memory too");
        unchanged(&before);

        // mcp_call naming a server: selects it in project B.
        let call = store.commit_to_file_with(
            &path,
            "project-b",
            |store, key| {
                let id = agent_call_server(store.project(key), Some("Other"))?
                    .id
                    .clone();
                store.project_mut(key).select(&id);
                Ok(id)
            },
            torn,
        );
        assert!(call.is_err());
        assert_eq!(store, before);
        unchanged(&before);

        // An ordinary save replaces the file whole and keeps its permissions.
        let id = store
            .commit_to_file(&path, "project-b", |store, key| {
                let id = agent_call_server(store.project(key), Some("Other"))?
                    .id
                    .clone();
                store.project_mut(key).select(&id);
                Ok(id)
            })
            .expect("saved");
        assert_eq!(id, "b2");
        let reopened: McpServerStore =
            serde_json::from_slice(&std::fs::read(&path).expect("file")).expect("parses");
        assert_eq!(reopened, store);
        assert_eq!(reopened.project("project-a"), before.project("project-a"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path).expect("meta").permissions().mode();
            assert_eq!(mode & 0o777, 0o640);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn agent_servers_are_saved_and_selected_without_losing_rows() {
        use crate::servers::{McpPairs, McpTransport};
        let pairs = |items: &[(&str, &str)]| {
            McpPairs(
                items
                    .iter()
                    .map(|(n, v)| ((*n).to_owned(), (*v).to_owned()))
                    .collect(),
            )
        };
        let rows = |server: &McpServerDraft| {
            (
                server
                    .headers
                    .iter()
                    .map(|r| (r.name.clone(), r.value.clone()))
                    .collect::<Vec<_>>(),
                server
                    .env
                    .iter()
                    .map(|r| (r.name.clone(), r.value.clone()))
                    .collect::<Vec<_>>(),
            )
        };
        let mut store = McpServerStore::default();
        store.project_mut("p").add(draft("other", "Other"));

        let http = store.prepare_agent_server(
            "p",
            &AgentMcpServer {
                name: Some("Laravel".into()),
                url: Some("https://app.test/mcp".into()),
                headers: Some(pairs(&[("Authorization", "Bearer s3cret")])),
                ..AgentMcpServer::default()
            },
        );
        assert_eq!(http.transport, McpTransport::Http);
        assert_eq!(store.project("p").and_then(|p| p.selected()), Some(&http));
        assert_eq!(
            rows(&http).0,
            vec![("Authorization".to_owned(), "Bearer s3cret".to_owned())]
        );

        // Same name: the saved server's id stays; URL and transport update; headers given
        // earlier survive when a later request omits them.
        let sse = store.prepare_agent_server(
            "p",
            &AgentMcpServer {
                name: Some("laravel".into()),
                url: Some("https://app.test/sse".into()),
                transport: Some(McpTransport::Sse),
                ..AgentMcpServer::default()
            },
        );
        assert_eq!(sse.id, http.id, "upserted, not duplicated");
        assert_eq!(
            (sse.transport, sse.url.as_str()),
            (McpTransport::Sse, "https://app.test/sse")
        );
        assert_eq!(rows(&sse).0, rows(&http).0, "headers kept");

        // Stdio by command, with env; then the same command renamed keeps its env.
        let stdio = store.prepare_agent_server(
            "p",
            &AgentMcpServer {
                command: Some("php artisan mcp:start".into()),
                env: Some(pairs(&[("APP_KEY", "base64:k")])),
                ..AgentMcpServer::default()
            },
        );
        assert_eq!(stdio.transport, McpTransport::Stdio);
        let renamed = store.prepare_agent_server(
            "p",
            &AgentMcpServer {
                command: Some("php artisan mcp:start".into()),
                name: Some("Artisan".into()),
                ..AgentMcpServer::default()
            },
        );
        assert_eq!(renamed.id, stdio.id);
        assert_eq!(renamed.name, "Artisan");
        assert_eq!(
            rows(&renamed).1,
            vec![("APP_KEY".to_owned(), "base64:k".to_owned())]
        );

        let project = store.project("p").expect("project");
        assert_eq!(project.servers.len(), 3, "other, laravel, artisan");
        assert_eq!(project.selected_id.as_deref(), Some(stdio.id.as_str()));
        assert!(store.project("q").is_none(), "other projects untouched");
    }

    #[test]
    fn log_names_responses_by_their_request() {
        let mut session = McpSession::default();
        session.begin_connect();
        session.receive_event(&event(McpEventKind::Send {
            message: json!({"jsonrpc":"2.0","id":3,"method":"tools/list"}),
        }));
        session.receive_event(&event(McpEventKind::Receive {
            message: json!({"jsonrpc":"2.0","id":3,"error":{"code":-1,"message":"x"}}),
        }));
        assert_eq!(
            session.log[1].method.as_deref(),
            Some("tools/list"),
            "method"
        );
        assert!(session.log[1].is_error, "error");
        assert_eq!(session.log[1].rpc_id, Some(RpcId::Number(3)), "id");
        let changed = session.receive_event(&event(McpEventKind::Receive {
            message: json!({"jsonrpc":"2.0","method":"notifications/tools/list_changed"}),
        }));
        assert_eq!(changed, Some(McpListKind::Tools), "reload tools");
        session.receive_event(&event(McpEventKind::Stderr {
            text: "warn".into(),
        }));
        assert_eq!(session.log[3].text.as_deref(), Some("warn"), "stderr");
        session.receive_event(&event(McpEventKind::Closed));
        assert_eq!(session.status, McpStatus::Disconnected, "closed");
        assert_eq!(
            session.error.as_deref(),
            Some("The server closed the connection."),
            "closed error"
        );
        for _ in 0..MAX_LOG_ENTRIES + 5 {
            session.receive_event(&event(McpEventKind::Stderr { text: "x".into() }));
        }
        assert_eq!(session.log.len(), MAX_LOG_ENTRIES, "capped");
    }

    #[test]
    fn connect_keeps_forms_and_loads_offered_lists() {
        let mut session = McpSession::default();
        session.set_form("tool:a", HashMap::from([("q".into(), "1".into())]));
        session.selected_tool = Some("a".into());
        session.error = Some("old".into());
        session.begin_connect();
        assert_eq!(session.status, McpStatus::Connecting, "connecting");
        assert!(session.forms.contains_key("tool:a"), "forms kept");
        assert_eq!(session.error, None, "error reset");
        let info = McpServerInfo {
            name: "s".into(),
            title: None,
            version: "1".into(),
            protocol_version: None,
            instructions: None,
            capabilities: McpCapabilities {
                tools: true,
                prompts: true,
                ..McpCapabilities::default()
            },
        };
        assert!(
            session.finish_connect(McpConnectResponse {
                error: None,
                info: Some(info),
                duration_ms: 1.0
            }),
            "connected"
        );
        assert_eq!(
            session.lists_to_load(&McpListKind::ALL),
            vec![McpListKind::Tools, McpListKind::Prompts],
            "offered"
        );
        session.apply_list(
            McpListKind::Tools,
            &McpResponse {
                error: None,
                result: json!({"tools":[{"name":"a","inputSchema":{"type":"object"}},{"bad":1}]}),
                duration_ms: 1.0,
            },
        );
        assert_eq!(
            session.tools.as_ref().map(Vec::len),
            Some(1),
            "parsed tools"
        );
        session.apply_resources(
            &McpResponse::failed("nope", 0.0),
            &McpResponse::failed("no templates", 0.0),
        );
        assert_eq!(
            session
                .list_errors
                .get(&McpListKind::Resources)
                .map(String::as_str),
            Some("nope"),
            "list error"
        );
        assert_eq!(session.templates, Some(Vec::new()), "templates optional");
    }

    #[test]
    fn agent_calls_pick_server_and_fill_form() {
        let mut project = McpProjectServers::default();
        project.add(draft("a", "App"));
        assert_eq!(
            agent_call_server(Some(&project), Some("other")).err(),
            Some(
                "No saved MCP server named \"other\". Servers: App. Add one with mcp_connect."
                    .into()
            ),
            "unknown server"
        );
        let server = agent_call_server(Some(&project), Some("app")).expect("server");
        let mut session = McpSession {
            tools: Some(vec![McpTool {
                name: "echo".into(),
                input_schema: json!({"properties":{"message":{"type":"string"}}}),
                ..McpTool::default()
            }]),
            ..McpSession::default()
        };
        let args = json!({"message": "hi"}).as_object().cloned().expect("args");
        assert_eq!(
            prepare_agent_tool_call(server, &mut session, "nope", &args).err(),
            Some("App has no tool \"nope\". Tools: echo.".into()),
            "unknown tool"
        );
        let (key, params) =
            prepare_agent_tool_call(server, &mut session, "echo", &args).expect("call");
        assert_eq!(key, "tool:echo", "key");
        assert_eq!(
            params,
            json!({"name":"echo","arguments":{"message":"hi"}}),
            "params"
        );
        assert_eq!(session.forms[&key]["message"], "hi", "form");
        assert_eq!(session.detail_tab, McpDetailTab::Playground, "playground");
        let summary = agent_connect_result(server, &session);
        assert_eq!(summary.tools[0].name, "echo", "summary");
        assert_eq!(summary.server, "App", "label");
    }

    #[test]
    fn upsert_agent_server_preserves_selected_server() {
        let mut store = McpServerStore::default();
        let visible = store.prepare_agent_server(
            "proj-shared",
            &AgentMcpServer {
                name: Some("Visible".into()),
                url: Some("https://visible.test/mcp".into()),
                ..AgentMcpServer::default()
            },
        );
        let bg = store.upsert_agent_server(
            "proj-shared",
            &AgentMcpServer {
                name: Some("Background".into()),
                url: Some("https://bg.test/mcp".into()),
                headers: Some(crate::servers::McpPairs(vec![(
                    "Authorization".into(),
                    "Bearer bg-secret".into(),
                )])),
                ..AgentMcpServer::default()
            },
        );
        let project = store.project("proj-shared").expect("shared project");
        assert_eq!(
            project.selected_id.as_deref(),
            Some(visible.id.as_str()),
            "visible thread's selected server must stay unchanged"
        );
        let saved_bg = project
            .servers
            .iter()
            .find(|s| s.id == bg.id)
            .expect("background server saved");
        assert_eq!(saved_bg.name, "Background");
        assert_eq!(saved_bg.headers[0].name, "Authorization");
        assert_eq!(saved_bg.headers[0].value, "Bearer bg-secret");
    }

    #[cfg(unix)]
    #[test]
    fn commit_refuses_read_only_store_file_and_preserves_bytes() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = std::env::temp_dir().join(format!(
            "conn-mcp-ro-test-{}-{}",
            std::process::id(),
            TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("mcp.json");

        let mut store = McpServerStore::default();
        let initial = store.prepare_agent_server(
            "proj-a",
            &AgentMcpServer {
                name: Some("Docs".into()),
                url: Some("https://docs.test/mcp".into()),
                ..AgentMcpServer::default()
            },
        );
        store.write_to_file(&path).expect("initial write");
        let before_bytes = std::fs::read(&path).expect("read before");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444))
            .expect("chmod 0444");

        // Connect/upsert fails and rolls back in-memory state.
        let err = store
            .commit_to_file(&path, "proj-a", |s, key| {
                Ok(s.prepare_agent_server(
                    key,
                    &AgentMcpServer {
                        name: Some("Other".into()),
                        url: Some("https://other.test/mcp".into()),
                        ..AgentMcpServer::default()
                    },
                )
                .id)
            })
            .expect_err("read-only store must refuse upsert");
        assert!(err.contains("could not save servers"), "{err}");
        assert_eq!(std::fs::read(&path).expect("read after"), before_bytes);
        assert_eq!(
            store.project("proj-a").expect("proj").servers.len(),
            1,
            "in-memory store rolled back"
        );

        // Named selection also fails without modifying the read-only file.
        let err = store
            .commit_to_file(&path, "proj-a", |s, key| {
                s.project_mut(key).select(&initial.id);
                Ok(())
            })
            .expect_err("read-only store must refuse selection write");
        assert!(err.contains("could not save servers"), "{err}");
        assert_eq!(
            std::fs::read(&path).expect("read after select"),
            before_bytes
        );

        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn commit_preserves_writable_symlink_and_refuses_dangling_or_readonly_target() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        let dir = std::env::temp_dir().join(format!(
            "conn-mcp-symlink-test-{}-{}",
            std::process::id(),
            TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let target = dir.join("real-mcp.json");
        let link = dir.join("mcp.json");

        let mut store = McpServerStore::default();
        store.prepare_agent_server(
            "proj-a",
            &AgentMcpServer {
                name: Some("Initial".into()),
                url: Some("https://initial.test/mcp".into()),
                ..AgentMcpServer::default()
            },
        );
        store.write_to_file(&target).expect("initial target");
        symlink(&target, &link).expect("symlink");

        // Writable symlink updates target atomically and preserves symlink.
        store
            .commit_to_file(&link, "proj-a", |s, key| {
                Ok(s.prepare_agent_server(
                    key,
                    &AgentMcpServer {
                        name: Some("Updated".into()),
                        url: Some("https://updated.test/mcp".into()),
                        ..AgentMcpServer::default()
                    },
                )
                .id)
            })
            .expect("writable symlink save");
        assert!(
            std::fs::symlink_metadata(&link)
                .expect("lstat")
                .file_type()
                .is_symlink(),
            "mcp.json must remain a symlink"
        );
        let target_text = std::fs::read_to_string(&target).expect("read target");
        assert!(target_text.contains("https://updated.test/mcp"));

        // Read-only symlink target fails without replacing symlink or modifying target.
        let before_ro = std::fs::read(&target).expect("before ro");
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o444))
            .expect("chmod 0444");
        let _ = store
            .commit_to_file(&link, "proj-a", |s, key| {
                Ok(s.prepare_agent_server(
                    key,
                    &AgentMcpServer {
                        name: Some("Blocked".into()),
                        url: Some("https://blocked.test/mcp".into()),
                        ..AgentMcpServer::default()
                    },
                )
                .id)
            })
            .expect_err("read-only symlink target must fail");
        assert!(
            std::fs::symlink_metadata(&link)
                .expect("lstat ro")
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read(&target).expect("after ro"), before_ro);

        // Dangling symlink fails without removing symlink.
        let dangling = dir.join("dangling.json");
        symlink(dir.join("missing.json"), &dangling).expect("dangling symlink");
        let _ = store
            .commit_to_file(&dangling, "proj-a", |s, key| {
                Ok(s.prepare_agent_server(
                    key,
                    &AgentMcpServer {
                        name: Some("Dangling".into()),
                        url: Some("https://dangling.test/mcp".into()),
                        ..AgentMcpServer::default()
                    },
                )
                .id)
            })
            .expect_err("dangling symlink must fail");
        assert!(
            std::fs::symlink_metadata(&dangling)
                .expect("lstat dangling")
                .file_type()
                .is_symlink()
        );

        let _ = std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn load_from_file_refuses_unreadable_malformed_or_dangling_and_preserves_bytes() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        let dir = std::env::temp_dir().join(format!(
            "conn-mcp-load-test-{}-{}",
            std::process::id(),
            TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");

        // Absent file returns an empty store.
        let missing = dir.join("absent.json");
        assert_eq!(
            McpServerStore::load_from_file(&missing).expect("absent"),
            McpServerStore::default()
        );

        // Write-only (0200) file fails without modifying bytes.
        let wo = dir.join("write-only.json");
        std::fs::write(&wo, b"{\"byProjectKey\":{}}").expect("write wo");
        std::fs::set_permissions(&wo, std::fs::Permissions::from_mode(0o200)).expect("chmod 0200");
        let err = McpServerStore::load_from_file(&wo).expect_err("0200 must fail");
        assert!(err.contains("could not read servers"), "{err}");
        std::fs::set_permissions(&wo, std::fs::Permissions::from_mode(0o600)).expect("chmod 0600");
        assert_eq!(
            std::fs::read(&wo).expect("read wo"),
            b"{\"byProjectKey\":{}}"
        );

        // Malformed JSON fails without modifying bytes.
        let bad = dir.join("malformed.json");
        std::fs::write(&bad, b"{not json").expect("write bad");
        let err = McpServerStore::load_from_file(&bad).expect_err("malformed must fail");
        assert!(err.contains("could not read servers"), "{err}");
        assert_eq!(std::fs::read(&bad).expect("read bad"), b"{not json");

        // Symlink to malformed JSON fails and preserves symlink + target.
        let bad_link = dir.join("bad-link.json");
        symlink(&bad, &bad_link).expect("symlink bad");
        let err = McpServerStore::load_from_file(&bad_link).expect_err("bad symlink must fail");
        assert!(err.contains("could not read servers"), "{err}");
        assert!(
            std::fs::symlink_metadata(&bad_link)
                .expect("lstat")
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read(&bad).expect("read bad after"), b"{not json");

        // Dangling symlink fails.
        let dangling = dir.join("dangling.json");
        symlink(dir.join("nowhere.json"), &dangling).expect("dangling");
        let err = McpServerStore::load_from_file(&dangling).expect_err("dangling must fail");
        assert!(err.contains("could not read servers"), "{err}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn claim_legacy_project_moves_unambiguous_linked_row_and_prevents_ownership_transfer() {
        let mut store = McpServerStore::default();
        // 0. An unproven raw entry (e.g. primary's row when primary is absent) is NEVER claimed.
        let primary_row = store.prepare_agent_server(
            "proj-primary",
            &AgentMcpServer {
                name: Some("PrimaryDocs".into()),
                url: Some("https://primary-only.test/mcp".into()),
                ..AgentMcpServer::default()
            },
        );
        assert!(
            !store.claim_legacy_project("env-a", "proj-primary", "env-a:proj-primary"),
            "unproven raw entry must never be claimed by a linked environment"
        );
        assert_eq!(
            store
                .project("proj-primary")
                .expect("primary preserved")
                .selected_id
                .as_deref(),
            Some(primary_row.id.as_str())
        );

        // 1. Linked A originally saved under raw `proj-1` with durable `owner_environment`.
        let a_row = store.prepare_agent_server(
            "proj-1",
            &AgentMcpServer {
                name: Some("Docs".into()),
                url: Some("https://a.test/mcp".into()),
                headers: Some(crate::servers::McpPairs(vec![(
                    "Authorization".into(),
                    "Bearer a-secret".into(),
                )])),
                ..AgentMcpServer::default()
            },
        );
        store.project_mut("proj-1").owner_environment = Some("env-a".to_owned());
        // Another linked env cannot claim env-a's entry.
        assert!(!store.claim_legacy_project("env-b", "proj-1", "env-b:proj-1"));
        // 2. Linked A claims raw `proj-1` into permanent `env-a:proj-1`.
        assert!(store.claim_legacy_project("env-a", "proj-1", "env-a:proj-1"));
        assert!(store.project("proj-1").is_none(), "raw duplicate removed");
        let a_claimed = store.project("env-a:proj-1").expect("a scoped");
        assert_eq!(a_claimed.selected_id.as_deref(), Some(a_row.id.as_str()));
        assert_eq!(a_claimed.servers[0].headers[0].value, "Bearer a-secret");

        // 3. Primary later acquires `proj-1` and adds same-label `Docs` with different URL:
        //    primary sees nothing of A's row and inherits none of A's secret header.
        let p_row = store.prepare_agent_server(
            "proj-1",
            &AgentMcpServer {
                name: Some("Docs".into()),
                url: Some("https://primary.test/mcp".into()),
                ..AgentMcpServer::default()
            },
        );
        assert_ne!(p_row.id, a_row.id);
        assert!(p_row.headers.is_empty(), "primary never inherits A secret");
        assert_eq!(
            store
                .project("env-a:proj-1")
                .expect("a intact")
                .selected_id
                .as_deref(),
            Some(a_row.id.as_str())
        );

        // 4. Linked B joins with `proj-1` (`env-b:proj-1`); B never inherits A's row even if A
        //    disconnects, and A's row remains at `env-a:proj-1`.
        let b_row = store.prepare_agent_server(
            "env-b:proj-1",
            &AgentMcpServer {
                name: Some("Docs".into()),
                url: Some("https://b.test/mcp".into()),
                ..AgentMcpServer::default()
            },
        );
        assert_ne!(b_row.id, a_row.id);
        assert_eq!(
            store
                .project("env-b:proj-1")
                .expect("b intact")
                .selected_id
                .as_deref(),
            Some(b_row.id.as_str())
        );
        assert_eq!(
            store
                .project("env-a:proj-1")
                .expect("a still intact")
                .selected_id
                .as_deref(),
            Some(a_row.id.as_str())
        );
    }

    #[test]
    fn assign_legacy_project_explicitly_moves_unproven_raw_rows_with_conflict_guard() {
        let mut store = McpServerStore::default();
        let legacy = store.prepare_agent_server(
            "proj-legacy",
            &AgentMcpServer {
                name: Some("Docs".into()),
                url: Some("https://legacy.test/mcp".into()),
                headers: Some(crate::servers::McpPairs(vec![(
                    "Authorization".into(),
                    "Bearer legacy-secret".into(),
                )])),
                ..AgentMcpServer::default()
            },
        );
        // Neither primary nor linked scoped key sees the raw entry before explicit assignment.
        assert!(store.project("env-primary:proj-legacy").is_none());
        assert!(store.project("env-linked:proj-legacy").is_none());
        assert_eq!(
            store.unclaimed_legacy_project("env-linked", "proj-legacy", "env-linked:proj-legacy"),
            Some(1)
        );
        // Explicit human assignment moves it to env-linked:proj-legacy, preserving ID & secret.
        assert!(
            store
                .assign_legacy_project("env-linked", "proj-legacy", "env-linked:proj-legacy")
                .expect("assign")
        );
        assert!(store.project("proj-legacy").is_none());
        assert!(store.project("env-primary:proj-legacy").is_none());
        let assigned = store
            .project("env-linked:proj-legacy")
            .expect("assigned entry");
        assert_eq!(assigned.selected_id.as_deref(), Some(legacy.id.as_str()));
        assert_eq!(assigned.servers[0].headers[0].value, "Bearer legacy-secret");

        // Conflict guard: refuses if destination already has servers.
        store.prepare_agent_server(
            "proj-legacy",
            &AgentMcpServer {
                name: Some("Other".into()),
                url: Some("https://other.test/mcp".into()),
                ..AgentMcpServer::default()
            },
        );
        assert!(
            store
                .assign_legacy_project("env-linked", "proj-legacy", "env-linked:proj-legacy")
                .is_err()
        );

        // Marked-owner guard: an entry marked for env-a cannot be assigned to env-b.
        store.project_mut("proj-legacy").owner_environment = Some("env-a".to_owned());
        assert_eq!(
            store.unclaimed_legacy_project("env-b", "proj-legacy", "env-b:proj-legacy"),
            None
        );
        assert!(
            store
                .assign_legacy_project("env-b", "proj-legacy", "env-b:proj-legacy")
                .is_err()
        );
    }

    #[test]
    fn transact_file_preserves_same_project_external_peer_edits() {
        let dir = std::env::temp_dir().join(format!(
            "conn-mcp-transact-test-{}-{}",
            std::process::id(),
            TMP_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("mcp.json");

        // Initial row A saved in project.
        let (_, a) = McpServerStore::transact_file(&path, "env-a:proj-1", |s, key| {
            Ok(s.prepare_agent_server(
                key,
                &AgentMcpServer {
                    name: Some("Alpha".into()),
                    url: Some("https://alpha.test/mcp".into()),
                    ..AgentMcpServer::default()
                },
            ))
        })
        .expect("save alpha");

        // External writer adds peer row B in the SAME project.
        let (_, b) = McpServerStore::transact_file(&path, "env-a:proj-1", |s, key| {
            Ok(s.upsert_agent_server(
                key,
                &AgentMcpServer {
                    name: Some("Beta".into()),
                    url: Some("https://beta.test/mcp".into()),
                    headers: Some(crate::servers::McpPairs(vec![(
                        "X-Peer".into(),
                        "keep-me".into(),
                    )])),
                    ..AgentMcpServer::default()
                },
            ))
        })
        .expect("external add beta");

        // Native editor edits ONLY row A via transact_file: peer row B and its header survive!
        let (after, ()) = McpServerStore::transact_file(&path, "env-a:proj-1", |s, key| {
            s.project_mut(key).change(&a.id, |draft| {
                draft.url = "https://alpha-v2.test/mcp".into();
            });
            Ok(())
        })
        .expect("edit alpha");
        let proj = after.project("env-a:proj-1").expect("project");
        assert_eq!(proj.servers.len(), 2, "external peer row B preserved");
        let saved_b = proj
            .servers
            .iter()
            .find(|s| s.id == b.id)
            .expect("beta present");
        assert_eq!(saved_b.headers[0].value, "keep-me");
        let saved_a = proj
            .servers
            .iter()
            .find(|s| s.id == a.id)
            .expect("alpha present");
        assert_eq!(saved_a.url, "https://alpha-v2.test/mcp");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
