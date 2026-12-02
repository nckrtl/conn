//! The MCP surface (Conn `apps/web/src/mcp/McpPanel.tsx`, `McpCatalogViews.tsx`):
//! connect to stdio, Streamable HTTP, or legacy SSE MCP servers natively via
//! `conn_mcp_client::McpSessions`, browse and call tools, read resources/templates,
//! get prompts, inspect JSON-RPC traffic, and edit per-project saved servers.

mod catalog;
mod helpers;
mod log;
mod overview;
mod server;
mod widgets;

/// Whether agent server preparation updates the project's selected server or leaves it alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentSelectionPolicy {
    /// Update the project's selected server (foreground thread in view).
    Select,
    /// Leave the project's selected server untouched (background thread; visible thread keeps its
    /// picker).
    Preserve,
}

use conn_ui::a11y::ConnA11yExt as _;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use conn_mcp_client::servers::{
    McpServerDraft, McpServerFingerprint, McpTransport, effective_server_fingerprint,
    mcp_server_label, new_mcp_server, to_desktop_mcp_server,
};
use conn_mcp_client::store::{McpListKind, McpServerStore, McpSession, McpStatus, mcp_session_key};
use conn_mcp_client::{
    McpConnectRequest, McpConnectResponse, McpEvent, McpMethod, McpRequest, McpResponse,
    McpSessions,
};
use conn_theme::Tokens;
use gpui_kit::TestSupportExt as _;
use gpui_kit::component::input::{Input, InputEvent, InputState, TextareaState};
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, Context, Entity, Focusable, IntoElement, KeyDownEvent, MouseButton, ParentElement,
    Render, RenderImage, ScrollHandle, SharedString, Styled, Subscription, Task, Window, div, px,
};
use serde_json::{Value, json};

use self::catalog::filter_placeholder;
use self::helpers::{
    PanelTab, duplicate_server, load_project_mcp_json, resolve_active_tab, transport_description,
    visible_tabs,
};
use self::widgets::{McpMenuEntry, McpMenuRow, dropdown_menu};
use conn_ui::chrome::{
    self, CONTROL_HEIGHT_PX, ConnTooltipExt as _, ICON_BUTTON_GLYPH_PX, ROW_PAD_START_PX,
    SectionTab, UI_LINE_HEIGHT_PX, UI_TEXT_PX, XS_LINE_HEIGHT_PX, XS_TEXT_PX,
};
use conn_ui::color::to_hsla;
use conn_ui::icons::superhero_icon;
use conn_ui::theme::MONO_FONT;

const COMMAND_PLACEHOLDER: &str = "npx -y @modelcontextprotocol/server-everything";
const URL_PLACEHOLDER: &str = "https://app.test/mcp";

/// Which popup menu is currently open inside the MCP panel.
#[derive(Clone, Debug, PartialEq, Eq)]
enum OpenMenu {
    Servers,
    Transport,
    EnumField {
        call_key: String,
        field_name: String,
    },
}

/// Active tab inside a `ResultView` (`Result` vs `JSON`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ResultTab {
    #[default]
    Content,
    Json,
}

/// Per-call result view UI state.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ResultViewState {
    pub(crate) tab: ResultTab,
    pub(crate) raw: bool,
}

/// Key for a cached Playground form field input entity.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct FieldInputKey {
    pub(crate) session_key: String,
    pub(crate) call_key: String,
    pub(crate) field_name: String,
}

/// One 32px control plus two 8px insets and the bottom divider.
const TAB_HEIGHT_PX: f32 = 49.0;

/// The MCP panel entity.
pub struct McpPanel {
    tokens: Tokens,
    compact: bool,
    project_key: Option<String>,
    workspace_root: Option<String>,
    store: McpServerStore,
    store_revision: u64,
    /// Servers parsed from the project's `.mcp.json`.
    project_mcp_json: Vec<McpServerDraft>,
    /// Live native MCP session manager; all sessions disconnect on drop.
    mcp: McpSessions,
    /// Per-session panel state, keyed by [`mcp_session_key`].
    sessions: HashMap<String, McpSession>,
    /// Non-reversible fingerprint of the committed transport configuration used to open each
    /// live session: `session_key -> (project_key, server_id, McpServerFingerprint)`.
    live_servers: HashMap<String, (String, String, McpServerFingerprint)>,
    /// Monotonic counter and active attempt serial per session key so stale connect callbacks
    /// never clobber a newer connection's session state or fingerprint.
    connect_serial: u64,
    active_connect_serials: HashMap<String, u64>,
    /// Last known workspace root per project key so background-project retirement uses that
    /// project's own root rather than the currently visible project's root.
    project_roots: HashMap<String, Option<String>>,
    store_error: Option<String>,
    tab: PanelTab,
    menu: Option<OpenMenu>,

    // Toolbar & Server tab inputs.
    command_input: Entity<InputState>,
    url_input: Entity<InputState>,
    name_input: Entity<InputState>,
    cwd_input: Entity<InputState>,
    /// The `(project_key, server_id)` whose values the toolbar/Server inputs currently hold.
    synced_target: Option<(String, String)>,
    /// Last committed `(command_line, url, name, cwd)` synchronized into the scalar inputs.
    synced_scalars: Option<(String, String, String, String)>,
    /// Forces a full resync of scalar inputs on the next render (e.g. after a save refusal).
    force_resync_inputs: bool,
    /// Suppresses recursive `InputEvent::Change` callbacks while programmatically setting values.
    syncing_inputs: bool,

    // Server tab env/header key-value row inputs, keyed by `McpRow::id`.
    row_inputs: HashMap<String, (Entity<InputState>, Entity<InputState>)>,
    row_subscriptions: HashMap<String, Vec<Subscription>>,
    /// Field fingerprints and row kind for each retained pair of inputs.
    synced_rows: HashMap<String, (u128, u128, bool)>,

    // Catalog filter inputs (one per catalog tab so filter text survives tab switches).
    tools_filter_input: Entity<InputState>,
    resources_filter_input: Entity<InputState>,
    prompts_filter_input: Entity<InputState>,

    // Per-session selection for Resources and Prompts (Tools uses `McpSession::selected_tool`).
    selected_resource: HashMap<String, String>,
    selected_prompt: HashMap<String, String>,

    // Playground form inputs & result pane state.
    field_text_inputs: HashMap<FieldInputKey, Entity<InputState>>,
    field_json_inputs: HashMap<FieldInputKey, Entity<TextareaState>>,
    field_subscriptions: HashMap<FieldInputKey, Subscription>,
    result_views: HashMap<(String, String), ResultViewState>,
    /// `(call_key, nonce)` while showing the brief "Copied" checkmark.
    copied_result: Option<(String, u64)>,
    copied_nonce: u64,
    /// Decoded base64 result images cached by content hash, scaled to what the result pane
    /// shows ([`catalog::fit_result_image`]).
    image_cache: HashMap<u64, Option<Arc<RenderImage>>>,
    /// Images the cache let go during a render. The next render frees their window textures,
    /// after the frame that last painted them.
    retired_images: Vec<Arc<RenderImage>>,

    // Log tab state.
    expanded_log_ids: HashSet<u64>,
    log_scroll: ScrollHandle,

    /// Explicit in-memory unsaved draft `(project_key, draft)` for an empty project; preserves
    /// a stable ID and visible validation errors across unrelated disk reloads, and ensures an
    /// externally deleted saved row is never mistaken for an unsaved draft.
    unsaved_draft: Option<(String, McpServerDraft)>,
    /// Last persistence or store-read refusal surfaced inline in the native panel.
    /// Set when an edit targets an externally removed server; blocks further keystrokes in the
    /// same continuing edit gesture from mutating the newly selected peer or draft until the user
    /// blurs focus, switches project, or makes a deliberate menu selection.
    stale_edit_locked: Option<StaleEditSource>,

    _subscriptions: Vec<Subscription>,
    _event_task: Task<()>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StaleEditSource {
    Command,
    Url,
    Name,
    Cwd,
    Row { row_id: String, is_name: bool },
    Other,
}

impl std::fmt::Debug for McpPanel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpPanel")
            .field("project_key", &self.project_key)
            .field("workspace_root", &self.workspace_root)
            .field("tab", &self.tab)
            .field("synced_target", &self.synced_target)
            .finish_non_exhaustive()
    }
}

impl Drop for McpPanel {
    fn drop(&mut self) {
        if !self.mcp.has_sessions() {
            return;
        }
        let mcp = self.mcp.clone();
        conn_ui::RT.spawn(async move {
            mcp.disconnect_all().await;
        });
    }
}

#[cfg(any(test, feature = "test-support"))]
std::thread_local! {
    static TEST_STORE_PATH: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

/// Restores the previous saved-server store path when dropped.
#[cfg(any(test, feature = "test-support"))]
#[derive(Debug)]
pub struct TestStorePathGuard(Option<PathBuf>);

#[cfg(any(test, feature = "test-support"))]
impl Drop for TestStorePathGuard {
    fn drop(&mut self) {
        let previous = self.0.take();
        TEST_STORE_PATH.with(|slot| *slot.borrow_mut() = previous);
    }
}

/// Points this thread's MCP panels at `path` for their saved servers.
#[cfg(any(test, feature = "test-support"))]
pub fn set_test_store_path(path: PathBuf) -> TestStorePathGuard {
    TestStorePathGuard(TEST_STORE_PATH.with(|slot| slot.borrow_mut().replace(path)))
}

pub fn store_path() -> Option<PathBuf> {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(path) = TEST_STORE_PATH.with(|slot| slot.borrow().clone()) {
        return Some(path);
    }
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join("Library/Application Support/conn-gpui/mcp.json"))
}

/// The saved servers as the native panel stored them, read fresh. The web MCP panel's bridge
/// reads these so both panels share one store and its Vault references.
pub fn load_saved_servers() -> McpServerStore {
    load_store()
}

fn agent_mcp_server(
    spec: conn_contract::AgentPanelMcpServer,
) -> conn_mcp_client::servers::AgentMcpServer {
    use conn_mcp_client::servers::{McpPairs, McpTransport};
    conn_mcp_client::servers::AgentMcpServer {
        name: spec.name,
        url: spec.url,
        transport: spec.transport.map(|t| match t {
            conn_contract::AgentPanelMcpServerTransport::Http => McpTransport::Http,
            conn_contract::AgentPanelMcpServerTransport::Sse => McpTransport::Sse,
        }),
        command: spec.command,
        headers: spec.headers.map(|m| McpPairs(m.into_iter().collect())),
        env: spec.env.map(|m| McpPairs(m.into_iter().collect())),
    }
}

fn load_store() -> McpServerStore {
    store_path()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|json| serde_json::from_str::<McpServerStore>(&json).ok())
        .unwrap_or_default()
}

/// Verifies that `mcp.json` is either absent (`NotFound`) or readable valid JSON, without
/// mutating it. Used by default packaged calls so malformed or `0200` stores refuse dispatch
/// instead of silently falling back to an empty store.
pub fn verify_store_readable() -> Result<(), String> {
    let path = store_path()
        .ok_or("Conn could not read servers: no home folder, so it did not run this.")?;
    McpServerStore::load_from_file(&path)
        .map(|_| ())
        .map_err(|error| format!("Conn {error}, so it did not run this."))
}

/// Returns the number of saved servers in an unassigned legacy raw-key entry (`raw_key`) when
/// `scoped_key` has no saved servers yet. Used by trusted local host chrome to offer explicit
/// human recovery without exposing credentials.
pub fn unclaimed_legacy_server_count(env: &str, raw_key: &str, scoped_key: &str) -> Option<usize> {
    let path = store_path()?;
    let store = McpServerStore::load_from_file(&path).ok()?;
    store.unclaimed_legacy_project(env, raw_key, scoped_key)
}

/// Explicitly assigns (moves) an unassigned legacy raw-key entry (`raw_key`) to `scoped_key` on
/// disk after local human confirmation, preserving IDs, selection, headers, and env.
pub fn assign_legacy_project_on_disk(
    env: &str,
    raw_key: &str,
    scoped_key: &str,
) -> Result<bool, String> {
    let path = store_path()
        .ok_or("Conn could not save servers: no home folder, so it did not run this.")?;
    let (_, moved) = McpServerStore::transact_file(&path, scoped_key, |store, key| {
        store.assign_legacy_project(env, raw_key, key)
    })
    .map_err(|error| {
        if error.starts_with("could not ") {
            format!("Conn {error}, so it did not run this.")
        } else {
            error
        }
    })?;
    Ok(moved)
}

/// Atomically migrates an unambiguous pre-existing native raw-key entry (`raw_key`) to its
/// permanent environment-scoped key (`scoped_key`) on disk, removing the raw duplicate so a
/// newly arriving primary or second linked environment can never inherit it.
pub fn claim_legacy_project_on_disk(
    env: &str,
    raw_key: &str,
    scoped_key: &str,
) -> Result<bool, String> {
    if raw_key == scoped_key {
        return Ok(false);
    }
    let path = store_path()
        .ok_or("Conn could not save servers: no home folder, so it did not run this.")?;
    let (_, moved) = McpServerStore::transact_file(&path, scoped_key, |store, key| {
        Ok(store.claim_legacy_project(env, raw_key, key))
    })
    .map_err(|error| format!("Conn {error}, so it did not run this."))?;
    Ok(moved)
}

/// Prepares (upserts or selects) an agent's MCP server directly in `mcp.json` for `project_key`
/// without mounting the native `McpPanel` or creating a blank server row for another project.
pub fn prepare_agent_server_on_disk(
    project_key: &str,
    selection: AgentSelectionPolicy,
    spec: conn_contract::AgentPanelMcpServer,
) -> Result<String, String> {
    let path = store_path()
        .ok_or("Conn could not save servers: no home folder, so it did not run this.")?;
    let spec = agent_mcp_server(spec);
    let (_, id) = McpServerStore::transact_file(&path, project_key, |store, key| {
        let draft = match selection {
            AgentSelectionPolicy::Select => store.prepare_agent_server(key, &spec),
            AgentSelectionPolicy::Preserve => store.upsert_agent_server(key, &spec),
        };
        Ok(draft.id)
    })
    .map_err(|error| {
        if error.starts_with("could not ") {
            format!("Conn {error}, so it did not run this.")
        } else {
            error
        }
    })?;
    Ok(id)
}

/// Resolves (and optionally selects) an agent's named MCP server directly in `mcp.json` for
/// `project_key` without mounting the native `McpPanel` or creating a blank server row for
/// another project.
pub fn prepare_agent_call_server_on_disk(
    project_key: &str,
    selection: AgentSelectionPolicy,
    server: Option<&str>,
) -> Result<String, String> {
    let path = store_path()
        .ok_or("Conn could not save servers: no home folder, so it did not run this.")?;
    if selection == AgentSelectionPolicy::Preserve {
        let store = McpServerStore::load_from_file(&path)
            .map_err(|error| format!("Conn {error}, so it did not run this."))?;
        return conn_mcp_client::store::agent_call_server(store.project(project_key), server)
            .map(|draft| draft.id.clone());
    }
    let (_, id) = McpServerStore::transact_file(&path, project_key, |store, key| {
        let id = conn_mcp_client::store::agent_call_server(store.project(key), server)?
            .id
            .clone();
        store.project_mut(key).select(&id);
        Ok(id)
    })
    .map_err(|error| {
        if error.starts_with("could not ") {
            format!("Conn {error}, so it did not run this.")
        } else {
            error
        }
    })?;
    Ok(id)
}

impl McpPanel {
    fn body_inset(&self) -> f32 {
        if self.compact { 10.0 } else { ROW_PAD_START_PX }
    }

    fn tabs(&self, id: &'static str, label: &'static str, row: gpui_kit::Div) -> AnyElement {
        row.id(id)
            .a11y_group(format!("panel.{id}"), label)
            .h(px(TAB_HEIGHT_PX))
            .gap(px(if self.compact { 12.0 } else { 16.0 }))
            .px(px(self.body_inset()))
            .whitespace_nowrap()
            .overflow_x_scroll()
            .test_support()
            .into_any_element()
    }

    pub fn new(tokens: Tokens, window: &mut Window, cx: &mut Context<'_, Self>) -> Self {
        let (mcp, mut events) = McpSessions::new();
        // A closed panel frees the result images it decoded.
        cx.on_release(|this: &mut Self, cx| {
            this.retire_cached_images();
            this.free_retired_images(cx);
        })
        .detach();

        let event_task = cx.spawn(async move |this, cx| {
            // A Tokio receiver is awaitable from any executor, so no Tokio task has to forward
            // events: one that did would wake this task from the `conn-client` thread.
            while let Some(event) = events.recv().await {
                let updated = this.update(cx, |panel, cx| {
                    panel.handle_event(&event, cx);
                });
                if updated.is_err() {
                    break;
                }
            }
        });

        let command_input =
            cx.new(|cx| InputState::new(window, cx).placeholder(COMMAND_PLACEHOLDER));
        let url_input = cx.new(|cx| InputState::new(window, cx).placeholder(URL_PLACEHOLDER));
        let name_input = cx.new(|cx| InputState::new(window, cx).placeholder("New server"));
        let cwd_input = cx.new(|cx| InputState::new(window, cx));
        let tools_filter_input =
            cx.new(|cx| InputState::new(window, cx).placeholder(filter_placeholder("tools")));
        let resources_filter_input =
            cx.new(|cx| InputState::new(window, cx).placeholder(filter_placeholder("resources")));
        let prompts_filter_input =
            cx.new(|cx| InputState::new(window, cx).placeholder(filter_placeholder("prompts")));

        let cmd_sub = cx.subscribe(
            &command_input,
            |this, input, event: &InputEvent, cx| match event {
                InputEvent::Change if !this.syncing_inputs => {
                    let cmd = input.read(cx).value().to_string();
                    this.edit_selected_server_with(StaleEditSource::Command, cx, |s| {
                        s.command_line = cmd
                    });
                }
                InputEvent::PressEnter { .. } => this.toggle_connection(cx),
                InputEvent::Blur | InputEvent::Focus => this.stale_edit_locked = None,
                _ => {}
            },
        );
        let url_sub = cx.subscribe(
            &url_input,
            |this, input, event: &InputEvent, cx| match event {
                InputEvent::Change if !this.syncing_inputs => {
                    let url = input.read(cx).value().to_string();
                    this.edit_selected_server_with(StaleEditSource::Url, cx, |s| s.url = url);
                }
                InputEvent::PressEnter { .. } => this.toggle_connection(cx),
                InputEvent::Blur | InputEvent::Focus => this.stale_edit_locked = None,
                _ => {}
            },
        );
        let name_sub = cx.subscribe(
            &name_input,
            |this, input, event: &InputEvent, cx| match event {
                InputEvent::Change if !this.syncing_inputs => {
                    let name = input.read(cx).value().to_string();
                    this.edit_selected_server_with(StaleEditSource::Name, cx, |s| s.name = name);
                }
                InputEvent::Blur | InputEvent::Focus => this.stale_edit_locked = None,
                _ => {}
            },
        );
        let cwd_sub = cx.subscribe(
            &cwd_input,
            |this, input, event: &InputEvent, cx| match event {
                InputEvent::Change if !this.syncing_inputs => {
                    let cwd = input.read(cx).value().to_string();
                    this.edit_selected_server_with(StaleEditSource::Cwd, cx, |s| s.cwd = cwd);
                }
                InputEvent::Blur | InputEvent::Focus => this.stale_edit_locked = None,
                _ => {}
            },
        );
        let tf_sub = cx.subscribe(&tools_filter_input, |_, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        });
        let rf_sub = cx.subscribe(&resources_filter_input, |_, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        });
        let pf_sub = cx.subscribe(&prompts_filter_input, |_, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        });

        let mut focus_subs = Vec::with_capacity(8);
        for input in [&command_input, &url_input, &name_input, &cwd_input] {
            let handle = input.read(cx).focus_handle(cx);
            focus_subs.push(cx.on_blur(&handle, window, |this, _, _| {
                this.stale_edit_locked = None;
            }));
            focus_subs.push(cx.on_focus(&handle, window, |this, _, _| {
                this.stale_edit_locked = None;
            }));
        }
        let mut subscriptions = vec![cmd_sub, url_sub, name_sub, cwd_sub, tf_sub, rf_sub, pf_sub];
        subscriptions.extend(focus_subs);

        Self {
            tokens,
            compact: false,
            project_key: None,
            workspace_root: None,
            store: load_store(),
            store_revision: McpServerStore::file_revision(),
            project_mcp_json: Vec::new(),
            mcp,
            sessions: HashMap::new(),
            live_servers: HashMap::new(),
            connect_serial: 0,
            active_connect_serials: HashMap::new(),
            project_roots: HashMap::new(),
            store_error: None,
            tab: PanelTab::Tools,
            menu: None,
            command_input,
            url_input,
            name_input,
            cwd_input,
            synced_target: None,
            synced_scalars: None,
            force_resync_inputs: false,
            syncing_inputs: false,
            row_inputs: HashMap::new(),
            row_subscriptions: HashMap::new(),
            synced_rows: HashMap::new(),
            tools_filter_input,
            resources_filter_input,
            prompts_filter_input,
            selected_resource: HashMap::new(),
            selected_prompt: HashMap::new(),
            field_text_inputs: HashMap::new(),
            field_json_inputs: HashMap::new(),
            field_subscriptions: HashMap::new(),
            result_views: HashMap::new(),
            copied_result: None,
            copied_nonce: 0,
            image_cache: HashMap::new(),
            retired_images: Vec::new(),
            expanded_log_ids: HashSet::new(),
            log_scroll: ScrollHandle::new(),
            unsaved_draft: None,
            stale_edit_locked: None,
            _subscriptions: subscriptions,
            _event_task: event_task,
        }
    }

    pub fn set_tokens(&mut self, tokens: Tokens, cx: &mut Context<'_, Self>) {
        self.tokens = tokens;
        cx.notify();
    }

    /// The selected thread's project (Conn keys panel state by project) and its folder.
    pub fn set_project(
        &mut self,
        project_key: Option<String>,
        workspace_root: Option<String>,
        cx: &mut Context<'_, Self>,
    ) {
        if let Some(key) = &project_key {
            self.project_roots
                .insert(key.clone(), workspace_root.clone());
        }
        if self.project_key == project_key && self.workspace_root == workspace_root {
            return;
        }
        self.project_key = project_key;
        self.workspace_root = workspace_root;
        self.project_mcp_json = load_project_mcp_json(self.workspace_root.as_deref());
        self.store_error = None;
        self.stale_edit_locked = None;
        if let Some(path) = store_path()
            && let Ok(disk_store) = McpServerStore::load_from_file(&path)
        {
            self.retire_stale_sessions(&disk_store, cx);
            self.store = disk_store;
        }
        if let Some(key) = self.project_key.clone() {
            self.ensure_project_server(&key);
        }
        self.synced_target = None;
        self.synced_scalars = None;
        self.synced_rows.clear();
        self.menu = None;
        cx.notify();
    }

    fn ensure_project_server(&mut self, project_key: &str) {
        let project = self.store.project_mut(project_key);
        if project.servers.is_empty() {
            // Keep an unsaved blank draft in memory for the editor with a stable ID across
            // unrelated reloads; never write `mcp.json` on idle navigation.
            let draft = match &self.unsaved_draft {
                Some((key, existing)) if key == project_key => existing.clone(),
                _ => {
                    let fresh = new_mcp_server(None);
                    self.unsaved_draft = Some((project_key.to_owned(), fresh.clone()));
                    fresh
                }
            };
            project.add(draft);
        } else {
            if self
                .unsaved_draft
                .as_ref()
                .is_some_and(|(key, _)| key == project_key)
            {
                self.unsaved_draft = None;
            }
            if project.selected().is_none()
                && let Some(first_id) = project.servers.first().map(|s| s.id.clone())
            {
                project.select(&first_id);
            }
        }
    }

    /// Refreshes the mounted panel's in-memory store from disk after a validated on-disk change,
    /// preserving an empty foreground project's unsaved in-memory editor draft off disk.
    pub fn reload_store_from_disk(&mut self, cx: &mut Context<'_, Self>) {
        if let Some(path) = store_path()
            && let Ok(store) = McpServerStore::load_from_file(&path)
        {
            self.retire_stale_sessions(&store, cx);
            self.store = store;
            if let Some(key) = self.project_key.clone() {
                self.ensure_project_server(&key);
            }
            cx.notify();
        }
    }

    /// Applies an agent's change to the saved servers on disk (reading fresh first so external
    /// edits are preserved and unreadable/malformed files are refused) and resynchronizes the
    /// mounted panel's cache only after the commit succeeds.
    fn retire_stale_sessions(
        &mut self,
        committed_store: &McpServerStore,
        cx: &mut Context<'_, Self>,
    ) {
        let mut retired_sessions = Vec::new();
        for (sk, (project_key, server_id, live_fingerprint)) in &self.live_servers {
            let committed_draft = committed_store
                .project(project_key)
                .and_then(|p| p.servers.iter().find(|s| s.id == *server_id));
            let project_root = self
                .project_roots
                .get(project_key)
                .and_then(Option::as_deref)
                .or_else(|| {
                    (self.project_key.as_deref() == Some(project_key.as_str()))
                        .then_some(self.workspace_root.as_deref())
                        .flatten()
                });
            let changed = match committed_draft {
                None => true,
                Some(draft) => match to_desktop_mcp_server(draft, project_root) {
                    Ok(committed_server) => {
                        *live_fingerprint != effective_server_fingerprint(&committed_server)
                    }
                    Err(_) => true,
                },
            };
            if changed {
                retired_sessions.push(sk.clone());
            }
        }
        for sk in retired_sessions {
            self.disconnect_session(sk.clone(), cx);
            self.sessions.remove(&sk);
        }
    }

    fn commit_agent_change<T>(
        &mut self,
        project_key: Option<&str>,
        selection: AgentSelectionPolicy,
        cx: &mut Context<'_, Self>,
        change: impl FnOnce(&mut McpServerStore, &str) -> Result<T, String>,
    ) -> Result<T, String> {
        let project_key = project_key
            .map(str::to_owned)
            .or_else(|| self.project_key.clone())
            .unwrap_or_else(|| "default".to_owned());
        let path = store_path()
            .ok_or("Conn could not save servers: no home folder, so it did not run this.")?;
        let (store, value) =
            McpServerStore::transact_file(&path, &project_key, change).map_err(|error| {
                if error.starts_with("could not ") {
                    format!("Conn {error}, so it did not run this.")
                } else {
                    error
                }
            })?;
        self.retire_stale_sessions(&store, cx);
        self.store = store;
        self.store_error = None;
        if selection == AgentSelectionPolicy::Select {
            self.synced_target = None;
            self.synced_scalars = None;
            self.synced_rows.clear();
        }
        cx.notify();
        Ok(value)
    }

    fn apply_ui_store_result(&mut self, result: Result<(), String>, cx: &mut Context<'_, Self>) {
        match result {
            Ok(()) => {
                self.store_error = None;
            }
            Err(error) => {
                self.store_error = Some(error);
                if let Some(path) = store_path()
                    && let Ok(disk) = McpServerStore::load_from_file(&path)
                {
                    self.retire_stale_sessions(&disk, cx);
                    self.store = disk;
                    if let Some(key) = self.project_key.clone() {
                        self.ensure_project_server(&key);
                    }
                }
                self.force_resync_inputs = true;
                self.synced_rows.clear();
            }
        }
        cx.notify();
    }

    fn selected_server(&self) -> Option<&McpServerDraft> {
        let key = self.project_key.as_deref()?;
        let project = self.store.project(key)?;
        project.selected().or_else(|| project.servers.first())
    }

    fn current_session_key(&self) -> Option<String> {
        let project_key = self.project_key.as_deref()?;
        let server = self.selected_server()?;
        Some(mcp_session_key(project_key, &server.id))
    }

    pub(crate) fn edit_selected_server(
        &mut self,
        cx: &mut Context<'_, Self>,
        edit: impl FnOnce(&mut McpServerDraft),
    ) {
        self.edit_selected_server_with(StaleEditSource::Other, cx, edit);
    }

    pub(crate) fn edit_selected_server_with(
        &mut self,
        source: StaleEditSource,
        cx: &mut Context<'_, Self>,
        edit: impl FnOnce(&mut McpServerDraft),
    ) {
        if let Some(locked) = &self.stale_edit_locked {
            if *locked == source {
                return;
            }
            self.stale_edit_locked = None;
        }
        let (Some(project_key), Some(server_id)) = (
            self.project_key.clone(),
            self.selected_server().map(|s| s.id.clone()),
        ) else {
            return;
        };
        let explicit_draft = self
            .unsaved_draft
            .as_ref()
            .filter(|(k, d)| k == &project_key && d.id == server_id)
            .map(|(_, d)| d.clone());
        let result = self.commit_agent_change(
            Some(&project_key),
            AgentSelectionPolicy::Preserve,
            cx,
            |store, key| {
                if store
                    .project(key)
                    .is_some_and(|p| p.servers.iter().any(|s| s.id == server_id))
                {
                    store.project_mut(key).change(&server_id, edit);
                    Ok(())
                } else if let Some(mut draft) = explicit_draft {
                    edit(&mut draft);
                    store.project_mut(key).add(draft);
                    Ok(())
                } else {
                    Err("The selected MCP server was removed.".to_owned())
                }
            },
        );
        if result
            .as_ref()
            .is_err_and(|err| err.contains("was removed"))
        {
            self.stale_edit_locked = Some(source.clone());
        }
        if result.is_ok() {
            if self
                .unsaved_draft
                .as_ref()
                .is_some_and(|(k, d)| k == &project_key && d.id == server_id)
            {
                self.unsaved_draft = None;
            }
            if let Some(updated) = self.selected_server().cloned()
                && self.synced_target.as_ref() == Some(&(project_key, updated.id.clone()))
            {
                // Acknowledge ONLY the field edited by this local gesture so unrelated fields
                // changed externally on disk during the same transaction still refresh on render.
                match &source {
                    StaleEditSource::Command => {
                        if let Some(scalars) = self.synced_scalars.as_mut() {
                            scalars.0 = updated.command_line;
                        }
                    }
                    StaleEditSource::Url => {
                        if let Some(scalars) = self.synced_scalars.as_mut() {
                            scalars.1 = updated.url;
                        }
                    }
                    StaleEditSource::Name => {
                        if let Some(scalars) = self.synced_scalars.as_mut() {
                            scalars.2 = updated.name;
                        }
                    }
                    StaleEditSource::Cwd => {
                        if let Some(scalars) = self.synced_scalars.as_mut() {
                            scalars.3 = updated.cwd;
                        }
                    }
                    StaleEditSource::Row { row_id, is_name } => {
                        if let Some(row) = updated
                            .env
                            .iter()
                            .chain(updated.headers.iter())
                            .find(|r| r.id == *row_id)
                            && let Some(synced) = self.synced_rows.get_mut(row_id)
                        {
                            if *is_name {
                                synced.0 = Self::row_value_fingerprint(&row.name, "");
                            } else {
                                synced.1 = Self::row_value_fingerprint("", &row.value);
                            }
                        }
                    }
                    StaleEditSource::Other => {}
                }
            }
        }
        self.apply_ui_store_result(result, cx);
    }

    pub(crate) fn set_form_value(
        &mut self,
        session_key: &str,
        call_key: &str,
        field_name: String,
        value: String,
        cx: &mut Context<'_, Self>,
    ) {
        let session = self.sessions.entry(session_key.to_owned()).or_default();
        let mut values = session.forms.get(call_key).cloned().unwrap_or_default();
        values.insert(field_name, value);
        session.set_form(call_key, values);
        cx.notify();
    }

    pub(crate) fn flash_copied(&mut self, call_key: String, cx: &mut Context<'_, Self>) {
        self.copied_nonce = self.copied_nonce.wrapping_add(1);
        let nonce = self.copied_nonce;
        self.copied_result = Some((call_key, nonce));
        cx.notify();
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(1_200))
                .await;
            let _ = this.update(cx, |panel, cx| {
                if panel
                    .copied_result
                    .as_ref()
                    .is_some_and(|(_, n)| *n == nonce)
                {
                    panel.copied_result = None;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub(crate) fn row_value_fingerprint(name: &str, value: &str) -> u128 {
        let mut h: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
        for part in [name.as_bytes(), value.as_bytes()] {
            for &b in &(part.len() as u64).to_le_bytes() {
                h ^= u128::from(b);
                h = h.wrapping_mul(0x0000_0000_0100_0000_0000_0000_0000_013b);
            }
            for &b in part {
                h ^= u128::from(b);
                h = h.wrapping_mul(0x0000_0000_0100_0000_0000_0000_0000_013b);
            }
        }
        h
    }

    fn sync_inputs(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let (Some(project_key), Some(server)) =
            (self.project_key.clone(), self.selected_server().cloned())
        else {
            return;
        };
        let placeholder_name = mcp_server_label(&McpServerDraft {
            name: String::new(),
            ..server.clone()
        });
        let cwd_placeholder = self.workspace_root.clone().unwrap_or_default();

        let target = (project_key, server.id.clone());
        let same_target = self.synced_target.as_ref() == Some(&target);
        let force_resync = std::mem::take(&mut self.force_resync_inputs);
        self.synced_target = Some(target);
        self.syncing_inputs = true;

        let prev_scalars = if same_target && !force_resync {
            self.synced_scalars.clone()
        } else {
            None
        };
        let next_scalars = (
            server.command_line.clone(),
            server.url.clone(),
            server.name.clone(),
            server.cwd.clone(),
        );
        let should_set = |prev: Option<&str>, next: &str| match prev {
            None => true,
            Some(p) => p != next,
        };

        if should_set(prev_scalars.as_ref().map(|s| s.0.as_str()), &next_scalars.0) {
            self.command_input
                .update(cx, |s, cx| s.set_value(next_scalars.0.clone(), window, cx));
        }
        if should_set(prev_scalars.as_ref().map(|s| s.1.as_str()), &next_scalars.1) {
            self.url_input
                .update(cx, |s, cx| s.set_value(next_scalars.1.clone(), window, cx));
        }
        self.name_input.update(cx, |s, cx| {
            s.set_placeholder(placeholder_name, window, cx);
        });
        if should_set(prev_scalars.as_ref().map(|s| s.2.as_str()), &next_scalars.2) {
            self.name_input
                .update(cx, |s, cx| s.set_value(next_scalars.2.clone(), window, cx));
        }
        self.cwd_input.update(cx, |s, cx| {
            s.set_placeholder(cwd_placeholder, window, cx);
        });
        if should_set(prev_scalars.as_ref().map(|s| s.3.as_str()), &next_scalars.3) {
            self.cwd_input
                .update(cx, |s, cx| s.set_value(next_scalars.3.clone(), window, cx));
        }
        self.synced_scalars = Some(next_scalars);

        if let Some(locked) = &self.stale_edit_locked {
            let still_focused = match locked {
                StaleEditSource::Command => self
                    .command_input
                    .read(cx)
                    .focus_handle(cx)
                    .is_focused(window),
                StaleEditSource::Url => self.url_input.read(cx).focus_handle(cx).is_focused(window),
                StaleEditSource::Name => {
                    self.name_input.read(cx).focus_handle(cx).is_focused(window)
                }
                StaleEditSource::Cwd => self.cwd_input.read(cx).focus_handle(cx).is_focused(window),
                StaleEditSource::Row { .. } | StaleEditSource::Other => true,
            };
            if !still_focused {
                self.stale_edit_locked = None;
            }
        }
        if !same_target {
            self.row_inputs.clear();
            self.row_subscriptions.clear();
            self.synced_rows.clear();
            if matches!(self.stale_edit_locked, Some(StaleEditSource::Row { .. })) {
                self.stale_edit_locked = None;
            }
        }
        let live_rows: HashSet<_> = server
            .headers
            .iter()
            .map(|r| (r.id.as_str(), false))
            .chain(server.env.iter().map(|r| (r.id.as_str(), true)))
            .collect();
        self.synced_rows
            .retain(|id, (_, _, env)| live_rows.contains(&(id.as_str(), *env)));
        self.row_inputs
            .retain(|id, _| self.synced_rows.contains_key(id));
        self.row_subscriptions
            .retain(|id, _| self.synced_rows.contains_key(id));
        self.syncing_inputs = false;
    }

    fn handle_event(&mut self, event: &McpEvent, cx: &mut Context<'_, Self>) {
        if matches!(event.kind, conn_mcp_client::McpEventKind::Closed)
            && self.mcp.is_active(&event.session_id)
        {
            return;
        }
        let Some(session) = self.sessions.get_mut(&event.session_id) else {
            return;
        };
        let was_connecting = session.status == McpStatus::Connecting;
        let max_y = f32::from(self.log_scroll.max_offset().y);
        let current_y = -f32::from(self.log_scroll.offset().y);
        let at_bottom = max_y <= 0.0 || (max_y - current_y) < 24.0;
        let changed = session.receive_event(event);
        let ended =
            session.status != McpStatus::Connected && session.status != McpStatus::Connecting;
        if ended {
            if !was_connecting {
                self.active_connect_serials.remove(&event.session_id);
            }
            self.live_servers.remove(&event.session_id);
        }
        if at_bottom {
            self.log_scroll.scroll_to_bottom();
        }
        if let Some(kind) = changed {
            self.load_lists(event.session_id.clone(), vec![kind], cx);
        }
        cx.notify();
    }

    fn toggle_connection(&mut self, cx: &mut Context<'_, Self>) {
        let (Some(server), Some(session_key)) =
            (self.selected_server().cloned(), self.current_session_key())
        else {
            return;
        };
        let status = self
            .sessions
            .get(&session_key)
            .map(|s| s.status)
            .unwrap_or_default();
        if status == McpStatus::Connected || status == McpStatus::Connecting {
            self.disconnect_session(session_key, cx);
            return;
        }
        let desktop_server = match to_desktop_mcp_server(&server, self.workspace_root.as_deref()) {
            Ok(server) => server,
            Err(error) => {
                self.sessions.entry(session_key).or_default().error = Some(error);
                cx.notify();
                return;
            }
        };
        self.connect_serial = self.connect_serial.wrapping_add(1);
        let attempt = self.connect_serial;
        self.active_connect_serials
            .insert(session_key.clone(), attempt);
        if let Some(project_key) = self.project_key.clone() {
            self.live_servers.insert(
                session_key.clone(),
                (
                    project_key,
                    server.id.clone(),
                    effective_server_fingerprint(&desktop_server),
                ),
            );
        }
        let session = self.sessions.entry(session_key.clone()).or_default();
        session.begin_connect();
        cx.notify();

        let mcp = self.mcp.clone();
        let sk_req = session_key.clone();
        let task = conn_ui::RT.spawn(async move {
            mcp.connect(McpConnectRequest {
                session_id: sk_req,
                server: desktop_server,
            })
            .await
        });
        cx.spawn(async move |this, cx| {
            let response = match task.await {
                Ok(res) => res,
                Err(error) => McpConnectResponse {
                    error: Some(error.to_string()),
                    info: None,
                    duration_ms: 0.0,
                },
            };
            let _ = this.update(cx, |panel, cx| {
                if panel.active_connect_serials.get(&session_key).copied() != Some(attempt) {
                    return;
                }
                let connected = panel
                    .sessions
                    .entry(session_key.clone())
                    .or_default()
                    .finish_connect(response);
                if connected {
                    panel.load_lists(session_key, McpListKind::ALL.to_vec(), cx);
                } else {
                    panel.active_connect_serials.remove(&session_key);
                    panel.live_servers.remove(&session_key);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn disconnect_session(&mut self, session_key: String, cx: &mut Context<'_, Self>) {
        self.active_connect_serials.remove(&session_key);
        self.live_servers.remove(&session_key);
        if let Some(session) = self.sessions.get_mut(&session_key) {
            session.disconnect();
        }
        cx.notify();
        conn_ui::RT.spawn(self.mcp.disconnect(&session_key));
    }

    fn load_lists(
        &mut self,
        session_key: String,
        kinds: Vec<McpListKind>,
        cx: &mut Context<'_, Self>,
    ) {
        let attempt = self.active_connect_serials.get(&session_key).copied();
        let to_load = self
            .sessions
            .get(&session_key)
            .map(|s| s.lists_to_load(&kinds))
            .unwrap_or_default();
        for kind in to_load {
            let mcp = self.mcp.clone();
            let sk = session_key.clone();
            if kind == McpListKind::Resources {
                let task = conn_ui::RT.spawn(async move {
                    let (resources, templates) = tokio::join!(
                        mcp.request(McpRequest {
                            session_id: sk.clone(),
                            method: McpMethod::ResourcesList,
                            params: json!({}),
                        }),
                        mcp.request(McpRequest {
                            session_id: sk,
                            method: McpMethod::ResourceTemplatesList,
                            params: json!({}),
                        }),
                    );
                    (resources, templates)
                });
                let sk_done = session_key.clone();
                cx.spawn(async move |this, cx| {
                    let (resources, templates) = match task.await {
                        Ok(pair) => pair,
                        Err(error) => (
                            McpResponse::failed(error.to_string(), 0.0),
                            McpResponse::failed(error.to_string(), 0.0),
                        ),
                    };
                    let _ = this.update(cx, |panel, cx| {
                        if panel.active_connect_serials.get(&sk_done).copied() != attempt {
                            return;
                        }
                        panel
                            .sessions
                            .entry(sk_done)
                            .or_default()
                            .apply_resources(&resources, &templates);
                        cx.notify();
                    });
                })
                .detach();
            } else {
                let method = if kind == McpListKind::Tools {
                    McpMethod::ToolsList
                } else {
                    McpMethod::PromptsList
                };
                let task = conn_ui::RT.spawn(async move {
                    mcp.request(McpRequest {
                        session_id: sk,
                        method,
                        params: json!({}),
                    })
                    .await
                });
                let sk_done = session_key.clone();
                cx.spawn(async move |this, cx| {
                    let response = match task.await {
                        Ok(res) => res,
                        Err(error) => McpResponse::failed(error.to_string(), 0.0),
                    };
                    let _ = this.update(cx, |panel, cx| {
                        if panel.active_connect_serials.get(&sk_done).copied() != attempt {
                            return;
                        }
                        panel
                            .sessions
                            .entry(sk_done)
                            .or_default()
                            .apply_list(kind, &response);
                        cx.notify();
                    });
                })
                .detach();
            }
        }
    }

    /// The current project's saved servers and whether any session exists (connected or not).
    #[cfg(feature = "test-support")]
    pub fn agent_state_for_test(
        &self,
    ) -> (Option<conn_mcp_client::store::McpProjectServers>, bool) {
        let key = self.project_key.as_deref().unwrap_or("default");
        (self.store.project(key).cloned(), !self.sessions.is_empty())
    }

    /// Saves (adds or updates) an agent's server in the current project and selects it, without
    /// connecting. Returns the saved server's id, which carries no headers or env.
    pub fn prepare_agent_server(
        &mut self,
        spec: conn_contract::AgentPanelMcpServer,
        cx: &mut Context<'_, Self>,
    ) -> Result<String, String> {
        self.prepare_agent_server_in(None, AgentSelectionPolicy::Select, spec, cx)
    }

    /// As [`Self::prepare_agent_server`], in `project_key`'s servers (`None`: the shown
    /// project's). With [`AgentSelectionPolicy::Preserve`], the server is upserted without
    /// replacing the project's selected server so a visible thread sharing the project keeps its
    /// picker.
    pub fn prepare_agent_server_in(
        &mut self,
        project_key: Option<&str>,
        selection: AgentSelectionPolicy,
        spec: conn_contract::AgentPanelMcpServer,
        cx: &mut Context<'_, Self>,
    ) -> Result<String, String> {
        let spec = agent_mcp_server(spec);
        self.commit_agent_change(project_key, selection, cx, |store, project_key| {
            let draft = match selection {
                AgentSelectionPolicy::Select => store.prepare_agent_server(project_key, &spec),
                AgentSelectionPolicy::Preserve => store.upsert_agent_server(project_key, &spec),
            };
            Ok(draft.id)
        })
    }

    /// Resolves the saved server an agent's call names (name or URL, else the selected one) and
    /// selects it, without connecting. Returns its id.
    pub fn prepare_agent_call_server(
        &mut self,
        server: Option<&str>,
        cx: &mut Context<'_, Self>,
    ) -> Result<String, String> {
        self.prepare_agent_call_server_in(None, AgentSelectionPolicy::Select, server, cx)
    }

    /// As [`Self::prepare_agent_call_server`], in `project_key`'s servers (`None`: the shown
    /// project's). With [`AgentSelectionPolicy::Preserve`], the server is resolved without
    /// changing `selected_id` or rewriting the store.
    pub fn prepare_agent_call_server_in(
        &mut self,
        project_key: Option<&str>,
        selection: AgentSelectionPolicy,
        server: Option<&str>,
        cx: &mut Context<'_, Self>,
    ) -> Result<String, String> {
        if selection == AgentSelectionPolicy::Preserve {
            let key = project_key
                .map(str::to_owned)
                .or_else(|| self.project_key.clone())
                .unwrap_or_else(|| "default".to_owned());
            let path = store_path()
                .ok_or("Conn could not save servers: no home folder, so it did not run this.")?;
            let store = McpServerStore::load_from_file(&path)
                .map_err(|error| format!("Conn {error}, so it did not run this."))?;
            let id = conn_mcp_client::store::agent_call_server(store.project(&key), server)?
                .id
                .clone();
            self.retire_stale_sessions(&store, cx);
            self.store = store;
            cx.notify();
            return Ok(id);
        }
        self.commit_agent_change(project_key, selection, cx, |store, project_key| {
            let id = conn_mcp_client::store::agent_call_server(store.project(project_key), server)?
                .id
                .clone();
            store.project_mut(project_key).select(&id);
            Ok(id)
        })
    }

    /// Adds/updates an MCP server requested by an agent, connects to it in the MCP panel, loads
    /// its tools/resources/prompts, and returns [`conn_contract::AgentPanelMcpResult`].
    pub fn run_agent_connect(
        &mut self,
        spec: conn_contract::AgentPanelMcpServer,
        cx: &mut Context<'_, Self>,
    ) -> tokio::sync::oneshot::Receiver<Result<conn_contract::AgentPanelMcpResult, String>> {
        self.refresh_saved_edits(cx);
        let (tx, rx) = tokio::sync::oneshot::channel();
        let project_key = self
            .project_key
            .clone()
            .unwrap_or_else(|| "default".to_owned());
        let spec = agent_mcp_server(spec);
        let draft = match self.commit_agent_change(
            Some(&project_key),
            AgentSelectionPolicy::Select,
            cx,
            |store, key| Ok(store.prepare_agent_server(key, &spec)),
        ) {
            Ok(draft) => draft,
            Err(error) => {
                let _ = tx.send(Err(error));
                return rx;
            }
        };
        self.tab = PanelTab::Tools;

        self.refresh_saved_edits(cx);
        let session_key = mcp_session_key(&project_key, &draft.id);
        let desktop_server = match to_desktop_mcp_server(&draft, self.workspace_root.as_deref()) {
            Ok(server) => server,
            Err(error) => {
                self.sessions.entry(session_key).or_default().error = Some(error.clone());
                cx.notify();
                let _ = tx.send(Err(error));
                return rx;
            }
        };

        self.connect_serial = self.connect_serial.wrapping_add(1);
        let attempt = self.connect_serial;
        self.active_connect_serials
            .insert(session_key.clone(), attempt);
        self.live_servers.insert(
            session_key.clone(),
            (
                project_key.clone(),
                draft.id.clone(),
                effective_server_fingerprint(&desktop_server),
            ),
        );
        self.sessions
            .entry(session_key.clone())
            .or_default()
            .begin_connect();
        cx.notify();

        let mcp = self.mcp.clone();
        let sk_req = session_key.clone();
        let task = conn_ui::RT.spawn(async move {
            let connect_res = mcp
                .connect(McpConnectRequest {
                    session_id: sk_req.clone(),
                    server: desktop_server,
                })
                .await;
            if connect_res.error.is_some() {
                return (connect_res, None, None, None, None);
            }
            let (tools, resources, templates, prompts) = tokio::join!(
                mcp.request(McpRequest {
                    session_id: sk_req.clone(),
                    method: McpMethod::ToolsList,
                    params: json!({}),
                }),
                mcp.request(McpRequest {
                    session_id: sk_req.clone(),
                    method: McpMethod::ResourcesList,
                    params: json!({}),
                }),
                mcp.request(McpRequest {
                    session_id: sk_req.clone(),
                    method: McpMethod::ResourceTemplatesList,
                    params: json!({}),
                }),
                mcp.request(McpRequest {
                    session_id: sk_req,
                    method: McpMethod::PromptsList,
                    params: json!({}),
                }),
            );
            (
                connect_res,
                Some(tools),
                Some(resources),
                Some(templates),
                Some(prompts),
            )
        });

        cx.spawn(async move |this, cx| {
            let outcome = task.await;
            let reply = match outcome {
                Err(join_err) => Err(join_err.to_string()),
                Ok((connect_res, tools, resources, templates, prompts)) => {
                    let connect_err = connect_res.error.clone();
                    let mut result = Err("MCP panel closed.".to_owned());
                    let _ = this.update(cx, |panel, cx| {
                        if panel.active_connect_serials.get(&session_key).copied() != Some(attempt)
                        {
                            result = Err("MCP connection was replaced or disconnected.".to_owned());
                            return;
                        }
                        let session = panel.sessions.entry(session_key.clone()).or_default();
                        let ok = session.finish_connect(connect_res);
                        if ok {
                            if let Some(t) = tools {
                                session.apply_list(McpListKind::Tools, &t);
                            }
                            if let Some(r) = resources {
                                let tmpl = templates
                                    .unwrap_or_else(|| McpResponse::failed(String::new(), 0.0));
                                session.apply_resources(&r, &tmpl);
                            }
                            if let Some(p) = prompts {
                                session.apply_list(McpListKind::Prompts, &p);
                            }
                            let summary =
                                conn_mcp_client::store::agent_connect_result(&draft, session);
                            result = Ok(conn_contract::AgentPanelMcpResult {
                                server: summary.server,
                                server_info: summary.server_info,
                                tools: summary
                                    .tools
                                    .into_iter()
                                    .map(|t| conn_contract::AgentPanelMcpResultToolsItem {
                                        name: t.name,
                                        description: t.description,
                                    })
                                    .collect(),
                                resource_count: summary
                                    .resource_count
                                    .map(|n| conn_contract::support::JsNumber(n as f64)),
                                prompt_count: summary
                                    .prompt_count
                                    .map(|n| conn_contract::support::JsNumber(n as f64)),
                            });
                        } else {
                            panel.active_connect_serials.remove(&session_key);
                            panel.live_servers.remove(&session_key);
                            result = Err(connect_err
                                .unwrap_or_else(|| "Could not connect to MCP server.".to_owned()));
                        }
                        cx.notify();
                    });
                    result
                }
            };
            let _ = tx.send(reply);
        })
        .detach();
        rx
    }

    /// Calls a tool on a saved MCP server for an agent, populating the Playground form and live
    /// result view in the MCP panel, and returns [`conn_contract::AgentPanelMcpCallResult`].
    pub fn run_agent_call(
        &mut self,
        call: conn_contract::AgentPanelMcpCall,
        cx: &mut Context<'_, Self>,
    ) -> tokio::sync::oneshot::Receiver<Result<conn_contract::AgentPanelMcpCallResult, String>>
    {
        self.refresh_saved_edits(cx);
        let (tx, rx) = tokio::sync::oneshot::channel();
        let project_key = self
            .project_key
            .clone()
            .unwrap_or_else(|| "default".to_owned());
        let draft = match self.commit_agent_change(
            Some(&project_key),
            AgentSelectionPolicy::Select,
            cx,
            |store, key| {
                let server = conn_mcp_client::store::agent_call_server(
                    store.project(key),
                    call.server.as_deref(),
                )?
                .clone();
                store.project_mut(key).select(&server.id);
                Ok(server)
            },
        ) {
            Ok(server) => server,
            Err(error) => {
                let _ = tx.send(Err(error));
                return rx;
            }
        };

        self.tab = PanelTab::Tools;

        self.refresh_saved_edits(cx);
        let session_key = mcp_session_key(&project_key, &draft.id);
        let needs_connect = self
            .sessions
            .get(&session_key)
            .is_none_or(|s| s.status != McpStatus::Connected || s.tools.is_none());

        let desktop_server = if needs_connect {
            match to_desktop_mcp_server(&draft, self.workspace_root.as_deref()) {
                Ok(server) => Some(server),
                Err(error) => {
                    let _ = tx.send(Err(error));
                    return rx;
                }
            }
        } else {
            None
        };

        let attempt = if let Some(ref server) = desktop_server {
            self.connect_serial = self.connect_serial.wrapping_add(1);
            let serial = self.connect_serial;
            self.active_connect_serials
                .insert(session_key.clone(), serial);
            self.live_servers.insert(
                session_key.clone(),
                (
                    project_key.clone(),
                    draft.id.clone(),
                    effective_server_fingerprint(server),
                ),
            );
            self.sessions
                .entry(session_key.clone())
                .or_default()
                .begin_connect();
            Some(serial)
        } else {
            self.active_connect_serials.get(&session_key).copied()
        };

        let mcp = self.mcp.clone();
        let sk = session_key;
        let tool_name = call.tool;
        let arguments = call.arguments;
        cx.notify();

        cx.spawn(async move |this, cx| {
            // Connect & list tools first if disconnected.
            if let Some(server) = desktop_server {
                let still_active = this
                    .update(cx, |panel, _| {
                        panel.active_connect_serials.get(&sk).copied() == attempt
                    })
                    .unwrap_or(false);
                if !still_active {
                    let _ = tx.send(Err(
                        "MCP connection was replaced or disconnected.".to_owned()
                    ));
                    return;
                }
                let mcp_c = mcp.clone();
                let sk_c = sk.clone();
                let conn_out = conn_ui::RT
                    .spawn(async move {
                        let res = mcp_c
                            .connect(McpConnectRequest {
                                session_id: sk_c.clone(),
                                server,
                            })
                            .await;
                        if res.error.is_some() {
                            return (res, None);
                        }
                        let tools = mcp_c
                            .request(McpRequest {
                                session_id: sk_c,
                                method: McpMethod::ToolsList,
                                params: json!({}),
                            })
                            .await;
                        (res, Some(tools))
                    })
                    .await;
                let connected = match conn_out {
                    Ok((res, tools)) => {
                        let err = res.error.clone();
                        let mut ok_flag = false;
                        let _ = this.update(cx, |panel, cx| {
                            if panel.active_connect_serials.get(&sk).copied() != attempt {
                                return;
                            }
                            let session = panel.sessions.entry(sk.clone()).or_default();
                            ok_flag = session.finish_connect(res);
                            if ok_flag {
                                if let Some(t) = tools {
                                    session.apply_list(McpListKind::Tools, &t);
                                }
                            } else {
                                panel.active_connect_serials.remove(&sk);
                                panel.live_servers.remove(&sk);
                            }
                            cx.notify();
                        });
                        if ok_flag {
                            Ok(())
                        } else {
                            Err(err.unwrap_or_else(|| "MCP connect failed.".to_owned()))
                        }
                    }
                    Err(join_err) => Err(join_err.to_string()),
                };
                if let Err(err) = connected {
                    let _ = tx.send(Err(err));
                    return;
                }
            }

            // Prepare the Playground form + validate tool name.
            let args_map: serde_json::Map<String, Value> = arguments.into_iter().collect();
            let prepared = this.update(cx, |panel, cx| {
                if panel.active_connect_serials.get(&sk).copied() != attempt {
                    return Err("MCP connection was replaced or disconnected.".to_owned());
                }
                let session = panel.sessions.entry(sk.clone()).or_default();
                let prep = conn_mcp_client::store::prepare_agent_tool_call(
                    &draft, session, &tool_name, &args_map,
                );
                if let Ok((ref call_key, _)) = prep {
                    session.start_call(call_key);
                }
                cx.notify();
                prep
            });
            let (call_key, params) = match prepared {
                Ok(Ok(pair)) => pair,
                Ok(Err(err)) => {
                    let _ = tx.send(Err(err));
                    return;
                }
                Err(_) => {
                    let _ = tx.send(Err("MCP panel closed.".to_owned()));
                    return;
                }
            };

            let sk_call = sk.clone();
            let call_task = conn_ui::RT.spawn(async move {
                mcp.request(McpRequest {
                    session_id: sk_call,
                    method: McpMethod::ToolsCall,
                    params,
                })
                .await
            });
            let response = match call_task.await {
                Ok(res) => res,
                Err(join_err) => McpResponse::failed(join_err.to_string(), 0.0),
            };
            let duration_ms = response.duration_ms;
            let outcome = conn_mcp_client::store::agent_tool_call_outcome(
                &draft, &tool_name, &response,
            )
            .map(|res| conn_contract::AgentPanelMcpCallResult {
                server: res.server,
                tool: res.tool,
                is_error: res.is_error,
                content: res.content,
                structured_content: res.structured_content.map(Some),
                truncated: res.truncated,
                duration_ms: conn_contract::support::JsNumber(duration_ms),
            });
            let _ = this.update(cx, |panel, cx| {
                if panel.active_connect_serials.get(&sk).copied() != attempt {
                    return;
                }
                panel
                    .sessions
                    .entry(sk)
                    .or_default()
                    .finish_call(&call_key, response);
                cx.notify();
            });
            let _ = tx.send(outcome);
        })
        .detach();
        rx
    }

    pub(crate) fn run_call(
        &mut self,
        session_key: String,
        call_key: String,
        method: McpMethod,
        params: Value,
        cx: &mut Context<'_, Self>,
    ) {
        self.refresh_saved_edits(cx);
        let committed = self.store.clone();
        self.retire_stale_sessions(&committed, cx);
        if self
            .sessions
            .get(&session_key)
            .is_none_or(|s| s.status != McpStatus::Connected)
        {
            cx.notify();
            return;
        }
        let attempt = self.active_connect_serials.get(&session_key).copied();
        self.sessions
            .entry(session_key.clone())
            .or_default()
            .start_call(&call_key);
        cx.notify();

        let mcp = self.mcp.clone();
        let sk_req = session_key.clone();
        let task = conn_ui::RT.spawn(async move {
            mcp.request(McpRequest {
                session_id: sk_req,
                method,
                params,
            })
            .await
        });
        cx.spawn(async move |this, cx| {
            let response = match task.await {
                Ok(res) => res,
                Err(error) => McpResponse::failed(error.to_string(), 0.0),
            };
            let _ = this.update(cx, |panel, cx| {
                if panel.active_connect_serials.get(&session_key).copied() != attempt {
                    return;
                }
                panel
                    .sessions
                    .entry(session_key)
                    .or_default()
                    .finish_call(&call_key, response);
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn fail_call(
        &mut self,
        session_key: &str,
        call_key: &str,
        error: String,
        cx: &mut Context<'_, Self>,
    ) {
        self.sessions
            .entry(session_key.to_owned())
            .or_default()
            .fail_call(call_key, error);
        cx.notify();
    }

    fn toggle_menu(&mut self, menu: OpenMenu, cx: &mut Context<'_, Self>) {
        if self.menu.as_ref() == Some(&menu) {
            self.menu = None;
        } else {
            if menu == OpenMenu::Servers {
                self.project_mcp_json = load_project_mcp_json(self.workspace_root.as_deref());
            }
            self.menu = Some(menu);
        }
        cx.notify();
    }

    fn render_toolbar(
        &self,
        server: &McpServerDraft,
        session: &McpSession,
        session_key: &str,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let tokens = &self.tokens;
        let mono: SharedString = MONO_FONT.into();
        let entity = cx.entity();
        let connected = session.status == McpStatus::Connected;
        let connecting = session.status == McpStatus::Connecting;

        // Saved servers menu button.
        let mut servers_anchor = div().relative().child(
            chrome::toolbar_group(tokens).child(
                chrome::icon_button("mcp-servers-btn", "superhero/list.svg", tokens, false, {
                    let entity = entity.clone();
                    move |_, _, cx| {
                        cx.stop_propagation();
                        entity.update(cx, |p, cx| p.toggle_menu(OpenMenu::Servers, cx));
                    }
                })
                .aria_label("Servers")
                .conn_tooltip("Servers", tokens),
            ),
        );
        if self.menu == Some(OpenMenu::Servers) {
            servers_anchor = servers_anchor.child(self.render_servers_menu(server, cx));
        }

        // Transport menu trigger inside the soft command/URL field.
        let transport_trigger = h_flex()
            .id("mcp-transport-btn")
            .a11y_button("panel.mcp-transport-btn", "Transport")
            .h(px(24.0))
            .px(px(7.0))
            .gap(px(4.0))
            .items_center()
            .rounded(px(9999.0))
            .cursor_pointer()
            .text_size(px(XS_TEXT_PX))
            .line_height(px(XS_LINE_HEIGHT_PX))
            .text_color(to_hsla(tokens.foreground))
            .hover({
                let hover = to_hsla(tokens.shell_highlight);
                move |s| s.bg(hover)
            })
            .on_click({
                let entity = entity.clone();
                move |_, _, cx| {
                    cx.stop_propagation();
                    entity.update(cx, |p, cx| p.toggle_menu(OpenMenu::Transport, cx));
                }
            })
            .child(div().font_family(mono).child(server.transport.label()))
            .child(superhero_icon(
                "superhero/chevron-down.svg",
                ICON_BUTTON_GLYPH_PX,
                to_hsla(tokens.muted_foreground),
            ));

        let mut transport_anchor = div().relative().pl(px(3.0)).child(transport_trigger);
        if self.menu == Some(OpenMenu::Transport) {
            transport_anchor = transport_anchor.child(self.render_transport_menu(server, cx));
        }

        let active_input = if server.transport == McpTransport::Stdio {
            &self.command_input
        } else {
            &self.url_input
        };
        let target_field = chrome::soft_input_group(tokens)
            .child(transport_anchor)
            .child(
                div().flex_1().min_w_0().pl(px(11.0)).pr(px(14.0)).child(
                    Input::new(active_input)
                        .appearance(false)
                        .text_size(px(UI_TEXT_PX)),
                ),
            );

        // Connection controls: optional reload lists button + connect/disconnect button.
        let mut conn_group = chrome::toolbar_group(tokens);
        if connected {
            let sk = session_key.to_owned();
            let entity_reload = entity.clone();
            conn_group = conn_group.child(
                chrome::icon_button(
                    "mcp-reload-btn",
                    "superhero/refresh.svg",
                    tokens,
                    false,
                    move |_, _, cx| {
                        let sk = sk.clone();
                        entity_reload.update(cx, |p, cx| {
                            p.load_lists(sk, McpListKind::ALL.to_vec(), cx);
                        });
                    },
                )
                .conn_tooltip("Reload tools, resources and prompts", tokens),
            );
        }
        let connect_icon = if connecting {
            "superhero/spinner.svg"
        } else if connected {
            "superhero/unplug.svg"
        } else {
            "superhero/plug.svg"
        };
        let connect_tooltip = if connected {
            "Disconnect"
        } else if connecting {
            "Cancel"
        } else {
            "Connect (⌘↵)"
        };
        conn_group = conn_group.child(
            chrome::icon_button(
                "mcp-connect-btn",
                connect_icon,
                tokens,
                false,
                move |_, _, cx| entity.update(cx, |p, cx| p.toggle_connection(cx)),
            )
            .aria_label(if connected {
                "Disconnect"
            } else if connecting {
                "Cancel"
            } else {
                "Connect"
            })
            .conn_tooltip(connect_tooltip, tokens),
        );

        chrome::toolbar_row(tokens)
            .p(px(8.0))
            .child(servers_anchor)
            .child(target_field)
            .child(conn_group)
            .into_any_element()
    }

    fn render_servers_menu(
        &self,
        selected: &McpServerDraft,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let Some(project_key) = self.project_key.as_deref() else {
            return div().into_any_element();
        };
        let Some(project) = self.store.project(project_key) else {
            return div().into_any_element();
        };
        let entity = cx.entity();
        let saved_ids: HashSet<&str> = project.servers.iter().map(|s| s.id.as_str()).collect();

        let mut entries: Vec<McpMenuEntry> = project
            .servers
            .iter()
            .map(|server| {
                let id = server.id.clone();
                let entity = entity.clone();
                McpMenuEntry::Row(McpMenuRow {
                    id: SharedString::from(format!("mcp-server-item-{id}")),
                    label: mcp_server_label(server).into(),
                    mono_label: false,
                    detail: Some(server.transport.label().into()),
                    mono_detail: true,
                    checked: server.id == selected.id,
                    on_select: Box::new(move |_, cx| {
                        let id = id.clone();
                        entity.update(cx, |panel, cx| {
                            if let Some(key) = panel.project_key.clone() {
                                let res = panel.commit_agent_change(
                                    Some(&key),
                                    AgentSelectionPolicy::Select,
                                    cx,
                                    |store, key| {
                                        if store
                                            .project(key)
                                            .is_some_and(|p| p.servers.iter().any(|s| s.id == id))
                                        {
                                            store.project_mut(key).select(&id);
                                            Ok(())
                                        } else {
                                            Err("The selected MCP server was removed.".to_owned())
                                        }
                                    },
                                );
                                panel.apply_ui_store_result(res, cx);
                            }
                            panel.stale_edit_locked = None;
                            panel.menu = None;
                            cx.notify();
                        });
                    }),
                })
            })
            .collect();

        let unsaved: Vec<&McpServerDraft> = self
            .project_mcp_json
            .iter()
            .filter(|s| !saved_ids.contains(s.id.as_str()))
            .collect();
        if !unsaved.is_empty() {
            entries.push(McpMenuEntry::Separator);
            entries.push(McpMenuEntry::GroupLabel("From .mcp.json".into()));
            for server in unsaved {
                let draft = server.clone();
                let entity = entity.clone();
                entries.push(McpMenuEntry::Row(McpMenuRow {
                    id: SharedString::from(format!("mcp-json-server-{}", server.id)),
                    label: server.name.clone().into(),
                    mono_label: false,
                    detail: Some(server.transport.label().into()),
                    mono_detail: true,
                    checked: false,
                    on_select: Box::new(move |_, cx| {
                        let draft = draft.clone();
                        entity.update(cx, |panel, cx| {
                            if let Some(key) = panel.project_key.clone() {
                                let res = panel.commit_agent_change(
                                    Some(&key),
                                    AgentSelectionPolicy::Select,
                                    cx,
                                    |store, key| {
                                        store.project_mut(key).add(draft);
                                        Ok(())
                                    },
                                );
                                panel.apply_ui_store_result(res, cx);
                            }
                            panel.stale_edit_locked = None;
                            panel.menu = None;
                            cx.notify();
                        });
                    }),
                }));
            }
        }

        entries.push(McpMenuEntry::Separator);

        // New server
        entries.push(McpMenuEntry::Row(McpMenuRow {
            id: "mcp-server-action-new".into(),
            label: "New server".into(),
            mono_label: false,
            detail: None,
            mono_detail: false,
            checked: false,
            on_select: Box::new({
                let entity = entity.clone();
                move |_, cx| {
                    entity.update(cx, |panel, cx| {
                        if let Some(key) = panel.project_key.clone() {
                            let res = panel.commit_agent_change(
                                Some(&key),
                                AgentSelectionPolicy::Select,
                                cx,
                                |store, key| {
                                    store.project_mut(key).add(new_mcp_server(None));
                                    Ok(())
                                },
                            );
                            panel.apply_ui_store_result(res, cx);
                        }
                        panel.stale_edit_locked = None;
                        panel.menu = None;
                        cx.notify();
                    });
                }
            }),
        }));

        // Duplicate
        entries.push(McpMenuEntry::Row(McpMenuRow {
            id: "mcp-server-action-duplicate".into(),
            label: "Duplicate".into(),
            mono_label: false,
            detail: None,
            mono_detail: false,
            checked: false,
            on_select: Box::new({
                let entity = entity.clone();
                move |_, cx| {
                    entity.update(cx, |panel, cx| {
                        if let (Some(key), Some(id)) = (
                            panel.project_key.clone(),
                            panel.selected_server().map(|s| s.id.clone()),
                        ) {
                            let res = panel.commit_agent_change(
                                Some(&key),
                                AgentSelectionPolicy::Select,
                                cx,
                                |store, key| {
                                    let original = store
                                        .project(key)
                                        .and_then(|p| p.servers.iter().find(|s| s.id == id))
                                        .ok_or_else(|| {
                                            "The selected MCP server was removed.".to_owned()
                                        })?;
                                    let copy = duplicate_server(original);
                                    store.project_mut(key).add(copy);
                                    Ok(())
                                },
                            );
                            panel.apply_ui_store_result(res, cx);
                        }
                        panel.stale_edit_locked = None;
                        panel.menu = None;
                        cx.notify();
                    });
                }
            }),
        }));

        // Delete
        entries.push(McpMenuEntry::Row(McpMenuRow {
            id: "mcp-server-action-delete".into(),
            label: "Delete".into(),
            mono_label: false,
            detail: None,
            mono_detail: false,
            checked: false,
            on_select: Box::new(move |_, cx| {
                entity.update(cx, |panel, cx| {
                    if let (Some(key), Some(id)) = (
                        panel.project_key.clone(),
                        panel.selected_server().map(|s| s.id.clone()),
                    ) {
                        let sk = mcp_session_key(&key, &id);
                        let res = panel.commit_agent_change(
                            Some(&key),
                            AgentSelectionPolicy::Select,
                            cx,
                            |store, key| {
                                store.project_mut(key).remove(&id);
                                Ok(())
                            },
                        );
                        if res.is_ok() {
                            panel.disconnect_session(sk, cx);
                            panel.ensure_project_server(&key);
                        }
                        panel.apply_ui_store_result(res, cx);
                    }
                    panel.stale_edit_locked = None;
                    panel.menu = None;
                    cx.notify();
                });
            }),
        }));

        dropdown_menu("mcp-servers-menu", &self.tokens, entries, CONTROL_HEIGHT_PX)
    }

    fn render_transport_menu(
        &self,
        selected: &McpServerDraft,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let entity = cx.entity();
        let entries: Vec<McpMenuEntry> = McpTransport::ALL
            .into_iter()
            .map(|candidate| {
                let entity = entity.clone();
                McpMenuEntry::Row(McpMenuRow {
                    id: SharedString::from(format!("mcp-transport-{}", candidate.label())),
                    label: candidate.label().into(),
                    mono_label: true,
                    detail: Some(transport_description(candidate).into()),
                    mono_detail: false,
                    checked: candidate == selected.transport,
                    on_select: Box::new(move |_, cx| {
                        entity.update(cx, |panel, cx| {
                            panel.menu = None;
                            panel.row_inputs.clear();
                            panel.row_subscriptions.clear();
                            panel.synced_rows.clear();
                            panel.edit_selected_server(cx, |s| s.transport = candidate);
                        });
                    }),
                })
            })
            .collect();
        dropdown_menu("mcp-transport-menu", &self.tokens, entries, 24.0)
    }
    fn refresh_saved_edits(&mut self, cx: &mut Context<'_, Self>) {
        let revision = McpServerStore::file_revision();
        if self.store_revision == revision {
            return;
        }
        if let Some(path) = store_path()
            && let Ok(disk) = McpServerStore::load_from_file(&path)
        {
            self.store_revision = revision;
            self.retire_stale_sessions(&disk, cx);
            self.store = disk;
            if let Some(key) = self.project_key.clone() {
                self.ensure_project_server(&key);
            }
        }
    }
}

impl Render for McpPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        self.refresh_saved_edits(cx);
        self.free_retired_images(cx);
        self.sync_inputs(window, cx);
        let Some(server) = self.selected_server().cloned() else {
            return chrome::empty_state(
                &self.tokens,
                "MCP servers are only available from a project thread.",
            )
            .into_any_element();
        };
        let Some(session_key) = self.current_session_key() else {
            return chrome::empty_state(
                &self.tokens,
                "MCP servers are only available from a project thread.",
            )
            .into_any_element();
        };
        let session = self.sessions.get(&session_key).cloned().unwrap_or_default();

        let connected = session.status == McpStatus::Connected;
        let connecting = session.status == McpStatus::Connecting;
        let tab_infos = visible_tabs(&session);
        let active_tab = resolve_active_tab(self.tab, &tab_infos);

        let toolbar = self.render_toolbar(&server, &session, &session_key, cx);
        let section_tabs: Vec<SectionTab> = tab_infos
            .iter()
            .map(|info| SectionTab {
                id: info.tab.id(),
                label: info.tab.label(),
                count: info.count,
            })
            .collect();

        let entity = cx.entity();
        let trailing: Option<AnyElement> = if active_tab == PanelTab::Log && !session.log.is_empty()
        {
            let sk = session_key.clone();
            let entity_clear = entity.clone();
            Some(
                chrome::toolbar_group(&self.tokens)
                    .child(
                        chrome::icon_button(
                            "mcp-clear-log-btn",
                            "superhero/delete.svg",
                            &self.tokens,
                            false,
                            move |_, _, cx| {
                                let sk = sk.clone();
                                entity_clear.update(cx, |panel, cx| {
                                    if let Some(s) = panel.sessions.get_mut(&sk) {
                                        s.clear_log();
                                    }
                                    panel.expanded_log_ids.clear();
                                    cx.notify();
                                });
                            },
                        )
                        .conn_tooltip("Clear log", &self.tokens),
                    )
                    .into_any_element(),
            )
        } else if self.compact {
            None
        } else {
            session.info.as_ref().map(|info| {
                h_flex()
                    .min_w_0()
                    .items_center()
                    .gap(px(6.0))
                    .text_size(px(UI_TEXT_PX))
                    .line_height(px(UI_LINE_HEIGHT_PX))
                    .text_color(to_hsla(self.tokens.muted_foreground))
                    .child(
                        div()
                            .size(px(6.0))
                            .flex_shrink_0()
                            .rounded(px(9999.0))
                            .bg(to_hsla(self.tokens.success)),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .child(info.title.as_deref().unwrap_or(&info.name).to_owned()),
                    )
                    .into_any_element()
            })
        };

        let tabs_bar = chrome::section_tabs(
            "mcp-panel-tabs",
            &self.tokens,
            &section_tabs,
            active_tab.id(),
            trailing,
            move |tab_id, _, cx| {
                if let Some(next) = PanelTab::from_id(tab_id) {
                    entity.update(cx, |panel, cx| {
                        panel.tab = next;
                        panel.menu = None;
                        cx.notify();
                    });
                }
            },
        );

        let body: AnyElement = if active_tab.is_catalog() && !connected {
            if connecting {
                let muted = to_hsla(self.tokens.muted_foreground);
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .items_center()
                    .justify_center()
                    .gap(px(8.0))
                    .px(px(ROW_PAD_START_PX))
                    .text_size(px(UI_TEXT_PX))
                    .line_height(px(UI_LINE_HEIGHT_PX))
                    .text_color(muted)
                    .child(superhero_icon("superhero/spinner.svg", 16.0, muted))
                    .child("Connecting…")
                    .into_any_element()
            } else {
                chrome::empty_state(
                    &self.tokens,
                    format!("Connect to the server to see its {}.", active_tab.noun()),
                )
                .into_any_element()
            }
        } else {
            match active_tab {
                PanelTab::Tools => self.render_tools_tab(&session_key, &session, window, cx),
                PanelTab::Resources => {
                    self.render_resources_tab(&session_key, &session, window, cx)
                }
                PanelTab::Prompts => self.render_prompts_tab(&session_key, &session, window, cx),
                PanelTab::Log => self.render_log_tab(&session.log, cx),
                PanelTab::Server => self.render_server_tab(&server, &session, window, cx),
            }
        };

        let weak = cx.weak_entity();
        let compact = self.compact;
        let measure = gpui_kit::canvas(
            move |bounds, _, cx| {
                let is_compact = bounds.size.width <= px(440.0);
                if compact != is_compact {
                    cx.defer(move |cx| {
                        let _ = weak.update(cx, |panel, cx| {
                            panel.compact = is_compact;
                            cx.notify();
                        });
                    });
                }
            },
            |_, (), _, _| {},
        )
        .absolute()
        .size_full();
        let sk_key = session_key;
        let mut root = v_flex()
            .id("mcp-panel")
            .a11y_group("panel.mcp", "MCP")
            .relative()
            .size_full()
            .child(measure)
            .on_key_down(cx.listener(move |panel, event: &KeyDownEvent, _, cx| {
                let k = &event.keystroke;
                if k.key == "escape" && panel.menu.take().is_some() {
                    cx.notify();
                    cx.stop_propagation();
                    return;
                }
                if k.key == "enter" && (k.modifiers.platform || k.modifiers.control) {
                    if connected && panel.run_active_playground(&sk_key, active_tab, cx) {
                        cx.stop_propagation();
                    } else if !connected {
                        panel.toggle_connection(cx);
                        cx.stop_propagation();
                    }
                }
            }))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|panel, _, _, cx| {
                    if panel.menu.take().is_some() {
                        cx.notify();
                    }
                }),
            )
            .child(toolbar);

        if let Some(error) = &self.store_error {
            root = root.child(chrome::warning_notice(&self.tokens, error.clone()));
        }
        if let Some(error) = &session.error {
            root = root.child(chrome::warning_notice(&self.tokens, error.clone()));
        }

        root.child(self.tabs("mcp-main-tabs-scroll", "MCP sections", tabs_bar))
            .child(body)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use conn_mcp_client::servers::{McpRow, McpTransport};
    use gpui_kit::TestAppContext;
    use gpui_kit::test::TestWindowExt as _;

    fn temp_store_path(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("conn-panel-mcp-{name}-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        dir.join("mcp.json")
    }

    #[gpui_kit::test]
    fn stale_scalar_gesture_blocks_same_editor_but_allows_deliberate_edit_on_other_scalar(
        cx: &mut TestAppContext,
    ) {
        let path = temp_store_path("stale-scalar-focus");
        let _ = std::fs::remove_file(&path);
        let _guard = set_test_store_path(path.clone());

        let mut initial = McpServerStore::default();
        let mut srv_a = new_mcp_server(None);
        srv_a.name = "Alpha".to_owned();
        srv_a.command_line = "alpha-cmd".to_owned();
        let id_a = srv_a.id.clone();
        let mut srv_b = new_mcp_server(None);
        srv_b.name = "Beta".to_owned();
        srv_b.command_line = "beta-cmd".to_owned();
        srv_b.url = "https://beta.example/mcp".to_owned();
        let id_b = srv_b.id.clone();
        initial.project_mut("proj").add(srv_a);
        initial.project_mut("proj").add(srv_b);
        initial.project_mut("proj").select(&id_a);
        McpServerStore::transact_file(&path, "proj", |store, _| {
            *store = initial.clone();
            Ok(())
        })
        .expect("seed store");

        let (window, panel) = cx.update(|cx| {
            gpui_kit::init(cx);
            let theme = conn_theme::theme_by_id("dark-ocean").expect("built-in theme");
            let tokens = Tokens::derive(&theme);
            conn_ui::theme::apply_kit_theme(&tokens, cx);
            gpui_kit::open_window(Default::default(), cx, |window, cx| {
                cx.new(|cx| {
                    let mut panel = McpPanel::new(tokens, window, cx);
                    panel.set_project(Some("proj".to_owned()), None, cx);
                    panel.tab = PanelTab::Server;
                    panel
                })
            })
            .expect("open window")
        });

        cx.run_until_parked();

        // Focus command_input in a rendered frame, then verify it has focus.
        window
            .update(cx, |_, window, cx| {
                let handle = panel.read(cx).command_input.read(cx).focus_handle(cx);
                window.focus(&handle, cx);
                window.render_frame(cx);
            })
            .expect("focus command");
        cx.run_until_parked();
        window
            .update(cx, |_, window, cx| {
                assert!(
                    panel
                        .read(cx)
                        .command_input
                        .read(cx)
                        .focus_handle(cx)
                        .is_focused(window),
                    "command_input should be focused"
                );
            })
            .expect("verify command focus");

        McpServerStore::transact_file(&path, "proj", |store, key| {
            store.project_mut(key).remove(&id_a);
            Ok(())
        })
        .expect("remove alpha");

        // Continuing stale gesture in command_input: first fails and locks Command,
        // subsequent command_input edits are swallowed without mutating Beta.
        window
            .update(cx, |_, _, cx| {
                panel.update(cx, |panel, cx| {
                    panel.edit_selected_server_with(StaleEditSource::Command, cx, |s| {
                        s.command_line = "x".to_owned();
                    });
                    assert_eq!(panel.stale_edit_locked, Some(StaleEditSource::Command));
                    panel.edit_selected_server_with(StaleEditSource::Command, cx, |s| {
                        s.command_line = "xyz".to_owned();
                    });
                });
            })
            .expect("stale command gesture");

        let after_stale = McpServerStore::load_from_file(&path).expect("reload after stale");
        let beta = after_stale
            .project("proj")
            .and_then(|p| p.servers.iter().find(|s| s.id == id_b))
            .expect("beta survives");
        assert_eq!(beta.command_line, "beta-cmd");

        // Move focus to mounted name_input WITHOUT editing it, draw a frame, and verify focus.
        window
            .update(cx, |_, window, cx| {
                let name_handle = panel.read(cx).name_input.read(cx).focus_handle(cx);
                window.focus(&name_handle, cx);
                window.render_frame(cx);
            })
            .expect("focus name");
        cx.run_until_parked();
        window
            .update(cx, |_, window, cx| {
                assert!(
                    panel
                        .read(cx)
                        .name_input
                        .read(cx)
                        .focus_handle(cx)
                        .is_focused(window),
                    "name_input should be focused"
                );
            })
            .expect("verify name focus");

        // Return focus to command_input in its own frame and verify focus + cleared lock.
        window
            .update(cx, |_, window, cx| {
                let cmd_handle = panel.read(cx).command_input.read(cx).focus_handle(cx);
                window.focus(&cmd_handle, cx);
                window.render_frame(cx);
            })
            .expect("refocus command");
        cx.run_until_parked();

        // First deliberate edit back in command_input uses ordinary select-all + text input
        // (emitting InputEvent::Change) and persists to Beta.
        window
            .update(cx, |_, window, cx| {
                let cmd_input = panel.read(cx).command_input.clone();
                assert!(
                    cmd_input.read(cx).focus_handle(cx).is_focused(window),
                    "command_input should be refocused"
                );
                assert_eq!(panel.read(cx).stale_edit_locked, None);
                window.press("cmd-a", cx);
                window.input("beta-updated", cx);
            })
            .expect("deliberate command edit after focus return");
        cx.run_until_parked();

        let after_return =
            McpServerStore::load_from_file(&path).expect("reload after focus return");
        let beta = after_return
            .project("proj")
            .and_then(|p| p.servers.iter().find(|s| s.id == id_b))
            .expect("beta updated");
        assert_eq!(beta.command_line, "beta-updated");

        // Deleted-file shape: remove mcp.json with command_input focused; continuing stale xyz
        // keeps the file absent, then focusing Name without editing and returning to Command in
        // separate frames allows a deliberate new command to save.
        std::fs::remove_file(&path).expect("delete store file");
        window
            .update(cx, |_, _, cx| {
                panel.update(cx, |panel, cx| {
                    panel.edit_selected_server_with(StaleEditSource::Command, cx, |s| {
                        s.command_line = "x".to_owned();
                    });
                    assert_eq!(panel.stale_edit_locked, Some(StaleEditSource::Command));
                    panel.edit_selected_server_with(StaleEditSource::Command, cx, |s| {
                        s.command_line = "xyz".to_owned();
                    });
                });
            })
            .expect("stale command gesture after file delete");
        assert!(
            !path.exists(),
            "deleted store file must stay absent during stale xyz"
        );

        window
            .update(cx, |_, window, cx| {
                let name_handle = panel.read(cx).name_input.read(cx).focus_handle(cx);
                window.focus(&name_handle, cx);
                window.render_frame(cx);
            })
            .expect("focus name after file delete");
        cx.run_until_parked();
        window
            .update(cx, |_, window, cx| {
                assert!(
                    panel
                        .read(cx)
                        .name_input
                        .read(cx)
                        .focus_handle(cx)
                        .is_focused(window),
                    "name_input should be focused after file delete"
                );
            })
            .expect("verify name focus after file delete");

        window
            .update(cx, |_, window, cx| {
                let cmd_handle = panel.read(cx).command_input.read(cx).focus_handle(cx);
                window.focus(&cmd_handle, cx);
                window.render_frame(cx);
            })
            .expect("refocus command after file delete");
        cx.run_until_parked();

        window
            .update(cx, |_, window, cx| {
                let cmd_input = panel.read(cx).command_input.clone();
                assert!(
                    cmd_input.read(cx).focus_handle(cx).is_focused(window),
                    "command_input should be refocused after file delete"
                );
                assert_eq!(panel.read(cx).stale_edit_locked, None);
                window.press("cmd-a", cx);
                window.input("fresh-cmd", cx);
            })
            .expect("deliberate command edit after file delete");
        cx.run_until_parked();

        let after_recreate = McpServerStore::load_from_file(&path).expect("reload recreated store");
        let recreated = after_recreate
            .project("proj")
            .and_then(|p| p.servers.first())
            .expect("recreated server");
        assert_eq!(recreated.command_line, "fresh-cmd");

        let _ = std::fs::remove_file(&path);
    }

    #[gpui_kit::test]
    fn external_same_id_change_before_local_edit_refreshes_other_controls_on_render(
        cx: &mut TestAppContext,
    ) {
        let path = temp_store_path("external-before-local");
        let _ = std::fs::remove_file(&path);
        let _guard = set_test_store_path(path.clone());

        let mut initial = McpServerStore::default();
        let mut srv = new_mcp_server(None);
        srv.transport = McpTransport::Http;
        srv.name = "Primary".to_owned();
        srv.url = "https://example.test/primary".to_owned();
        srv.headers = vec![McpRow {
            id: "hdr-1".to_owned(),
            name: "X-Auth".to_owned(),
            value: "old-token".to_owned(),
            enabled: true,
        }];
        let srv_id = srv.id.clone();
        initial.project_mut("proj").add(srv);
        McpServerStore::transact_file(&path, "proj", |store, _| {
            *store = initial.clone();
            Ok(())
        })
        .expect("seed store");

        let (window, panel) = cx.update(|cx| {
            gpui_kit::init(cx);
            let theme = conn_theme::theme_by_id("dark-ocean").expect("built-in theme");
            let tokens = Tokens::derive(&theme);
            conn_ui::theme::apply_kit_theme(&tokens, cx);
            gpui_kit::open_window(Default::default(), cx, |window, cx| {
                cx.new(|cx| {
                    let mut panel = McpPanel::new(tokens, window, cx);
                    panel.set_project(Some("proj".to_owned()), None, cx);
                    panel.tab = PanelTab::Server;
                    panel
                })
            })
            .expect("open window")
        });

        // Initial render populates synced_scalars and retained header row_inputs/synced_rows.
        cx.run_until_parked();
        window
            .update(cx, |_, window, cx| {
                panel.update(cx, |panel, cx| {
                    panel.sync_inputs(window, cx);
                    let row = panel.selected_server().expect("selected").headers[0].clone();
                    let _ = panel.server_row_inputs(&row, false, "Header", window, cx);
                    assert_eq!(
                        panel.url_input.read(cx).value().as_ref(),
                        "https://example.test/primary"
                    );
                });
            })
            .expect("initial sync");

        // External same-ID edit on disk changes URL and header value before any reload/render.
        McpServerStore::transact_file(&path, "proj", |store, key| {
            store.project_mut(key).change(&srv_id, |s| {
                s.url = "https://example.test/reverse".to_owned();
                s.headers[0].value = "new-token".to_owned();
            });
            Ok(())
        })
        .expect("external update");

        // Immediate unrelated local name edit merges with disk in one transaction.
        window
            .update(cx, |_, window, cx| {
                panel.update(cx, |panel, cx| {
                    panel.name_input.update(cx, |s, cx| {
                        s.set_value("Primary Renamed".to_owned(), window, cx);
                    });
                    panel.edit_selected_server_with(StaleEditSource::Name, cx, |s| {
                        s.name = "Primary Renamed".to_owned();
                    });
                });
            })
            .expect("local name edit");

        // Delayed render must refresh URL and header controls to the external values while
        // preserving the local name edit.
        window
            .update(cx, |_, window, cx| {
                panel.update(cx, |panel, cx| {
                    panel.sync_inputs(window, cx);
                    let row = panel.selected_server().expect("selected").headers[0].clone();
                    let (_, val_input) = panel.server_row_inputs(&row, false, "Header", window, cx);
                    assert_eq!(
                        panel.url_input.read(cx).value().as_ref(),
                        "https://example.test/reverse"
                    );
                    assert_eq!(
                        panel.name_input.read(cx).value().as_ref(),
                        "Primary Renamed"
                    );
                    assert_eq!(val_input.read(cx).value().as_ref(), "new-token");
                });
            })
            .expect("delayed render refresh");

        let _ = std::fs::remove_file(&path);
    }

    #[gpui_kit::test]
    fn refresh_saved_edits_preserves_unsaved_draft_and_drops_externally_removed_server(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let path = temp_store_path("file-revision");
        let _ = std::fs::remove_file(&path);
        let _guard = set_test_store_path(path.clone());

        let (window, panel) = cx.update(|cx| {
            gpui_kit::init(cx);
            let theme = conn_theme::theme_by_id("dark-ocean").expect("built-in theme");
            let tokens = Tokens::derive(&theme);
            conn_ui::theme::apply_kit_theme(&tokens, cx);
            gpui_kit::open_window(Default::default(), cx, |window, cx| {
                cx.new(|cx| {
                    let mut panel = McpPanel::new(tokens, window, cx);
                    panel.set_project(Some("proj-b".to_owned()), None, cx);
                    panel.tab = PanelTab::Server;
                    panel
                })
            })
            .expect("open window")
        });

        // Project B starts with a genuine off-disk draft; record its ID and sync inputs.
        let draft_id = window
            .update(cx, |_, window, cx| {
                panel.update(cx, |panel, cx| {
                    panel.sync_inputs(window, cx);
                    panel.selected_server().expect("draft selected").id.clone()
                })
            })
            .expect("initial draft");

        // An unrelated project A saves to disk, advancing `file_revision`.
        McpServerStore::transact_file(&path, "proj-a", |store, key| {
            let mut srv = new_mcp_server(None);
            srv.name = "Peer A".to_owned();
            store.project_mut(key).add(srv);
            Ok(())
        })
        .expect("peer project save");

        // Revision-driven refresh must preserve B's real off-disk draft (same ID, no disk write).
        window
            .update(cx, |_, window, cx| {
                panel.update(cx, |panel, cx| {
                    panel.refresh_saved_edits(cx);
                    panel.sync_inputs(window, cx);
                    assert_eq!(
                        panel.selected_server().map(|s| s.id.as_str()),
                        Some(draft_id.as_str()),
                        "genuine off-disk draft survives peer save"
                    );
                });
            })
            .expect("refresh after peer save");
        let on_disk = McpServerStore::load_from_file(&path).expect("disk store");
        assert!(
            on_disk.project("proj-b").is_none(),
            "idle refresh must not write project B's draft to disk"
        );

        // Now persist a real server in project B and refresh so B has a persisted server selected.
        let persisted_id = McpServerStore::transact_file(&path, "proj-b", |store, key| {
            let mut srv = new_mcp_server(None);
            srv.name = "Persisted B".to_owned();
            let id = srv.id.clone();
            store.project_mut(key).add(srv);
            Ok(id)
        })
        .expect("persist B")
        .1;
        window
            .update(cx, |_, window, cx| {
                panel.update(cx, |panel, cx| {
                    panel.refresh_saved_edits(cx);
                    panel.sync_inputs(window, cx);
                    assert_eq!(
                        panel.selected_server().map(|s| s.id.as_str()),
                        Some(persisted_id.as_str()),
                        "persisted server selected"
                    );
                });
            })
            .expect("refresh after persist");

        // Externally remove the last persisted server in project B.
        McpServerStore::transact_file(&path, "proj-b", |store, key| {
            store.project_mut(key).remove(&persisted_id);
            Ok(())
        })
        .expect("external remove");

        // Refresh must NOT keep or resurrect the deleted server, and must not write to disk.
        window
            .update(cx, |_, window, cx| {
                panel.update(cx, |panel, cx| {
                    panel.refresh_saved_edits(cx);
                    panel.sync_inputs(window, cx);
                    let selected = panel.selected_server().expect("fresh blank draft");
                    assert_ne!(
                        selected.id, persisted_id,
                        "deleted server must not stay selected"
                    );
                    assert!(selected.name.is_empty(), "fresh blank draft has empty name");
                });
            })
            .expect("refresh after external remove");
        let on_disk = McpServerStore::load_from_file(&path).expect("disk store after remove");
        assert!(
            on_disk
                .project("proj-b")
                .is_none_or(|p| p.servers.is_empty()),
            "deleted server must not be re-saved to disk"
        );
    }
}
