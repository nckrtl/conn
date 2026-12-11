//! Right-panel surfaces for `conn-app`: Conn tab header, Files explorer + source preview,
//! Diff viewer, local PTY Terminal, and Browser surface.

pub(crate) use self::declarative_browser::is_enabled as declarative_browser_enabled;
#[cfg(test)]
pub(crate) use self::declarative_browser::set_test_enabled as set_test_declarative_browser_enabled;
pub(crate) use conn_annotations as annotations;
pub(crate) use conn_panel_browser::{
    addons, annotator_surfaces, browser, declarative_browser, web_bridge, web_host_bridge,
    web_panel,
};
#[cfg(feature = "panel-database")]
use conn_panel_database as database;
use conn_panel_device as device;
use conn_panel_diff as diff;
pub(crate) use conn_ui::chrome;
use conn_ui::color;
#[cfg(test)]
pub(crate) mod shots {
    use conn_theme::Tokens;
    use gpui_kit::{
        AnyWindowHandle, AppContext as _, Bounds, Context, Entity, HeadlessAppContext, Point,
        Render, Window, WindowBounds, WindowOptions, px, size,
    };

    pub(crate) fn tokens_for(theme: &str) -> Tokens {
        Tokens::derive(&conn_theme::theme_by_id(theme).expect("a built-in theme"))
    }

    /// A headless app that draws into a texture: no window on screen, no focus taken.
    #[cfg(target_os = "macos")]
    pub(crate) fn context() -> HeadlessAppContext {
        HeadlessAppContext::with_platform(
            // `current_platform(true)` needs the main thread, which libtest does not give a test.
            std::sync::Arc::new(gpui_apple::AppleTextSystem::new()),
            std::sync::Arc::new(crate::superhero::AppAssets),
            gpui_kit::platform::current_headless_renderer,
        )
    }

    /// Opens a hidden window `width` by `height` showing the view `build` makes.
    pub(crate) fn open<V: Render + 'static>(
        ctx: &mut HeadlessAppContext,
        tokens: &Tokens,
        (width, height): (f32, f32),
        build: impl FnOnce(&mut Window, &mut Context<'_, V>) -> V + 'static,
    ) -> (AnyWindowHandle, Entity<V>) {
        ctx.update(|cx| {
            gpui_kit::init(cx);
            crate::fonts::register(cx);
            crate::theme::apply_kit_theme(tokens, cx);
            gpui_kit::open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(Bounds::new(
                        Point::default(),
                        size(px(width), px(height)),
                    ))),
                    focus: false,
                    show: false,
                    ..Default::default()
                },
                cx,
                |window, cx| cx.new(|cx| build(window, cx)),
            )
            .expect("a window")
        })
    }
}
use conn_panel_files as files;
pub(crate) use conn_panel_files::file_path;
#[cfg(test)]
mod file_icon_shots;
pub(crate) mod header;
#[cfg(feature = "panel-web-toolbar")]
use conn_panel_web_toolbar as web_toolbar;
mod task_agent_overlay;
pub(crate) use conn_panel_terminal as terminal;
pub(crate) use conn_panel_terminal::target as terminal_target;
#[cfg(feature = "panel-mcp")]
pub(crate) use web_bridge::McpEditorScope;

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::rc::Rc;
use std::sync::Arc;

use conn_client::Connection;
use conn_state::{AnnotationRecord, BrowserTabId, PanelSurface, RightPanelTab, RightPanelTabs};
use conn_theme::Tokens;
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::{
    AnyElement, App, Context, Entity, IntoElement, ParentElement, Render, Styled, Window, div, px,
};

use self::browser::{BrowserPanel, BrowserTabEvent, Navigation};
use self::color::to_hsla;
#[cfg(feature = "panel-database")]
use self::database::DatabasePanel;
#[cfg(all(test, feature = "panel-database"))]
pub(crate) use self::database::NO_LINKED_CONNECTION;
#[cfg(all(test, feature = "panel-database"))]
pub(crate) use self::database::TOO_MANY_PENDING_QUERIES;
use self::device::DevicePanel;
use self::diff::DiffPanel;
use self::files::FilesPanel;
use self::header::{PanelHeaderCallbacks, PanelHeaderProps, render_panel_header};
use self::task_agent_overlay::{
    TaskAgentOverlayCallbacks, TaskAgentOverlayState, render_task_agent_overlay,
};
use self::terminal::TerminalPanel;
#[cfg(feature = "panel-web-toolbar")]
use self::web_toolbar::WebToolbarEvent;
use crate::a11y::ConnA11yExt as _;

/// Whether a right-panel surface is compiled into this build.
#[must_use]
pub(crate) const fn is_tab_enabled(tab: &RightPanelTab) -> bool {
    if matches!(
        tab,
        RightPanelTab::Api | RightPanelTab::Mcp | RightPanelTab::LinkedItems
    ) {
        return false;
    }
    #[cfg(not(feature = "panel-database"))]
    if matches!(tab, RightPanelTab::Database) {
        return false;
    }
    let _ = tab;
    true
}

/// The API add-on that stands in for the native API surface (menu row, `R` shortcut and
/// agents' `api` id).
#[must_use]
pub(crate) fn api_client_addon(addons: &[addons::PanelAddon]) -> Option<&addons::PanelAddon> {
    addons
        .iter()
        .find(|addon| addon.manifest.id == addons::API_CLIENT_ADDON_ID)
}

/// The MCP add-on that stands in for the retired native MCP panel (menu row and `I` shortcut).
#[must_use]
pub(crate) fn mcp_client_addon(addons: &[addons::PanelAddon]) -> Option<&addons::PanelAddon> {
    addons
        .iter()
        .find(|addon| addon.manifest.id == addons::MCP_ADDON_ID)
}

/// The Linked items add-on that stands in for the retired native Linked items panel (menu row and `L` shortcut).
#[must_use]
pub(crate) fn linked_items_addon(addons: &[addons::PanelAddon]) -> Option<&addons::PanelAddon> {
    addons
        .iter()
        .find(|addon| addon.manifest.id == addons::LINKED_ITEMS_ADDON_ID)
}

/// What the right panel asks of the shell.
#[derive(Clone, Debug)]
pub(crate) enum RightPanelEvent {
    DisplayedFileChanged,
    /// The Files tree asked to open a file as its own tab.
    OpenFile(String),
    Definition(conn_contract::source::SourceLocation),
    /// A debug-bar source link asked for a file in Conn's Files panel.
    OpenSource(conn_contract::source::SourceLocation),
    AttachSource(conn_contract::source::SourceSelection),
    /// A surface asked to show another surface (e.g. Linked items opening a pull request).
    OpenTab(RightPanelTab),
    /// The Files panel asked to add a file mention to the composer's draft.
    InsertMention(String),
    /// A surface asked to send an agent prompt to the active thread (e.g. PR agent actions).
    SendPrompt(String),
    /// Browser, Device or Files panel emitted a project annotation action. `browser` is the
    /// browser tab it came from (`None`: the Device panel, a drawn Mermaid chart in Files, or the
    /// declarative browser), so the shell can name the thread that owns that tab.
    Annotation {
        browser: Option<BrowserTabId>,
        action: annotations::AnnotationAction,
    },
    /// A surface or a page asked to show `url` in a new browser tab (`openUrlInPreview`).
    OpenPanelBrowserTab {
        owner: Option<conn_state::PanelOwner>,
        url: String,
        background: bool,
    },
    /// A WebMCP tool called `client.requestUserInteraction(...)` asking Conn to surface its tab.
    FocusAddonPanel {
        owner: Option<conn_state::PanelOwner>,
        addon_id: String,
    },
    OpenBrowserTab {
        url: String,
        background: bool,
        /// The browser tab whose page asked, so the new tab joins that tab's thread.
        from: Option<BrowserTabId>,
    },
    /// The Tasks panel opened a task agent's conversation as its own page: the shell holds that
    /// thread open (connecting its machine when needed) and hands back the chat it draws in.
    OpenTaskAgent {
        environment_id: String,
        thread_id: String,
    },
    /// The Tasks panel's agent page closed.
    CloseTaskAgent,
    /// A browser tab's title changed, so the tab strip shows it.
    BrowserTitleChanged,
    /// A browser tab committed a new address, so its thread's saved layout follows.
    BrowserAddressChanged,
    /// What agents read of a browser tab's page changed: the preview host reports it.
    BrowserNavChanged,
}

impl gpui_kit::EventEmitter<RightPanelEvent> for RightPanel {}

/// The Files panel location of a debug-bar source link, or `None` for a path that is not
/// workspace-relative (the bar sends only those; this keeps the panel safe if it ever does not).
#[cfg(any(test, feature = "panel-web-toolbar"))]
fn toolbar_source_location(
    file: &str,
    line: Option<usize>,
) -> Option<conn_contract::source::SourceLocation> {
    conn_contract::source::workspace_relative(file).then(|| conn_contract::source::SourceLocation {
        path: file.to_owned(),
        lines: line
            .filter(|&line| line > 0)
            .map(|line| conn_contract::source::SourceLines {
                start_line: line,
                end_line: line,
            }),
    })
}

/// Hands a debug-bar source link to the app, which opens it in the Files panel.
#[cfg(feature = "panel-web-toolbar")]
fn emit_open_source(file: &str, line: Option<usize>, cx: &mut Context<'_, RightPanel>) {
    if let Some(location) = toolbar_source_location(file, line) {
        cx.emit(RightPanelEvent::OpenSource(location));
    }
}

#[cfg(test)]
mod toolbar_source_tests {
    use super::toolbar_source_location;
    use conn_contract::source::SourceLines;

    #[test]
    fn a_relative_link_opens_at_its_line() {
        let location = toolbar_source_location("app/Http/X.php", Some(42)).unwrap();
        assert_eq!(location.path, "app/Http/X.php");
        assert_eq!(
            location.lines,
            Some(SourceLines {
                start_line: 42,
                end_line: 42
            })
        );
        assert_eq!(
            toolbar_source_location("routes/web.php", None)
                .unwrap()
                .lines,
            None
        );
        assert_eq!(
            toolbar_source_location("a.php", Some(0)).unwrap().lines,
            None
        );
    }

    #[test]
    fn a_link_that_leaves_the_workspace_is_dropped() {
        for path in [
            "/etc/passwd",
            "../x.php",
            "a/../../x.php",
            "",
            "~/x.php",
            "a//b.php",
        ] {
            assert!(toolbar_source_location(path, Some(1)).is_none(), "{path:?}");
        }
    }
}

/// Hidden browsers kept live, across all threads. Each keeps a Chromium renderer (often a few
/// hundred MB) and its last frame in the sprite atlas. Six covers a few threads with a tab or
/// two each, the usual working set, and caps the worst case near a couple of GB.
const MAX_PARKED_BROWSERS: usize = 6;
const MAX_PARKED_WEB_PANELS: usize = 8;

#[cfg(test)]
pub(crate) type BrowserPanelHandle = BrowserPanel;

#[cfg(feature = "automation")]
const NO_BROWSER_TAB: &str = "No browser tab is open.";

/// The fixed one-way notice an MCP page gets when Conn could not prepare an agent's request.
#[cfg(feature = "panel-mcp")]
pub(crate) const MCP_PREPARATION_FAILURE: &str =
    "Conn could not prepare this MCP request, so nothing ran. The agent was told why.";

/// Uniform dispatch boundary for agent-initiated panel actions targeting optional
/// right-panel surfaces. Mounts the target panel on demand with `&mut Window`.
pub(crate) enum AgentPanelAction {
    DatabaseQuery {
        sql: String,
        connection: Option<String>,
    },
    DatabaseQueueSql {
        owner: conn_state::PanelOwner,
        sql: String,
    },
    /// Lazily mounts the opt-in declarative browser panel when an agent calls
    /// `panel_open(panel: "browser", ...)` while `CONN_DECLARATIVE_BROWSER` is active.
    OpenDeclarativeBrowser { tab_id: Option<BrowserTabId> },
}

/// Outcome of [`RightPanel::dispatch_agent_action`].
pub(crate) enum AgentPanelDispatch {
    Immediate(Result<(), String>),
    Database(
        tokio::sync::oneshot::Receiver<Result<conn_contract::AgentPanelDatabaseResult, String>>,
    ),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PrAddonMode {
    Detail,
    Inbox,
}

/// Right-panel GPUI entity mounted inside Conn's right-panel card.
#[expect(
    unreachable_pub,
    reason = "binary crate module; public API for orchestrator wiring"
)]
pub struct RightPanel {
    pub(crate) card_clip: crate::shell::CardClip,
    tokens: Tokens,
    tab: RightPanelTab,
    tabs: RightPanelTabs,
    /// The open file when `tab` is [`RightPanelTab::File`].
    file: Option<String>,
    add_menu_open: bool,
    maximized: bool,
    project_id: Option<String>,
    workspace_root: Option<String>,
    thread_id: Option<String>,
    files: Entity<FilesPanel>,
    diff: Option<Entity<DiffPanel>>,
    terminal: Entity<TerminalPanel>,
    /// One browser per open browser tab, each with its own Chromium view.
    browsers: Vec<(BrowserTabId, Entity<BrowserPanel>)>,
    /// Opt-in out-of-process declarative browser panel (enabled via `CONN_DECLARATIVE_BROWSER`).
    declarative_browser: Option<Entity<declarative_browser::DeclarativeBrowserPanel>>,
    /// URL queued for the declarative browser before it mounts.
    pending_declarative_url: Option<String>,
    /// The browser tab that shows while `tab` is Browser.
    active_browser: Option<BrowserTabId>,
    /// Addresses asked for before a tab's browser exists; it loads them when made, as the
    /// navigation says (a restored address is not a visit).
    pending_browser_urls: Vec<(BrowserTabId, String, Navigation)>,
    /// Live browsers by when they last showed, oldest first.
    browsers_by_use: Vec<BrowserTabId>,
    /// Titles of tabs whose browser was closed to stay under [`MAX_PARKED_BROWSERS`].
    parked_titles: Vec<(BrowserTabId, String)>,
    /// The handles the preview host reads each tab's page through.
    preview_handles: Option<Arc<crate::preview_host::Handles>>,
    /// What a new browser tab starts with.
    connection: Option<Connection>,
    /// Live server connection for the shown thread's owning environment (`None` while a linked
    /// thread's environment is disconnected), synced in [`Self::set_context`] after `set_owner`
    /// so cross-environment switches never clobber parked web panels.
    web_panel_connection: Option<Connection>,
    /// Shared app-level Orbit Tasks client and NATS follower.
    orbit_tasks: Arc<crate::orbit_tasks::OrbitTasksRuntime>,
    environment_id: Option<String>,
    owner: Option<conn_state::PanelOwner>,
    linked_environment: Option<String>,
    /// The browser history's project key, and the host its environment runs on. Every browser tab
    /// reads and feeds the history under them.
    history_project: Option<String>,
    history_hostname: Option<String>,
    annotations: Option<(Vec<AnnotationRecord>, conn_state::ClaimerTitles, bool)>,
    #[cfg(feature = "panel-api")]
    requests_scope: Option<conn_api_client::store::ApiProjectScope>,
    /// Discovered web-panel add-ons (`~/.conn/panels/*/conn-panel.json`).
    addons: Arc<[addons::PanelAddon]>,
    /// Lazily mounted [`WebPanelHost`] entities keyed by add-on id.
    addon_hosts: HashMap<String, Entity<web_panel::WebPanelHost>>,
    /// Live web pages belonging to threads other than the one on screen.
    parked_web_panels:
        HashMap<conn_state::PanelOwner, HashMap<RightPanelTab, Entity<web_panel::WebPanelHost>>>,
    /// Environment-disambiguated MCP storage key for the shown thread (raw `project_id` for
    /// primary or unambiguous linked projects, `{env}:{project_id}` on same-ID collision).
    #[cfg(feature = "panel-mcp")]
    mcp_project_key: Option<String>,
    #[cfg(feature = "panel-mcp")]
    mcp_editor_scope: web_bridge::McpEditorScope,
    /// Pending local human confirmation to assign an unassigned legacy raw MCP entry to
    /// `(owner, raw_project_id, scoped_key)`. Cleared on any owner or project change.
    #[cfg(feature = "panel-mcp")]
    mcp_legacy_confirm: Option<(conn_state::PanelOwner, String, String)>,
    #[cfg(feature = "panel-mcp")]
    mcp_legacy_error: Option<String>,
    /// The desktop tabs of each add-on's panel, one per thread that holds it, by add-on id.
    addon_preview_tabs: HashMap<String, Vec<BrowserTabId>>,
    #[cfg(feature = "panel-database")]
    database: Option<Entity<DatabasePanel>>,
    /// Native read-only ChatView overlay shown over `tasks-addon` while viewing a task agent.
    task_agent_overlay: Option<TaskAgentOverlayState>,
    /// Last task id requested via [`Self::open_task`], dispatched to `tasks-addon` via WebMCP.
    selected_task_id: Option<i64>,
    /// Pending task id not yet sent to a mounted `tasks-addon` host.
    pending_open_task_id: Option<i64>,
    /// Tracks whether the Pull Requests inbox tab has been rendered at least once.
    pull_requests_opened: bool,
    /// Last view mode synced to `pull-request-addon` (`detail` vs `inbox`), so switching
    /// `PullRequests -> Files -> PullRequest` always transitions back to detail mode.
    pr_addon_last_mode: Option<PrAddonMode>,
    /// Pending WebMCP command (`open_pull_request`, `open_inbox`, or `open_detail`) for `pull-request-addon`.
    pending_pr_command: Option<(&'static str, serde_json::Value)>,
    /// Completion signal for an in-flight `pull-request-addon` transition dispatched to the host,
    /// so an immediately following agent tool call awaits it before invoking on CDP.
    in_flight_pr_transition: Option<tokio::sync::watch::Receiver<bool>>,
    device: Option<Entity<DevicePanel>>,
    /// The latest server config, handed to the Device panel when it mounts.
    server_config: Option<std::sync::Arc<conn_state::providers::ServerConfigState>>,
    /// True while the right panel is open and nothing covers it (see `set_surface_visible`).
    surface_visible: bool,
    /// False when the shell draws the tab strip in its 44px glass header and the card fill.
    chrome: bool,
}

impl fmt::Debug for RightPanel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RightPanel")
            .field("tab", &self.tab)
            .field("tabs", &self.tabs)
            .field("project_id", &self.project_id)
            .field("workspace_root", &self.workspace_root)
            .field("thread_id", &self.thread_id)
            .finish_non_exhaustive()
    }
}

#[expect(dead_code, reason = "wired into the shell by the orchestrator")]
#[expect(
    unreachable_pub,
    reason = "binary crate module; public API for orchestrator wiring"
)]
impl RightPanel {
    /// Hands the Tasks surface's native agent overlay the read-only chat (`None` closes it).
    pub(crate) fn set_task_agent_chat(
        &mut self,
        chat: Option<Entity<crate::chat::ChatView>>,
        cx: &mut Context<'_, Self>,
    ) {
        match chat {
            Some(chat) => {
                if let Some(overlay) = &mut self.task_agent_overlay {
                    overlay.chat = Some(chat);
                } else {
                    self.task_agent_overlay = Some(TaskAgentOverlayState {
                        task_id: self.selected_task_id,
                        title: "Task agent".to_owned(),
                        detail: String::new(),
                        chat: Some(chat),
                    });
                }
            }
            None => {
                self.task_agent_overlay = None;
            }
        }
        self.sync_surface_visibility(cx);
        cx.notify();
    }

    /// Creates a new [`RightPanel`] entity with the active theme [`Tokens`] and optional
    /// [`Connection`] to `conn-server`.
    #[cfg(test)]
    pub fn new(
        tokens: Tokens,
        connection: Option<Connection>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        Self::new_with_orbit_tasks(
            tokens,
            connection,
            Arc::new(crate::orbit_tasks::OrbitTasksRuntime::start()),
            window,
            cx,
        )
    }

    /// Creates a new [`RightPanel`] sharing the app-level [`crate::orbit_tasks::OrbitTasksRuntime`].
    pub(crate) fn new_with_orbit_tasks(
        tokens: Tokens,
        connection: Option<Connection>,
        orbit_tasks: Arc<crate::orbit_tasks::OrbitTasksRuntime>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let files = cx.new(|cx| {
            let mut files = FilesPanel::new(tokens.clone(), connection.clone(), window, cx);
            files.set_markdown_renderer(Rc::new(|id, source, tokens| {
                crate::chat::markdown::render_markdown(
                    id,
                    source,
                    tokens,
                    &crate::chat::markdown::MarkdownOptions::files_preview(),
                )
            }));
            files
        });
        cx.subscribe(
            &files,
            |this, _, event: &files::FilesEvent, cx| match event {
                files::FilesEvent::DisplayedFileChanged => {
                    cx.emit(RightPanelEvent::DisplayedFileChanged);
                    cx.notify();
                }
                files::FilesEvent::Definition(location) => {
                    cx.emit(RightPanelEvent::Definition(location.clone()))
                }
                files::FilesEvent::Attach(s) => cx.emit(RightPanelEvent::AttachSource(s.clone())),
                files::FilesEvent::OpenFile(path) => {
                    cx.emit(RightPanelEvent::OpenFile(path.clone()))
                }
                files::FilesEvent::RevealFolder => {
                    cx.emit(RightPanelEvent::OpenTab(RightPanelTab::Files))
                }
                files::FilesEvent::AddToChat(mention) => {
                    cx.emit(RightPanelEvent::InsertMention(mention.clone()));
                }
                files::FilesEvent::OpenInBrowser(url) => {
                    let _ = this;
                    cx.emit(RightPanelEvent::OpenBrowserTab {
                        url: url.clone(),
                        background: false,
                        from: None,
                    });
                }
            },
        )
        .detach();
        // A pin on a drawn Mermaid chart belongs to the thread whose files the panel shows:
        // the shown thread, as for the Device panel.
        cx.subscribe(
            &files,
            |_, _, action: &annotations::AnnotationAction, cx| {
                cx.emit(RightPanelEvent::Annotation {
                    browser: None,
                    action: action.clone(),
                });
            },
        )
        .detach();
        let terminal = cx.new(|cx| TerminalPanel::new(tokens.clone(), cx));

        Self {
            card_clip: Default::default(),
            tokens,
            tab: RightPanelTab::Files,
            tabs: {
                let mut tabs = RightPanelTabs::default();
                tabs.activate(PanelSurface::Kind(RightPanelTab::Files));
                tabs
            },
            file: None,
            add_menu_open: false,
            maximized: false,
            project_id: None,
            workspace_root: None,
            thread_id: None,
            files,
            diff: None,
            terminal,
            browsers: Vec::new(),
            declarative_browser: None,
            pending_declarative_url: None,
            active_browser: None,
            pending_browser_urls: Vec::new(),
            browsers_by_use: Vec::new(),
            parked_titles: Vec::new(),
            preview_handles: None,
            connection: connection.clone(),
            web_panel_connection: connection,
            orbit_tasks,
            environment_id: None,
            owner: None,
            linked_environment: None,
            history_project: None,
            history_hostname: None,
            annotations: None,
            #[cfg(feature = "panel-api")]
            requests_scope: None,
            addons: Arc::from(addons::load_addons()),
            addon_hosts: HashMap::new(),
            parked_web_panels: HashMap::new(),
            #[cfg(feature = "panel-mcp")]
            mcp_project_key: None,
            #[cfg(feature = "panel-mcp")]
            mcp_editor_scope: web_bridge::McpEditorScope::Unresolved,
            #[cfg(feature = "panel-mcp")]
            mcp_legacy_confirm: None,
            #[cfg(feature = "panel-mcp")]
            mcp_legacy_error: None,
            addon_preview_tabs: HashMap::new(),
            #[cfg(feature = "panel-database")]
            database: None,
            task_agent_overlay: None,
            selected_task_id: None,
            pending_open_task_id: None,
            pull_requests_opened: false,
            pr_addon_last_mode: None,
            pending_pr_command: None,
            in_flight_pr_transition: None,
            device: None,
            server_config: None,
            chrome: true,
            surface_visible: false,
        }
    }

    /// Renders only the active surface; the shell owns the tab strip and the card.
    pub fn set_embedded(&mut self, embedded: bool, cx: &mut Context<'_, Self>) {
        self.chrome = !embedded;
        cx.notify();
    }

    /// Loads `url` in browser tab `id` (starting the CEF runtime on first use). A tab whose
    /// browser is not made yet loads it when it is.
    pub fn navigate_browser(&mut self, id: BrowserTabId, url: String, cx: &mut Context<'_, Self>) {
        self.load_browser(id, url, Navigation::User, cx);
    }

    /// Gives new tab `id` of a thread that is not shown the address it loads once its page is
    /// made, for the agent or when the thread shows. Loading now would file it under the shown
    /// thread.
    pub fn queue_browser_url(&mut self, id: BrowserTabId, url: String) {
        self.pending_browser_urls.retain(|(tab, ..)| *tab != id);
        self.pending_browser_urls.push((id, url, Navigation::User));
    }

    /// Loads the saved address of browser tab `id` at startup. Nothing is recorded in the history:
    /// the address is where the page ended up, not something the user opened.
    pub fn restore_browser(&mut self, id: BrowserTabId, url: String, cx: &mut Context<'_, Self>) {
        self.load_browser(id, url, Navigation::Restore, cx);
    }

    fn load_browser(
        &mut self,
        id: BrowserTabId,
        url: String,
        source: Navigation,
        cx: &mut Context<'_, Self>,
    ) {
        if declarative_browser::is_enabled() {
            let owner_key = self.declarative_owner_key();
            if let Some(panel) = &self.declarative_browser {
                panel.update(cx, |p, cx| {
                    p.navigate_tab_with_source(Some(id), &owner_key, url, source, None, cx)
                });
            } else {
                self.pending_browser_urls.retain(|(tab, ..)| *tab != id);
                self.pending_browser_urls.push((id, url.clone(), source));
                self.pending_declarative_url = Some(url);
            }
            return;
        }
        match self.browser(id) {
            Some(browser) => browser.update(cx, |b, cx| match source {
                Navigation::User => b.navigate(url, cx),
                Navigation::Restore => b.restore(url, cx),
            }),
            None => {
                self.pending_browser_urls.retain(|(tab, ..)| *tab != id);
                self.pending_browser_urls.push((id, url, source));
            }
        }
    }

    fn declarative_owner_key(&self) -> String {
        if let Some(thread_id) = &self.thread_id {
            return format!("thread:{thread_id}");
        }
        if let Some(project_id) = &self.project_id {
            return format!("project:{project_id}");
        }
        "default".to_owned()
    }

    fn ensure_declarative_browser(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Entity<declarative_browser::DeclarativeBrowserPanel> {
        if let Some(panel) = &self.declarative_browser {
            return panel.clone();
        }
        let tokens = self.tokens.clone();
        let connection = self.connection.clone();
        let panel = cx.new(|cx| {
            declarative_browser::DeclarativeBrowserPanel::new(
                tokens,
                connection,
                self.card_clip.clone(),
                window,
                cx,
            )
        });
        cx.subscribe_in(
            &panel,
            window,
            |this, _, event: &declarative_browser::DeclarativeBrowserEvent, window, cx| {
                #[cfg(not(feature = "panel-web-toolbar"))]
                let _ = (this, window);
                match event {
                    declarative_browser::DeclarativeBrowserEvent::TitleChanged => {
                        cx.emit(RightPanelEvent::BrowserTitleChanged);
                    }
                    declarative_browser::DeclarativeBrowserEvent::AddressChanged => {
                        cx.emit(RightPanelEvent::BrowserAddressChanged);
                    }
                    declarative_browser::DeclarativeBrowserEvent::NavChanged => {
                        cx.emit(RightPanelEvent::BrowserNavChanged);
                    }
                    declarative_browser::DeclarativeBrowserEvent::OpenTab(request, from) => {
                        cx.emit(RightPanelEvent::OpenBrowserTab {
                            url: request.url.clone(),
                            background: request.background,
                            from: *from,
                        });
                    }
                    declarative_browser::DeclarativeBrowserEvent::Annotation(action) => {
                        cx.emit(RightPanelEvent::Annotation {
                            browser: None,
                            action: action.clone(),
                        });
                    }
                    #[cfg(feature = "panel-web-toolbar")]
                    declarative_browser::DeclarativeBrowserEvent::OpenDatabaseQuery(sql) => {
                        this.open_database_query(sql.clone(), window, cx);
                    }
                    #[cfg(feature = "panel-web-toolbar")]
                    declarative_browser::DeclarativeBrowserEvent::OpenSource { file, line } => {
                        emit_open_source(file, *line, cx);
                    }
                }
            },
        )
        .detach();
        let owner_key = self.declarative_owner_key();
        let thread_id = self.thread_id.clone();
        let project_id = self.project_id.clone();
        let workspace_root = self.workspace_root.clone();
        let environment = self.environment_id.clone();
        let history = (self.history_project.clone(), self.history_hostname.clone());
        let annotations = self.annotations.clone();
        let visible = self.surface_visible && self.tab == RightPanelTab::Browser;
        let preview_handles = self.preview_handles.clone();
        let active_tab = (self.tab == RightPanelTab::Browser)
            .then_some(self.active_browser)
            .flatten();
        let pending_all: Vec<_> = std::mem::take(&mut self.pending_browser_urls);
        let mut pending_for_active = None;
        let mut pending_others = Vec::new();
        for (tab, url, source) in pending_all {
            if Some(tab) == active_tab {
                pending_for_active = Some((url, source));
            } else {
                pending_others.push((tab, url, source));
            }
        }
        let pending_url = pending_for_active.or_else(|| {
            self.pending_declarative_url
                .take()
                .map(|url| (url, Navigation::User))
        });
        panel.update(cx, |p, cx| {
            if let Some(handles) = preview_handles {
                p.set_preview_handles(handles, cx);
            }
            if let Some(environment) = environment {
                p.set_environment(environment, cx);
            }
            p.set_history_context(history.0, history.1, cx);
            if let Some((records, claimers, ready)) = annotations {
                p.sync_annotations(records, claimers, ready, cx);
            }
            p.set_context(owner_key.clone(), thread_id, project_id, workspace_root, cx);
            for (tab, url, source) in pending_others {
                p.queue_tab_url(tab, url, source, cx);
            }
            if let Some(id) = active_tab {
                p.select_tab(id, &owner_key, Some(window), cx);
            }
            p.set_visible(visible, cx);
            if let Some((url, source)) = pending_url {
                p.navigate_tab_with_source(active_tab, &owner_key, url, source, Some(window), cx);
            }
        });
        self.declarative_browser = Some(panel.clone());
        panel
    }

    fn browser(&self, id: BrowserTabId) -> Option<Entity<BrowserPanel>> {
        self.browsers
            .iter()
            .find(|(tab, _)| *tab == id)
            .map(|(_, browser)| browser.clone())
    }

    #[cfg(test)]
    pub(crate) fn browser_handle(
        &self,
        id: BrowserTabId,
        cx: &App,
    ) -> Option<gpui_kit::WeakEntity<BrowserPanel>> {
        if declarative_browser::is_enabled() {
            return self
                .declarative_browser
                .as_ref()
                .and_then(|panel| panel.read(cx).browser_handle_for_test(id));
        }
        self.browser(id).map(|b| b.downgrade())
    }

    #[cfg(test)]
    pub(crate) fn browser_target(&self, id: BrowserTabId, cx: &App) -> Option<String> {
        if declarative_browser::is_enabled() {
            return self
                .declarative_browser
                .as_ref()
                .and_then(|panel| panel.read(cx).browser_target_for_test(id, cx));
        }
        self.browser(id).map(|b| b.read(cx).target_url().to_owned())
    }

    /// The browser tab that shows, or showed last.
    fn active_browser_entity(&self) -> Option<Entity<BrowserPanel>> {
        self.active_browser.and_then(|id| self.browser(id))
    }

    /// Browser tab `id`'s title for the tab strip (`surfaceTitle`).
    pub fn browser_tab_title(&self, id: BrowserTabId, cx: &App) -> String {
        if declarative_browser::is_enabled() {
            if let Some(panel) = &self.declarative_browser
                && let Some(title) = panel.read(cx).tab_title(id, cx)
            {
                return title;
            }
            return self
                .pending_browser_urls
                .iter()
                .find(|(tab, ..)| *tab == id)
                .map_or_else(
                    || conn_state::browser_tab_title("", ""),
                    |(_, url, _)| conn_state::browser_tab_title("", url),
                );
        }
        if let Some((_, title)) = self.parked_titles.iter().find(|(tab, _)| *tab == id) {
            return title.clone();
        }
        match self.browser(id) {
            Some(browser) => browser.read(cx).tab_title(),
            None => self
                .pending_browser_urls
                .iter()
                .find(|(tab, ..)| *tab == id)
                .map_or_else(
                    || conn_state::browser_tab_title("", ""),
                    |(_, url, _)| conn_state::browser_tab_title("", url),
                ),
        }
    }

    /// Makes browser tab `id`'s browser with what every tab shares, and loads its pending
    /// address. Needs the window, so it runs while rendering.
    fn ensure_browser(
        &mut self,
        id: BrowserTabId,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Entity<BrowserPanel> {
        if let Some(browser) = self.browser(id) {
            return browser;
        }
        let tokens = self.tokens.clone();
        let connection = self.connection.clone();
        let browser =
            cx.new(|cx| BrowserPanel::new(tokens, connection, self.card_clip.clone(), window, cx));
        cx.subscribe(
            &browser,
            move |_, _, action: &annotations::AnnotationAction, cx| {
                cx.emit(RightPanelEvent::Annotation {
                    browser: Some(id),
                    action: action.clone(),
                });
            },
        )
        .detach();
        cx.subscribe(
            &browser,
            move |_, _, event: &BrowserTabEvent, cx| match event {
                BrowserTabEvent::TitleChanged => cx.emit(RightPanelEvent::BrowserTitleChanged),
                BrowserTabEvent::AddressChanged => cx.emit(RightPanelEvent::BrowserAddressChanged),
                BrowserTabEvent::NavChanged => cx.emit(RightPanelEvent::BrowserNavChanged),
                BrowserTabEvent::OpenTab(request) => cx.emit(RightPanelEvent::OpenBrowserTab {
                    url: request.url.clone(),
                    background: request.background,
                    from: Some(id),
                }),
            },
        )
        .detach();
        // "Open in Database" on a query of the debug bar.
        #[cfg(feature = "panel-web-toolbar")]
        {
            let toolbar = browser.read(cx).laravel_toolbar();
            cx.subscribe_in(
                &toolbar,
                window,
                |this, _, event: &WebToolbarEvent, window, cx| match event {
                    WebToolbarEvent::OpenQuery(sql) => {
                        this.open_database_query(sql.clone(), window, cx);
                    }
                    WebToolbarEvent::OpenSource { file, line } => {
                        emit_open_source(file, *line, cx);
                    }
                },
            )
            .detach();
        }
        let (project, root) = (self.project_id.clone(), self.workspace_root.clone());
        let environment = self.environment_id.clone();
        let history = (self.history_project.clone(), self.history_hostname.clone());
        let annotations = self.annotations.clone();
        let host_handle = self
            .preview_handles
            .as_ref()
            .map(|handles| handles.get_or_create(id));
        let pending = self
            .pending_browser_urls
            .iter()
            .position(|(tab, ..)| *tab == id)
            .map(|index| self.pending_browser_urls.remove(index));
        browser.update(cx, |b, cx| {
            if let Some(handle) = host_handle {
                b.set_host_handle(handle);
            }
            b.set_project(project, cx);
            b.set_workspace_root(root, cx);
            if let Some(environment) = environment {
                b.set_environment(environment, cx);
            }
            // Before the pending address: opening it records the visit under the project.
            b.set_history_context(history.0, history.1, cx);
            if let Some((records, claimers, ready)) = annotations {
                b.sync_annotations(records, claimers, ready, cx);
            }
            match pending {
                Some((_, url, Navigation::User)) => b.navigate(url, cx),
                Some((_, url, Navigation::Restore)) => b.restore(url, cx),
                None => {}
            }
        });
        self.parked_titles.retain(|(tab, _)| *tab != id);
        self.browsers.push((id, browser.clone()));
        // The newest browser is the last the cap closes.
        self.browsers_by_use.retain(|tab| *tab != id);
        self.browsers_by_use.push(id);
        self.sync_surface_visibility(cx);
        browser
    }

    /// Closes the least recently shown hidden browsers beyond [`MAX_PARKED_BROWSERS`]. Their
    /// tabs stay with address and title, and load again when shown. This bounds the Chromium
    /// views of tabs left open in threads the user moved on from, or that went away.
    fn evict_parked_browsers(&mut self, cx: &App) {
        let shown = self.shown_browser();
        let parked = self
            .browsers_by_use
            .iter()
            .filter(|id| Some(**id) != shown)
            .count();
        let over = parked.saturating_sub(MAX_PARKED_BROWSERS);
        let evicted: Vec<BrowserTabId> = self
            .browsers_by_use
            .iter()
            .copied()
            .filter(|id| Some(*id) != shown)
            .take(over)
            .collect();
        for id in evicted {
            self.browsers_by_use.retain(|tab| *tab != id);
            let Some(index) = self.browsers.iter().position(|(tab, _)| *tab == id) else {
                continue;
            };
            let (_, browser) = self.browsers.remove(index);
            let page = browser.read(cx);
            let (url, title) = (page.page_url(), page.tab_title());
            // Dropping the last handle releases its frame and closes its Chromium view.
            drop(browser);
            self.pending_browser_urls.retain(|(tab, ..)| *tab != id);
            // `url` is where the page ended up, so it comes back as a restore, never a visit.
            self.pending_browser_urls
                .push((id, url, Navigation::Restore));
            self.parked_titles.push((id, title));
        }
    }

    /// The browser tab on screen, if one is.
    fn shown_browser(&self) -> Option<BrowserTabId> {
        (self.surface_visible && self.tab == RightPanelTab::Browser)
            .then_some(self.active_browser)
            .flatten()
    }

    /// Drops a closed browser tab's browser and its pending address. Only that tab: the shell
    /// can hold tabs this panel has not shown yet (a background tab), and their addresses stay.
    /// Dropping the browser releases its last frame and closes its Chromium view.
    fn drop_browser(&mut self, surface: &PanelSurface, cx: &mut Context<'_, Self>) {
        let PanelSurface::Browser(closed) = *surface else {
            return;
        };
        if let Some(panel) = &self.declarative_browser {
            panel.update(cx, |p, cx| p.close_tab(closed, cx));
        }
        self.browsers.retain(|(id, _)| *id != closed);
        self.pending_browser_urls.retain(|(id, ..)| *id != closed);
        self.browsers_by_use.retain(|id| *id != closed);
        self.parked_titles.retain(|(id, _)| *id != closed);
        if self.active_browser == Some(closed) {
            self.active_browser = None;
        }
    }

    /// Materializes browser tab `id` for `preview_host` (routing to [`DeclarativeBrowserPanel`]
    /// when `CONN_DECLARATIVE_BROWSER` is enabled, otherwise to [`BrowserPanel`]).
    pub(crate) fn host_preview_tab(
        &mut self,
        id: BrowserTabId,
        owner_key: Option<String>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if declarative_browser::is_enabled() {
            let owner_key = owner_key.unwrap_or_else(|| self.declarative_owner_key());
            let pending = self
                .pending_browser_urls
                .iter()
                .position(|(tab, ..)| *tab == id)
                .map(|idx| {
                    let (_, url, source) = self.pending_browser_urls.remove(idx);
                    (url, source)
                });
            let panel = self.ensure_declarative_browser(window, cx);
            panel.update(cx, |p, cx| {
                if let Some((url, source)) = pending {
                    p.queue_tab_url(id, url, source, cx);
                }
                let _ = p.materialize_tab(id, &owner_key, None, window, cx);
            });
            return;
        }
        let _ = self.host_browser(id, window, cx);
    }

    /// Navigates browser tab `id` for `preview_host` (e.g. an adopted desktop tab opened by
    /// `panel_open(panel: "browser", url: ...)`).
    pub(crate) fn navigate_preview_tab(
        &mut self,
        id: BrowserTabId,
        owner_key: Option<String>,
        url: String,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if declarative_browser::is_enabled() {
            let owner_key = owner_key.unwrap_or_else(|| self.declarative_owner_key());
            let panel = self.ensure_declarative_browser(window, cx);
            panel.update(cx, |p, cx| {
                p.navigate_tab(Some(id), &owner_key, url, Some(window), cx);
                let _ = p.materialize_tab(id, &owner_key, None, window, cx);
            });
            return;
        }
        self.navigate_browser(id, url, cx);
    }

    /// Refreshes the active declarative browser surface after an inbound `preview_host` operation.
    pub(crate) fn sync_preview_tab(
        &mut self,
        id: BrowserTabId,
        navigated_url: Option<String>,
        cx: &mut Context<'_, Self>,
    ) {
        if declarative_browser::is_enabled()
            && let Some(panel) = &self.declarative_browser
        {
            panel.update(cx, |p, cx| p.handle_agent_sync_tab(id, navigated_url, cx));
        }
    }

    /// Syncs an inbound `preview_host` `setColorScheme` command onto the declarative browser tab.
    pub(crate) fn set_preview_color_scheme(
        &mut self,
        id: BrowserTabId,
        scheme: &str,
        cx: &mut Context<'_, Self>,
    ) {
        if declarative_browser::is_enabled()
            && let Some(panel) = &self.declarative_browser
        {
            panel.update(cx, |p, cx| p.handle_agent_color_scheme(id, scheme, cx));
        }
    }

    /// Browser tab `id`'s browser for an agent. A tab whose browser the cap closed gets a new one
    /// loading its saved address, as showing it does, and makes its page even while hidden so
    /// the command can reach it. The page's size is the other browsers' (they all fill the same
    /// panel area), else a default.
    pub(crate) fn host_browser(
        &mut self,
        id: BrowserTabId,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Entity<BrowserPanel> {
        if declarative_browser::is_enabled() {
            let owner_key = self.declarative_owner_key();
            let pending = self
                .pending_browser_urls
                .iter()
                .position(|(tab, ..)| *tab == id)
                .map(|idx| {
                    let (_, url, source) = self.pending_browser_urls.remove(idx);
                    (url, source)
                });
            let panel = self.ensure_declarative_browser(window, cx);
            if let Some(browser) = panel.update(cx, |p, cx| {
                if let Some((url, source)) = pending {
                    p.queue_tab_url(id, url, source, cx);
                }
                p.materialize_tab(id, &owner_key, None, window, cx)
            }) {
                return browser;
            }
        }
        // Every browser fills the same panel area, so a live one's bounds fit the new page.
        let bounds = self
            .browsers
            .iter()
            .find_map(|(_, browser)| browser.read(cx).web_bounds())
            .or(Some(conn_web::Rect {
                x: 0.0,
                y: 0.0,
                width: 900.0,
                height: 700.0,
            }));
        let browser = self.ensure_browser(id, window, cx);
        browser.update(cx, |b, cx| b.make_view_while_hidden(bounds, cx));
        browser
    }

    /// Browser tab `id`'s browser for the automation hook. `id` is a tab of the shown thread, so
    /// another thread's page is never the one acted on; none means that thread has no browser
    /// tab.
    #[cfg(feature = "automation")]
    fn automation_browser(
        &mut self,
        id: Option<BrowserTabId>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Result<Entity<BrowserPanel>, String> {
        let id = id.ok_or_else(|| NO_BROWSER_TAB.to_owned())?;
        if declarative_browser::is_enabled() {
            let owner_key = self.declarative_owner_key();
            let panel = self.ensure_declarative_browser(window, cx);
            return panel
                .update(cx, |p, cx| {
                    p.materialize_tab(id, &owner_key, None, window, cx)
                })
                .ok_or_else(|| NO_BROWSER_TAB.to_owned());
        }
        if let Some(browser) = self.browser(id) {
            return Ok(browser);
        }
        Ok(self.host_browser(id, window, cx))
    }

    /// Shares the handles the preview host reads each tab's page through. Browsers made from now
    /// on, and the ones that exist, use them.
    pub(crate) fn set_preview_handles(
        &mut self,
        handles: Arc<crate::preview_host::Handles>,
        cx: &mut Context<'_, Self>,
    ) {
        if declarative_browser::is_enabled() {
            if let Some(panel) = &self.declarative_browser {
                let handles_for_panel = Arc::clone(&handles);
                panel.update(cx, |p, cx| p.set_preview_handles(handles_for_panel, cx));
            }
        } else {
            for (id, browser) in &self.browsers {
                let handle = handles.get_or_create(*id);
                browser.update(cx, |b, _| b.set_host_handle(handle));
            }
        }
        self.preview_handles = Some(handles);
        let mounted: Vec<String> = self.addon_preview_tabs.keys().cloned().collect();
        for id in mounted {
            self.attach_addon_preview(&id, cx);
        }
    }

    /// The address and title browser tab `id` shows, or will show once its browser exists.
    pub(crate) fn browser_tab_facts(&self, id: BrowserTabId, cx: &App) -> (String, String) {
        if declarative_browser::is_enabled() {
            let url = self.browser_address(id, cx).unwrap_or_default();
            return (url, self.browser_tab_title(id, cx));
        }
        let url = match self.browser(id) {
            Some(browser) => browser.read(cx).page_url(),
            None => self
                .pending_browser_urls
                .iter()
                .find(|(tab, ..)| *tab == id)
                .map(|(_, url, _)| url.clone())
                .unwrap_or_default(),
        };
        (url, self.browser_tab_title(id, cx))
    }

    /// Diagnostic state of browser tab `id`.
    #[cfg(feature = "automation")]
    pub fn browser_state(
        &mut self,
        id: Option<BrowserTabId>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Result<serde_json::Value, String> {
        let mut state = self
            .automation_browser(id, window, cx)?
            .read(cx)
            .automation_state();
        if let Some(object) = state.as_object_mut() {
            let tab_count = if declarative_browser::is_enabled() {
                self.declarative_browser
                    .as_ref()
                    .map_or(0, |panel| panel.read(cx).surface_count())
            } else {
                self.browsers.len()
            };
            object.insert("tabCount".into(), tab_count.into());
        }
        Ok(state)
    }

    /// Browser tab `id`'s page title (empty before a page loads).
    #[cfg(feature = "automation")]
    pub fn browser_title(
        &mut self,
        id: Option<BrowserTabId>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Result<String, String> {
        Ok(self.automation_browser(id, window, cx)?.read(cx).title())
    }

    #[cfg(feature = "automation")]
    pub fn browser_preview_eval(
        &mut self,
        id: Option<BrowserTabId>,
        expression: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Result<tokio::sync::oneshot::Receiver<Result<serde_json::Value, String>>, String> {
        self.automation_browser(id, window, cx)?
            .update(cx, |b, _| b.start_preview_eval(expression))
    }

    #[cfg(feature = "automation")]
    pub fn browser_preview_call(
        &mut self,
        id: Option<BrowserTabId>,
        op: &str,
        params: &serde_json::Value,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Result<tokio::sync::oneshot::Receiver<Result<serde_json::Value, String>>, String> {
        self.automation_browser(id, window, cx)?
            .update(cx, |b, _| b.start_preview_call(op, params))
    }

    #[cfg(feature = "automation")]
    pub fn browser_screenshot(
        &mut self,
        id: Option<BrowserTabId>,
        path: &std::path::Path,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Result<serde_json::Value, String> {
        self.automation_browser(id, window, cx)?
            .read(cx)
            .save_browser_screenshot(path)
    }

    /// Places an agent-provided SQL query in the Database editor without executing it.
    /// Shows `surface` with the panel visible or not, in that order: the surface it leaves and
    /// the one it picks see the new visibility, so a closed panel's browser runs no script.
    pub fn show_surface(
        &mut self,
        surface: &PanelSurface,
        visible: bool,
        cx: &mut Context<'_, Self>,
    ) {
        self.surface_visible = visible;
        self.set_surface(surface, cx);
        self.sync_surface_visibility(cx);
    }

    /// Returns the shared list of discovered web-panel add-ons.
    pub(crate) fn addons_arc(&self) -> Arc<[addons::PanelAddon]> {
        Arc::clone(&self.addons)
    }

    /// Replaces the discovered add-on list live (for example, on Orbit panel sync or
    /// `panel_list_tools` re-scan).
    pub(crate) fn set_addons(
        &mut self,
        addons: Arc<[addons::PanelAddon]>,
        cx: &mut Context<'_, Self>,
    ) {
        let previous = std::mem::replace(&mut self.addons, addons);
        let unchanged = |id: &str| {
            previous
                .iter()
                .find(|addon| addon.manifest.id == id)
                .zip(self.addons.iter().find(|addon| addon.manifest.id == id))
                .is_some_and(|(prev, next)| prev.same_host(next))
        };
        self.addon_hosts.retain(|id, _| unchanged(id));
        self.parked_web_panels.retain(|_, pages| {
            pages.retain(|tab, _| !matches!(tab, RightPanelTab::Addon(id) if !unchanged(id)));
            !pages.is_empty()
        });
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn set_addons_for_test(&mut self, addons: Arc<[addons::PanelAddon]>) {
        self.addons = addons;
    }

    /// Stands in for add-on `id`'s mounted panel moving to `url`, by a load or a `pushState`.
    #[cfg(test)]
    pub(crate) fn addon_address_changed_for_test(&self, id: &str, url: &str, cx: &mut App) {
        if let Some(host) = self.addon_hosts.get(id) {
            host.update(cx, |host, cx| host.address_changed_for_test(url, cx));
        }
    }

    pub(crate) fn addon_mounted(&self, id: &str) -> bool {
        self.addon_hosts.contains_key(id)
    }

    /// Plans the right-panel tab, any in-flight PR transition to await, and any prerequisite
    /// WebMCP transition command for an agent tool call targeting `pull-request-addon` on the
    /// shown thread.
    ///
    /// Updates `pr_addon_last_mode` and consumes any queued `pending_pr_command` up front so the
    /// subsequent tab selection does not fire a competing mode transition, and returns:
    /// - the `RightPanelTab` to show,
    /// - any already-dispatched PR transition receiver still in flight, and
    /// - any prerequisite `(tool, args)` that the caller must await to completion before invoking
    ///   `tool_name`.
    pub(crate) fn plan_pr_agent_tool(
        &mut self,
        tool_name: &str,
        active_surface_is_inbox: bool,
    ) -> (
        RightPanelTab,
        Option<tokio::sync::watch::Receiver<bool>>,
        Option<(&'static str, serde_json::Value)>,
    ) {
        let in_flight = self
            .in_flight_pr_transition
            .clone()
            .filter(|rx| !*rx.borrow());
        match tool_name {
            "open_inbox" => {
                self.pr_addon_last_mode = Some(PrAddonMode::Inbox);
                self.pending_pr_command = None;
                (RightPanelTab::PullRequests, in_flight, None)
            }
            "get_pr_state" | "refresh_pr" => {
                if active_surface_is_inbox {
                    let prereq = match self.pending_pr_command.take() {
                        Some(("open_inbox", args)) => Some(("open_inbox", args)),
                        _ if self.pr_addon_last_mode != Some(PrAddonMode::Inbox) => {
                            Some(("open_inbox", serde_json::json!({})))
                        }
                        _ => None,
                    };
                    self.pr_addon_last_mode = Some(PrAddonMode::Inbox);
                    (RightPanelTab::PullRequests, in_flight, prereq)
                } else {
                    let pending = self.pending_pr_command.take();
                    let mounted = self.addon_mounted(addons::PULL_REQUEST_ADDON_ID);
                    let prereq = match pending {
                        Some(("open_pull_request", args)) => Some(("open_pull_request", args)),
                        Some(("open_detail", args)) if mounted => Some(("open_detail", args)),
                        _ if mounted && self.pr_addon_last_mode != Some(PrAddonMode::Detail) => {
                            Some(("open_detail", serde_json::json!({})))
                        }
                        _ => None,
                    };
                    self.pr_addon_last_mode = Some(PrAddonMode::Detail);
                    (RightPanelTab::PullRequest, in_flight, prereq)
                }
            }
            _ => {
                self.pr_addon_last_mode = Some(PrAddonMode::Detail);
                self.pending_pr_command = None;
                (RightPanelTab::PullRequest, in_flight, None)
            }
        }
    }

    pub(crate) fn track_pr_transition(&mut self, done_rx: tokio::sync::watch::Receiver<bool>) {
        self.in_flight_pr_transition = Some(done_rx);
    }

    pub(crate) fn clear_pr_addon_last_mode_if(
        &mut self,
        owner: &conn_state::PanelOwner,
        expected: PrAddonMode,
    ) {
        if self.owner.as_ref() == Some(owner) && self.pr_addon_last_mode == Some(expected) {
            self.pr_addon_last_mode = None;
        }
    }

    pub(crate) fn flush_pending_pr_command(
        &mut self,
        host: &Entity<web_panel::WebPanelHost>,
        cx: &mut Context<'_, Self>,
    ) {
        if let Some((tool, args)) = self.pending_pr_command.take() {
            let (done_tx, done_rx) = tokio::sync::watch::channel(false);
            self.in_flight_pr_transition = Some(done_rx);
            host.update(cx, |panel, cx| {
                let rx = panel.invoke_tool_with(
                    tool,
                    args,
                    web_panel::TOOL_CALL_TIMEOUT,
                    web_panel::ToolCallContextScope::Any,
                    cx,
                );
                cx.spawn(async move |_, _| {
                    let _ = rx.await;
                    let _ = done_tx.send(true);
                })
                .detach();
            });
        }
    }

    /// Syncs the shell's per-owner open tab list into this panel so surface cleanup (such as
    /// keeping `pull-request-addon` alive only while another PR tab remains open) inspects the
    /// active owner's tabs rather than tabs accumulated from previous threads.
    pub(crate) fn set_tabs(&mut self, tabs: RightPanelTabs) {
        self.tabs = tabs;
    }

    #[cfg(test)]
    pub(crate) fn addon_mounted_for_test(&self, id: &str) -> bool {
        self.addon_hosts.contains_key(id)
    }

    #[cfg(test)]
    pub(crate) fn addon_host_for_test(&self, id: &str) -> Option<Entity<web_panel::WebPanelHost>> {
        self.addon_hosts.get(id).cloned()
    }

    #[cfg(test)]
    pub(crate) fn parked_addon_host_for_test(
        &self,
        owner: &conn_state::PanelOwner,
        id: &str,
    ) -> Option<Entity<web_panel::WebPanelHost>> {
        self.parked_web_panels
            .get(owner)
            .and_then(|pages| pages.get(&RightPanelTab::Addon(id.to_owned())))
            .cloned()
    }

    #[cfg(test)]
    pub(crate) fn owner_addon_host_for_test(
        &self,
        owner: &conn_state::PanelOwner,
        id: &str,
    ) -> Option<Entity<web_panel::WebPanelHost>> {
        if self.owner.as_ref() == Some(owner) {
            self.addon_hosts.get(id).cloned()
        } else {
            self.parked_web_panels
                .get(owner)?
                .get(&RightPanelTab::Addon(id.to_owned()))
                .cloned()
        }
    }

    /// Reloads a mounted web-panel add-on in place if open.
    pub(crate) fn reload_addon(&mut self, id: &str, cx: &mut Context<'_, Self>) {
        if let Some(host) = self.addon_hosts.get(id) {
            host.update(cx, |panel, cx| panel.reload(cx));
        }
    }

    fn web_panel_context(&self) -> web_panel::WebPanelContext {
        let owner_key = self
            .owner
            .as_ref()
            .map(|owner| format!("{}:{}", owner.environment, owner.thread))
            .or_else(|| self.thread_id.clone())
            .or_else(|| self.project_id.as_ref().map(|id| format!("project:{id}")))
            .unwrap_or_else(|| "standalone".to_owned());
        web_panel::WebPanelContext {
            #[cfg(feature = "panel-api")]
            requests_scope: self.requests_scope.clone(),
            owner_key,
            thread_id: self.thread_id.clone(),
            project_id: self.project_id.clone(),
            workspace_root: self.workspace_root.clone(),
            settings: None,
        }
    }

    fn web_panel_context_for_addon(&self, id: &str) -> web_panel::WebPanelContext {
        let mut context = self.web_panel_context();
        #[cfg(feature = "panel-mcp")]
        if id == addons::MCP_ADDON_ID {
            context.project_id = self.mcp_project_key.clone();
            if !matches!(self.mcp_editor_scope, McpEditorScope::Project(_))
                || self.linked_environment.is_some()
            {
                context.workspace_root = None;
            }
        }
        context.settings =
            addons::find_addon(id, &self.addons).and_then(|a| a.manifest.settings.clone());
        context
    }

    fn sync_web_panel_contexts(&self, cx: &mut Context<'_, Self>) {
        for (id, host) in &self.addon_hosts {
            let ctx_copy = self.web_panel_context_for_addon(id);
            let serving = self.addon_serving_tab(id);
            host.update(cx, |host, cx| {
                host.set_context(ctx_copy, cx);
                host.set_serving_tab(serving, cx);
                #[cfg(feature = "panel-mcp")]
                host.bind_mcp_editor(
                    &self.mcp_editor_scope,
                    self.linked_environment.is_some(),
                    self.owner.as_ref().map(|o| o.environment.as_str()),
                );
            });
        }
    }

    /// The desktop tab of add-on `id`'s panel in the shown thread: used by its own agent.
    fn addon_serving_tab(&self, id: &str) -> Option<BrowserTabId> {
        self.owner
            .as_ref()
            .map(|owner| crate::preview_host::panel_tab_id(owner, id))
    }

    /// Sets the desktop tabs of each add-on's panel (one per thread that holds it) and hands
    /// their handles to the mounted panels.
    pub(crate) fn set_addon_preview_tabs(
        &mut self,
        tabs: HashMap<String, Vec<BrowserTabId>>,
        cx: &mut Context<'_, Self>,
    ) {
        if self.addon_preview_tabs == tabs {
            return;
        }
        let ids: HashSet<String> = self
            .addon_preview_tabs
            .keys()
            .chain(tabs.keys())
            .cloned()
            .collect();
        self.addon_preview_tabs = tabs;
        for id in ids {
            self.attach_addon_preview(&id, cx);
        }
    }

    /// Gives add-on `id`'s mounted panel the handles of its desktop tabs.
    fn attach_addon_preview(&self, id: &str, cx: &mut Context<'_, Self>) {
        let Some(handles) = &self.preview_handles else {
            return;
        };
        let Some(addon) = self.addons.iter().find(|addon| addon.manifest.id == id) else {
            return;
        };
        let registered = self.addon_preview_tabs.get(id);
        let attach = |owner: &conn_state::PanelOwner,
                      host: &Entity<web_panel::WebPanelHost>,
                      cx: &mut Context<'_, Self>| {
            let tab = crate::preview_host::panel_tab_id(owner, id);
            let tabs = registered
                .filter(|tabs| tabs.contains(&tab))
                .map(|_| (tab, handles.get_or_create(tab)))
                .into_iter()
                .collect();
            host.update(cx, |page, cx| {
                page.set_preview_handles(tabs, addon.preview_policy(None), cx)
            });
        };
        if let (Some(owner), Some(host)) = (&self.owner, self.addon_hosts.get(id)) {
            attach(owner, host, cx);
        }
        let tab = RightPanelTab::Addon(id.to_owned());
        for (owner, pages) in &self.parked_web_panels {
            if let Some(host) = pages.get(&tab) {
                attach(owner, host, cx);
            }
        }
    }

    /// The resting URL, allowed origin and title of this owner's panel. A loopback panel
    /// gets its own origin when it mounts.
    pub(crate) fn addon_preview_facts(
        &self,
        owner: &conn_state::PanelOwner,
        id: &str,
        cx: &App,
    ) -> Option<(String, Option<String>, String)> {
        let host = if self.owner.as_ref() == Some(owner) {
            self.addon_hosts.get(id)
        } else {
            self.parked_web_panels
                .get(owner)
                .and_then(|pages| pages.get(&RightPanelTab::Addon(id.to_owned())))
        };
        if let Some(host) = host {
            let host = host.read(cx);
            return Some((
                host.resting_url(),
                host.origin(),
                host.preview_title().to_owned(),
            ));
        }
        let addon = self.addons.iter().find(|addon| addon.manifest.id == id)?;
        let url = addon.external_url().unwrap_or_default();
        let origin = addons::origin_of_url(&url);
        Some((url, origin, format!("{} (panel)", addon.manifest.name)))
    }

    /// Returns live WebMCP tools reported by mounted web-panel add-on hosts for `owner` (or the
    /// active owner when `None`).
    #[must_use]
    pub(crate) fn live_addon_tools(
        &self,
        owner: Option<&conn_state::PanelOwner>,
        cx: &App,
    ) -> HashMap<String, Vec<addons::PanelAddonTool>> {
        let mut out = HashMap::new();
        let use_active = owner.is_none() || owner == self.owner.as_ref();
        if use_active {
            for (id, host) in &self.addon_hosts {
                if let Some(tools) = host.read(cx).live_tools() {
                    out.insert(id.clone(), tools.to_vec());
                }
            }
        } else if let Some(owner) = owner
            && let Some(pages) = self.parked_web_panels.get(owner)
        {
            for (tab, host) in pages {
                if let RightPanelTab::Addon(id) = tab
                    && let Some(tools) = host.read(cx).live_tools()
                {
                    out.insert(id.clone(), tools.to_vec());
                }
            }
        }
        out
    }

    /// Lazily mounts a [`web_panel::WebPanelHost`] for discovered add-on `id` on first activation.
    fn ensure_addon_host(
        &mut self,
        id: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Option<Entity<web_panel::WebPanelHost>> {
        if let Some(host) = self.addon_hosts.get(id) {
            return Some(host.clone());
        }
        let addon = self.addons.iter().find(|a| a.manifest.id == id)?.clone();
        let tokens = self.tokens.clone();
        let context = self.web_panel_context_for_addon(id);
        let config = web_panel::WebPanelConfig::for_addon(&addon);
        let connection = self.web_panel_connection.clone();
        let orbit_tasks = Arc::clone(&self.orbit_tasks);
        let host = cx.new(|cx| {
            web_panel::WebPanelHost::new_with_host_runtime(
                config,
                tokens,
                context,
                connection,
                Some(orbit_tasks),
                self.card_clip.clone(),
                window,
                cx,
            )
        });
        let visible = self.surface_visible
            && !(id == addons::TASKS_ADDON_ID && self.task_agent_overlay.is_some())
            && (matches!(&self.tab, RightPanelTab::Addon(active_id) if active_id == id)
                || (self.tab == RightPanelTab::Api && id == addons::API_CLIENT_ADDON_ID)
                || (self.tab == RightPanelTab::Mcp && id == addons::MCP_ADDON_ID)
                || (self.tab == RightPanelTab::LinkedItems && id == addons::LINKED_ITEMS_ADDON_ID)
                || (self.tab == RightPanelTab::Tasks && id == addons::TASKS_ADDON_ID)
                || (id == addons::PULL_REQUEST_ADDON_ID
                    && matches!(
                        self.tab,
                        RightPanelTab::PullRequest | RightPanelTab::PullRequests
                    )));
        let serving = self.addon_serving_tab(id);
        let environment_id = self.environment_id.clone();
        host.update(cx, |panel, cx| {
            #[cfg(feature = "panel-mcp")]
            panel.bind_mcp_editor(
                &self.mcp_editor_scope,
                self.linked_environment.is_some(),
                self.owner.as_ref().map(|o| o.environment.as_str()),
            );
            if let Some(environment_id) = environment_id {
                panel.set_environment(environment_id, cx);
            }
            panel.set_visible(visible, cx);
            panel.set_serving_tab(serving, cx);
        });
        self.subscribe_panel_events(&host, self.owner.clone(), id.to_owned(), window, cx);
        self.addon_hosts.insert(id.to_owned(), host.clone());
        self.attach_addon_preview(id, cx);
        Some(host)
    }

    fn subscribe_panel_events(
        &self,
        host: &Entity<web_panel::WebPanelHost>,
        owner: Option<conn_state::PanelOwner>,
        addon_id: String,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        cx.subscribe_in(
            host,
            window,
            move |this, _, event: &web_panel::WebPanelEvent, window, cx| match event {
                web_panel::WebPanelEvent::CallsFinished => this.trim_parked_web_panels(cx),
                web_panel::WebPanelEvent::PageChanged => {
                    cx.emit(RightPanelEvent::BrowserNavChanged)
                }
                web_panel::WebPanelEvent::FocusRequested => {
                    cx.emit(RightPanelEvent::FocusAddonPanel {
                        owner: owner.clone(),
                        addon_id: addon_id.clone(),
                    });
                }
                #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
                web_panel::WebPanelEvent::OpenQuery(sql) => {
                    this.open_database_query(sql.clone(), window, cx);
                }
                #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
                web_panel::WebPanelEvent::OpenSource { file, line } => {
                    emit_open_source(file, *line, cx);
                }
                web_panel::WebPanelEvent::OpenTab { url, background } => {
                    let _ = window;
                    cx.emit(RightPanelEvent::OpenPanelBrowserTab {
                        owner: owner.clone(),
                        url: url.clone(),
                        background: *background,
                    });
                }
                web_panel::WebPanelEvent::HostAction(action) => {
                    let _ = window;
                    this.handle_web_panel_host_action(owner.clone(), action, cx);
                }
            },
        )
        .detach();
    }

    /// Runs one MCP add-on tool for a legacy MCP action: the legacy 90 s window, and a call that
    /// waits for a cold page runs only in the thread and project it was made in.
    #[cfg(feature = "panel-mcp")]
    pub(crate) fn invoke_mcp_addon_tool(
        &mut self,
        tool: &str,
        args: serde_json::Value,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> tokio::sync::oneshot::Receiver<Result<serde_json::Value, String>> {
        const LEGACY_MCP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(90);
        let Some(host) = self.ensure_addon_host(addons::MCP_ADDON_ID, window, cx) else {
            let (tx, rx) = tokio::sync::oneshot::channel();
            let _ = tx.send(Err(format!(
                "Add-on panel '{}' is not installed.",
                addons::MCP_ADDON_ID
            )));
            return rx;
        };
        host.update(cx, |panel, cx| {
            panel.make_page_for_agent(cx);
            panel.invoke_tool_with(
                tool,
                args,
                LEGACY_MCP_TIMEOUT,
                web_panel::ToolCallContextScope::Bound,
                cx,
            )
        })
    }

    /// Tells the MCP add-on page, one way, that Conn could not prepare `tool` and called
    /// nothing. The text is fixed: no arguments, server details or error text reach the page.
    #[cfg(feature = "panel-mcp")]
    pub(crate) fn report_mcp_addon_preparation_failure(
        &mut self,
        tool: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if let Some(host) = self.ensure_addon_host(addons::MCP_ADDON_ID, window, cx) {
            host.update(cx, |panel, cx| {
                panel.make_page_for_agent(cx);
                panel.report_tool_error(tool, MCP_PREPARATION_FAILURE, cx);
            });
        }
    }

    /// Runs one MCP add-on tool for `owner`'s thread through that thread's own page: the shown
    /// page when `owner` is shown, else its page kept hidden in `context`. Nothing is selected,
    /// focused or shown, and the shown thread's page is never used for another thread.
    #[cfg(feature = "panel-mcp")]
    #[expect(
        clippy::too_many_arguments,
        reason = "the owner, its page context and the call travel together from one caller"
    )]
    pub(crate) fn invoke_owner_mcp_tool(
        &mut self,
        owner: &conn_state::PanelOwner,
        context: web_panel::WebPanelContext,
        tool: &str,
        args: serde_json::Value,
        timeout: std::time::Duration,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> tokio::sync::oneshot::Receiver<Result<serde_json::Value, String>> {
        match self.ensure_owner_web_panel(
            owner,
            &RightPanelTab::Addon(addons::MCP_ADDON_ID.into()),
            context,
            window,
            cx,
        ) {
            Ok(host) => host.update(cx, |panel, cx| {
                panel.make_page_for_agent(cx);
                panel.invoke_tool_with(
                    tool,
                    args,
                    timeout,
                    web_panel::ToolCallContextScope::Bound,
                    cx,
                )
            }),
            Err(error) => {
                let (tx, rx) = tokio::sync::oneshot::channel();
                let _ = tx.send(Err(error));
                rx
            }
        }
    }

    /// As [`Self::report_mcp_addon_preparation_failure`], on `owner`'s own MCP page.
    #[cfg(feature = "panel-mcp")]
    pub(crate) fn report_owner_mcp_preparation_failure(
        &mut self,
        owner: &conn_state::PanelOwner,
        context: web_panel::WebPanelContext,
        tool: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if let Ok(host) = self.ensure_owner_web_panel(
            owner,
            &RightPanelTab::Addon(addons::MCP_ADDON_ID.into()),
            context,
            window,
            cx,
        ) {
            host.update(cx, |panel, cx| {
                panel.report_tool_error(tool, MCP_PREPARATION_FAILURE, cx);
            });
        }
    }

    /// Gets the same page that will be rendered when the user opens this owner's panel.
    pub(crate) fn ensure_owner_web_panel(
        &mut self,
        owner: &conn_state::PanelOwner,
        tab: &RightPanelTab,
        context: web_panel::WebPanelContext,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Result<Entity<web_panel::WebPanelHost>, String> {
        let shown = self.owner.as_ref() == Some(owner);
        let config = match tab {
            RightPanelTab::Addon(id) => {
                let missing = || format!("Add-on panel '{id}' is not installed.");
                if shown {
                    return self.ensure_addon_host(id, window, cx).ok_or_else(missing);
                }
                let addon = self
                    .addons
                    .iter()
                    .find(|a| a.manifest.id == *id)
                    .ok_or_else(missing)?;
                web_panel::WebPanelConfig::for_addon(addon)
            }
            _ => return Err("Expected a web-based panel.".into()),
        };
        #[cfg(feature = "panel-mcp")]
        let scope = context
            .project_id
            .clone()
            .map_or(McpEditorScope::General, McpEditorScope::Project);
        let host = if let Some(host) = self
            .parked_web_panels
            .get(owner)
            .and_then(|pages| pages.get(tab))
        {
            host.update(cx, |host, cx| host.set_context(context, cx));
            host.clone()
        } else {
            // Parked hosts only receive their owning environment's connection when foregrounded
            // via `set_context`, preventing cross-environment connection leaks.
            let orbit_tasks = Arc::clone(&self.orbit_tasks);
            let host = cx.new(|cx| {
                web_panel::WebPanelHost::new_with_host_runtime(
                    config,
                    self.tokens.clone(),
                    context,
                    None,
                    Some(orbit_tasks),
                    self.card_clip.clone(),
                    window,
                    cx,
                )
            });
            host.update(cx, |page, cx| {
                page.set_environment(owner.environment.clone(), cx);
                page.set_visible(false, cx);
                if let RightPanelTab::Addon(id) = tab {
                    page.set_serving_tab(Some(crate::preview_host::panel_tab_id(owner, id)), cx);
                }
            });
            let addon_id = match tab {
                RightPanelTab::Addon(id) => id.clone(),
                _ => String::new(),
            };
            self.subscribe_panel_events(&host, Some(owner.clone()), addon_id, window, cx);
            self.parked_web_panels
                .entry(owner.clone())
                .or_default()
                .insert(tab.clone(), host.clone());
            if let RightPanelTab::Addon(id) = tab {
                self.attach_addon_preview(id, cx);
            }
            host
        };
        #[cfg(feature = "panel-mcp")]
        if matches!(tab, RightPanelTab::Addon(id) if id == addons::MCP_ADDON_ID) {
            host.update(cx, |host, _| {
                host.bind_mcp_editor(&scope, false, Some(&owner.environment))
            });
        }
        host.update(cx, |page, _| page.last_used = std::time::Instant::now());
        // The caller starts its tool or preview operation in this same update.
        let panel = cx.weak_entity();
        cx.defer(move |cx| {
            let _ = panel.update(cx, |panel, cx| panel.trim_parked_web_panels(cx));
        });
        Ok(host)
    }

    pub(crate) fn trim_parked_web_panels(&mut self, cx: &mut App) {
        let count = self
            .parked_web_panels
            .values()
            .map(HashMap::len)
            .sum::<usize>();
        let excess = count.saturating_sub(MAX_PARKED_WEB_PANELS);
        if excess == 0 {
            return;
        }
        let mut idle = Vec::new();
        for (owner, pages) in &self.parked_web_panels {
            for (tab, host) in pages {
                let page = host.read(cx);
                if !page.busy() {
                    idle.push((page.last_use(), owner.clone(), tab.clone()));
                }
            }
        }
        idle.sort_unstable_by_key(|entry| entry.0);
        for (_, owner, tab) in idle.into_iter().take(excess) {
            self.drop_parked_web_panel(&owner, &tab, cx);
        }
    }

    pub(crate) fn drop_parked_web_panel(
        &mut self,
        owner: &conn_state::PanelOwner,
        tab: &RightPanelTab,
        cx: &mut App,
    ) {
        if let Some(pages) = self.parked_web_panels.get_mut(owner) {
            if let Some(host) = pages.remove(tab) {
                host.update(cx, |page, cx| page.tab_closed(cx));
            }
            if pages.is_empty() {
                self.parked_web_panels.remove(owner);
            }
        }
    }

    fn switch_web_panels(
        &mut self,
        next: Option<&conn_state::PanelOwner>,
        cx: &mut Context<'_, Self>,
    ) {
        if self.owner.as_ref() == next {
            return;
        }
        // Clear any unconsumed PR command/mode and per-owner tab list so thread A's state never
        // leaks into thread B when the right panel is closed or switches owners.
        self.pending_pr_command = None;
        self.pr_addon_last_mode = None;
        self.in_flight_pr_transition = None;
        self.tabs = RightPanelTabs::default();
        let mut pages = HashMap::new();
        pages.extend(
            self.addon_hosts
                .drain()
                .map(|(id, host)| (RightPanelTab::Addon(id), host)),
        );
        for host in pages.values() {
            host.update(cx, |page, cx| page.set_visible(false, cx));
        }
        if let Some(owner) = &self.owner
            && !pages.is_empty()
        {
            self.parked_web_panels.insert(owner.clone(), pages);
        }
        if let Some(pages) = next.and_then(|owner| self.parked_web_panels.remove(owner)) {
            let environment_id = self.environment_id.clone();
            for (tab, host) in pages {
                host.update(cx, |page, cx| {
                    page.set_tokens(self.tokens.clone(), cx);
                    if let Some(env_id) = environment_id.clone() {
                        page.set_environment(env_id, cx);
                    }
                });
                if let RightPanelTab::Addon(id) = tab {
                    self.addon_hosts.insert(id, host);
                }
            }
        }
        self.trim_parked_web_panels(cx);
    }

    #[cfg(all(test, feature = "panel-mcp"))]
    pub(crate) fn mcp_scope_for_test(&self) -> &McpEditorScope {
        &self.mcp_editor_scope
    }

    #[cfg(all(test, feature = "panel-mcp"))]
    pub(crate) fn owner_mcp_host_for_test(&self, owner: &conn_state::PanelOwner) -> bool {
        self.parked_web_panels
            .get(owner)
            .is_some_and(|p| p.contains_key(&RightPanelTab::Addon(addons::MCP_ADDON_ID.into())))
    }

    /// Saves or selects the server a legacy MCP action names in the MCP store, without
    /// connecting, so the MCP add-on acts on it by id. A call wins over a server, as natively.
    /// A call that names no server leaves the panel's live choice alone.
    #[cfg(feature = "panel-mcp")]
    pub(crate) fn prepare_mcp_addon_action(
        &self,
        project_key: Option<&str>,
        selection: conn_mcp_client::disk::AgentSelectionPolicy,
        server: Option<conn_contract::AgentPanelMcpServer>,
        call: Option<conn_contract::AgentPanelMcpCall>,
    ) -> Result<addons::McpAddonAction, String> {
        let named = |name: Option<&String>| name.is_some_and(|name| !name.trim().is_empty());
        if let Some(call) = call.as_ref().filter(|call| !named(call.server.as_ref())) {
            conn_mcp_client::disk::verify_store_readable()?;
            return Ok(addons::McpAddonAction::Call {
                server_id: None,
                call: call.clone(),
            });
        }
        let resolved_key = project_key
            .map(str::to_owned)
            .or_else(|| self.mcp_project_key.clone())
            .ok_or_else(|| "MCP panel has no active environment owner.".to_owned())?;
        match (call, server) {
            (Some(call), _) => conn_mcp_client::disk::prepare_agent_call_server_on_disk(
                &resolved_key,
                selection,
                call.server.as_deref(),
            )
            .map(|server_id| addons::McpAddonAction::Call {
                server_id: Some(server_id),
                call,
            }),
            (None, Some(spec)) => {
                let spec = agent_mcp_server(spec);
                conn_mcp_client::disk::prepare_agent_server_on_disk(&resolved_key, selection, &spec)
                    .map(|server_id| addons::McpAddonAction::Connect { server_id })
            }
            (None, None) => Err("Missing MCP server or call.".to_owned()),
        }
    }

    /// Mounts the Database panel on first use with the latest theme tokens, owner, linked
    /// environment, and project context.
    #[cfg(feature = "panel-database")]
    fn ensure_database(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Entity<DatabasePanel> {
        if let Some(database) = &self.database {
            return database.clone();
        }
        let tokens = self.tokens.clone();
        let database = cx.new(|cx| DatabasePanel::new(tokens, window, cx));
        let owner = self.owner.clone();
        let linked = self.linked_environment.clone();
        let project = self.project_id.clone();
        let root = self.workspace_root.clone();
        database.update(cx, |p, cx| {
            p.set_owner(owner);
            p.set_linked_environment(linked);
            p.set_project(project, root, cx);
            p.deliver_pending(cx);
        });
        self.database = Some(database.clone());
        database
    }

    /// Mounts the Diff panel on first use with the latest theme tokens, connection, workspace
    /// root, thread and visibility. It needs no window, so a turn-diff request can mount it.
    fn ensure_diff(&mut self, cx: &mut Context<'_, Self>) -> Entity<DiffPanel> {
        if let Some(diff) = &self.diff {
            return diff.clone();
        }
        let tokens = self.tokens.clone();
        let connection = self.connection.clone();
        let diff = cx.new(|_| DiffPanel::new(tokens, connection));
        let root = self.workspace_root.clone();
        let thread = self.thread_id.clone();
        let active = self.surface_visible && self.tab == RightPanelTab::Diff;
        diff.update(cx, |p, cx| {
            // Root before thread, as `set_context` hands them over.
            p.set_workspace_root(root, cx);
            p.set_thread(thread, cx);
            p.set_active(active, cx);
        });
        self.diff = Some(diff.clone());
        diff
    }

    /// Mounts the Device panel on first use with the latest theme tokens, connection, server
    /// config, thread, annotations and visibility.
    fn ensure_device(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Entity<DevicePanel> {
        if let Some(device) = &self.device {
            return device.clone();
        }
        let tokens = self.tokens.clone();
        let connection = self.connection.clone();
        let device = cx.new(|cx| DevicePanel::new(tokens, connection, window, cx));
        cx.subscribe(
            &device,
            |_, _, action: &annotations::AnnotationAction, cx| {
                cx.emit(RightPanelEvent::Annotation {
                    browser: None,
                    action: action.clone(),
                });
            },
        )
        .detach();
        let config = self.server_config.clone();
        let (root, thread) = (self.workspace_root.clone(), self.thread_id.clone());
        let annotations = self.annotations.clone();
        let visible = self.surface_visible && self.tab == RightPanelTab::Device;
        device.update(cx, |p, cx| {
            if let Some(config) = config {
                p.set_server_config(config, cx);
            }
            p.set_thread(root, thread, cx);
            if let Some((records, claimers, ready)) = annotations {
                p.sync_annotations(records, claimers, ready, cx);
            }
            p.set_visible(visible, cx);
        });
        self.device = Some(device.clone());
        device
    }

    /// Opens a SQL query handed over from another surface (e.g. the Laravel toolbar) in the
    /// Database panel when that feature is enabled.
    #[cfg(feature = "panel-web-toolbar")]
    fn open_database_query(
        &mut self,
        sql: String,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        #[cfg(feature = "panel-database")]
        {
            let database = self.ensure_database(window, cx);
            database.update(cx, |panel, cx| panel.set_agent_sql(sql, cx));
            cx.emit(RightPanelEvent::OpenTab(RightPanelTab::Database));
        }
        #[cfg(not(feature = "panel-database"))]
        let _ = (sql, window, cx);
    }

    /// Dispatches an agent-initiated action targeting an optional panel, mounting that panel
    /// on demand with `window`.
    pub(crate) fn dispatch_agent_action(
        &mut self,
        action: AgentPanelAction,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> AgentPanelDispatch {
        match action {
            AgentPanelAction::DatabaseQuery { sql, connection } => {
                #[cfg(feature = "panel-database")]
                {
                    let database = self.ensure_database(window, cx);
                    AgentPanelDispatch::Database(
                        database.update(cx, |panel, cx| panel.run_agent_query(sql, connection, cx)),
                    )
                }
                #[cfg(not(feature = "panel-database"))]
                {
                    let _ = (sql, connection, window, cx);
                    let (tx, rx) = tokio::sync::oneshot::channel();
                    let _ = tx.send(Err(
                        "The Database panel is not enabled in this build.".to_owned()
                    ));
                    AgentPanelDispatch::Database(rx)
                }
            }
            AgentPanelAction::DatabaseQueueSql { owner, sql } => {
                #[cfg(feature = "panel-database")]
                {
                    let database = self.ensure_database(window, cx);
                    AgentPanelDispatch::Immediate(
                        database.update(cx, |panel, cx| panel.queue_sql(&owner, sql, cx)),
                    )
                }
                #[cfg(not(feature = "panel-database"))]
                {
                    let _ = (owner, sql, window, cx);
                    AgentPanelDispatch::Immediate(Err(
                        "The Database panel is not enabled in this build.".to_owned(),
                    ))
                }
            }
            AgentPanelAction::OpenDeclarativeBrowser { tab_id } => {
                if declarative_browser::is_enabled() {
                    let owner_key = self.declarative_owner_key();
                    let target_tab = tab_id.or(self.active_browser);
                    let panel = self.ensure_declarative_browser(window, cx);
                    if let Some(id) = target_tab {
                        panel.update(cx, |p, cx| p.select_tab(id, &owner_key, Some(window), cx));
                    }
                }
                AgentPanelDispatch::Immediate(Ok(()))
            }
        }
    }

    /// Points the Terminal at the shown thread: its machine, folder and the connection of its
    /// environment. The thread's own terminal session shows; other threads' sessions stay put.
    pub fn set_terminal_target(
        &mut self,
        target: terminal_target::TerminalTarget,
        connection: Option<Connection>,
        cx: &mut Context<'_, Self>,
    ) {
        self.terminal
            .update(cx, |p, cx| p.set_target(target, connection, cx));
    }

    /// The machine the shown thread's terminal runs on, for the tab title (`Terminal · agent`).
    pub fn terminal_machine(&self, cx: &App) -> Option<String> {
        self.terminal.read(cx).machine_label().map(str::to_owned)
    }

    /// The shown thread's panel owner, for what waits per thread (the Database query). Set it
    /// before [`Self::set_context`], so a waiting query never lands in another project.
    pub fn set_owner(&mut self, owner: Option<conn_state::PanelOwner>, cx: &mut Context<'_, Self>) {
        self.switch_web_panels(owner.as_ref(), cx);
        self.owner = owner;
        #[cfg(feature = "panel-database")]
        if let Some(database) = &self.database {
            database.update(cx, |p, _| p.set_owner(self.owner.clone()));
        }
        // Web panel contexts are published by `set_context` immediately after `set_owner` +
        // `set_linked_environment`, so a restored MCP page never sees the previous thread's
        // project/workspace_root before its own tuple is in place.
    }

    /// The shown thread's linked environment (`None`: the primary), before its project is set,
    /// so a linked thread never gets this Mac's `.env` database.
    pub fn set_linked_environment(
        &mut self,
        environment: Option<String>,
        cx: &mut Context<'_, Self>,
    ) {
        self.linked_environment = environment.clone();
        #[cfg(feature = "panel-database")]
        if let Some(database) = &self.database {
            database.update(cx, |p, _| p.set_linked_environment(environment));
        }
        #[cfg(not(feature = "panel-database"))]
        let _ = (environment, cx);
    }

    #[cfg(feature = "panel-mcp")]
    pub(crate) fn set_mcp_editor_scope(&mut self, scope: web_bridge::McpEditorScope) -> bool {
        let newly_bound_general =
            self.mcp_editor_scope == McpEditorScope::Unresolved && scope == McpEditorScope::General;
        let key = match &scope {
            McpEditorScope::Project(key) | McpEditorScope::Scratch(key) => Some(key.clone()),
            web_bridge::McpEditorScope::General | web_bridge::McpEditorScope::Unresolved => None,
        };
        self.mcp_editor_scope = scope;
        if self.mcp_project_key != key {
            self.mcp_project_key = key;
            self.mcp_legacy_confirm = None;
            self.mcp_legacy_error = None;
        }
        newly_bound_general
    }

    #[cfg(feature = "panel-mcp")]
    pub(crate) fn refresh_shown_mcp_servers(&self, cx: &Context<'_, Self>) {
        if let Some(host) = self.addon_hosts.get(addons::MCP_ADDON_ID) {
            host.read(cx).refresh_mcp_servers(cx);
        }
    }

    /// A deleted thread's waiting Database query goes with it.
    pub fn forget_owner(&mut self, owner: &conn_state::PanelOwner, cx: &mut Context<'_, Self>) {
        #[cfg(feature = "panel-database")]
        if let Some(database) = &self.database {
            database.update(cx, |panel, _| panel.forget_owner(owner));
        }
        self.parked_web_panels.remove(owner);
        if self.owner.as_ref() == Some(owner) {
            self.addon_hosts.clear();
            self.pending_pr_command = None;
            self.pr_addon_last_mode = None;
            self.in_flight_pr_transition = None;
            self.tabs = RightPanelTabs::default();
        }
        #[cfg(not(feature = "panel-database"))]
        let _ = cx;
    }

    /// The address browser tab `id` shows or will load, for saving the thread's layout.
    pub fn browser_address(&self, id: BrowserTabId, cx: &App) -> Option<String> {
        if declarative_browser::is_enabled() {
            let url = self
                .declarative_browser
                .as_ref()
                .and_then(|panel| panel.read(cx).tab_url(id, cx))
                .or_else(|| {
                    self.pending_browser_urls
                        .iter()
                        .find(|(tab, ..)| *tab == id)
                        .map(|(_, url, _)| url.clone())
                })?;
            return (!url.is_empty()).then_some(url);
        }
        let url = match self.browser(id) {
            Some(browser) => browser.read(cx).page_url(),
            None => self
                .pending_browser_urls
                .iter()
                .find(|(tab, ..)| *tab == id)
                .map(|(_, url, _)| url.clone())?,
        };
        (!url.is_empty()).then_some(url)
    }

    #[cfg(test)]
    pub(crate) fn declarative_browser_for_test(
        &self,
    ) -> Option<Entity<declarative_browser::DeclarativeBrowserPanel>> {
        self.declarative_browser.clone()
    }

    #[cfg(test)]
    pub(crate) fn browser_count_for_test(&self) -> usize {
        self.browsers.len()
    }

    #[cfg(test)]
    pub(crate) fn files_for_test(&self) -> Entity<FilesPanel> {
        self.files.clone()
    }

    #[cfg(all(test, feature = "panel-database"))]
    pub(crate) fn database_for_test(&self) -> Option<Entity<DatabasePanel>> {
        self.database.clone()
    }

    #[cfg(test)]
    pub(crate) fn pull_requests_mounted_for_test(&self) -> bool {
        self.pull_requests_opened
    }

    #[cfg(test)]
    pub(crate) fn diff_mounted_for_test(&self) -> bool {
        self.diff.is_some()
    }

    #[cfg(test)]
    pub(crate) fn device_mounted_for_test(&self) -> bool {
        self.device.is_some()
    }

    /// The annotations the Browser and Device panels show.
    #[cfg(test)]
    pub(crate) fn annotations_for_test(&self) -> Vec<conn_state::AnnotationRecord> {
        self.annotations
            .as_ref()
            .map(|(records, _, _)| records.clone())
            .unwrap_or_default()
    }

    /// The claim holders' titles the Browser, Device and Files panels show.
    #[cfg(test)]
    pub(crate) fn annotation_claimers_for_test(&self) -> conn_state::ClaimerTitles {
        self.annotations
            .as_ref()
            .map(|(_, claimers, _)| claimers.clone())
            .unwrap_or_default()
    }

    /// Syncs the active project's live annotations into Browser, Device and Files (a drawn
    /// Mermaid chart's pins).
    pub fn set_annotations(
        &mut self,
        annotations: Vec<conn_state::AnnotationRecord>,
        claimers: conn_state::ClaimerTitles,
        project_ready: bool,
        cx: &mut Context<'_, Self>,
    ) {
        self.annotations = Some((annotations.clone(), claimers.clone(), project_ready));
        self.refresh_shown_browser(cx);
        self.files.update(cx, |files, cx| {
            files.sync_annotations(annotations.clone(), claimers.clone(), project_ready, cx);
        });
        if let Some(device) = &self.device {
            device.update(cx, |p, cx| {
                p.sync_annotations(annotations, claimers, project_ready, cx);
            });
        }
    }

    /// Updates the live `conn-server` connection across every server-backed right-panel surface
    /// except Files and bundled web panels. Both take their owning-environment connection in
    /// [`Self::set_context`] (after `set_owner`), so cross-environment switches never clobber
    /// parked web panels or list the last thread's folder on a new server.
    pub fn set_connection(&mut self, connection: Option<Connection>, cx: &mut Context<'_, Self>) {
        if let Some(diff) = &self.diff {
            diff.update(cx, |p, cx| p.set_connection(connection.clone(), cx));
        }
        for (_, browser) in &self.browsers {
            browser.update(cx, |p, cx| p.set_connection(connection.clone(), cx));
        }
        if let Some(panel) = &self.declarative_browser {
            panel.update(cx, |p, cx| p.set_connection(connection.clone(), cx));
        }
        if let Some(device) = &self.device {
            device.update(cx, |p, cx| p.set_connection(connection.clone(), cx));
        }
        self.connection = connection;
        cx.notify();
    }

    /// Hands the live server config to the surfaces that read its settings.
    pub fn set_server_config(
        &mut self,
        config: std::sync::Arc<conn_state::providers::ServerConfigState>,
        cx: &mut Context<'_, Self>,
    ) {
        if let Some(device) = &self.device {
            device.update(cx, |panel, cx| {
                panel.set_server_config(std::sync::Arc::clone(&config), cx);
            });
        }
        self.server_config = Some(config);
    }

    /// The terminal view, which the shell also hosts as a bottom drawer under the chat.
    pub(crate) fn terminal_entity(&self) -> Entity<TerminalPanel> {
        self.terminal.clone()
    }

    /// Updates theme tokens across the tab strip and every right-panel surface.
    pub fn set_tokens(&mut self, tokens: Tokens, cx: &mut Context<'_, Self>) {
        self.tokens = tokens.clone();
        self.files
            .update(cx, |p, cx| p.set_tokens(tokens.clone(), cx));
        if let Some(diff) = &self.diff {
            diff.update(cx, |p, cx| p.set_tokens(tokens.clone(), cx));
        }
        self.terminal
            .update(cx, |p, cx| p.set_tokens(tokens.clone(), cx));
        for host in self.addon_hosts.values() {
            host.update(cx, |p, cx| p.set_tokens(tokens.clone(), cx));
        }
        #[cfg(feature = "panel-database")]
        if let Some(database) = &self.database {
            database.update(cx, |p, cx| p.set_tokens(tokens.clone(), cx));
        }
        if let Some(device) = &self.device {
            device.update(cx, |p, cx| p.set_tokens(tokens.clone(), cx));
        }
        for (_, browser) in &self.browsers {
            browser.update(cx, |p, cx| p.set_tokens(tokens.clone(), cx));
        }
        if let Some(panel) = &self.declarative_browser {
            panel.update(cx, |p, cx| p.set_tokens(tokens.clone(), cx));
        }
        cx.notify();
    }

    /// The Conn server (Orbit environment) the thread runs on.
    pub fn set_environment(&mut self, environment_id: String, cx: &mut Context<'_, Self>) {
        for host in self.addon_hosts.values() {
            host.update(cx, |host, cx| {
                host.set_environment(environment_id.clone(), cx);
            });
        }
        for (_, browser) in &self.browsers {
            browser.update(cx, |b, cx| b.set_environment(environment_id.clone(), cx));
        }
        if let Some(panel) = &self.declarative_browser {
            panel.update(cx, |p, cx| p.set_environment(environment_id.clone(), cx));
        }
        self.environment_id = Some(environment_id);
    }

    /// Names the project the browser history is kept under (the sidebar's project grouping: git
    /// clones share one key) and the host the environment runs on. Every browser tab, now and
    /// later, reads and feeds the history under them.
    pub fn set_browser_history_context(
        &mut self,
        project: Option<String>,
        hostname: Option<String>,
        cx: &mut Context<'_, Self>,
    ) {
        if self.history_project == project && self.history_hostname == hostname {
            return;
        }
        self.history_project = project;
        self.history_hostname = hostname;
        for (_, browser) in &self.browsers {
            browser.update(cx, |b, cx| {
                b.set_history_context(
                    self.history_project.clone(),
                    self.history_hostname.clone(),
                    cx,
                );
            });
        }
        if let Some(panel) = &self.declarative_browser {
            panel.update(cx, |p, cx| {
                p.set_history_context(
                    self.history_project.clone(),
                    self.history_hostname.clone(),
                    cx,
                );
            });
        }
    }

    #[cfg(feature = "panel-api")]
    pub(crate) fn set_api_scope(
        &mut self,
        scope: Option<conn_api_client::store::ApiProjectScope>,
        _cx: &mut Context<'_, Self>,
    ) {
        self.requests_scope = scope;
    }

    /// Updates the active project, workspace root, and thread context.
    ///
    /// `files_connection` is the connection of the environment the shown thread lives on, so a
    /// linked thread reads its files from its own machine. Files gets it together with the
    /// folder, in one step.
    pub fn set_context(
        &mut self,
        project_id: Option<String>,
        workspace_root: Option<String>,
        files_connection: Option<Connection>,
        thread_id: Option<String>,
        thread_shell: Option<&conn_state::ThreadShell>,
        cx: &mut Context<'_, Self>,
    ) {
        if self.project_id != project_id || self.workspace_root != workspace_root {
            let key = project_id.clone();
            for_each_project_panel(self, key, workspace_root.clone(), cx);
        }
        self.project_id = project_id;
        self.web_panel_connection = files_connection.clone();
        for host in self.addon_hosts.values() {
            host.update(cx, |p, _| p.set_connection(files_connection.clone()));
        }
        self.files.update(cx, |files, cx| {
            files.set_source(files_connection, workspace_root.clone(), cx);
        });
        if self.workspace_root != workspace_root {
            self.workspace_root = workspace_root.clone();
            if let Some(diff) = &self.diff {
                diff.update(cx, |p, cx| p.set_workspace_root(workspace_root.clone(), cx));
            }
        }
        if self.thread_id != thread_id {
            self.files
                .update(cx, |files, cx| files.set_thread(thread_id.clone(), cx));
            self.thread_id = thread_id.clone();
            self.files
                .update(cx, |p, _| p.set_signing_thread(thread_id.clone()));
            if let Some(diff) = &self.diff {
                diff.update(cx, |p, cx| p.set_thread(thread_id.clone(), cx));
            }
        }
        let root = self.workspace_root.clone();
        for_each_thread_panel(self, root, thread_id, thread_shell, cx);
        self.sync_web_panel_contexts(cx);
        #[cfg(feature = "panel-database")]
        if let Some(database) = &self.database {
            database.update(cx, |p, cx| p.deliver_pending(cx));
        }
        if let Some(panel) = &self.declarative_browser {
            let owner_key = self.declarative_owner_key();
            let thread = self.thread_id.clone();
            let project = self.project_id.clone();
            let workspace_root = self.workspace_root.clone();
            panel.update(cx, |p, cx| {
                p.set_context(owner_key, thread, project, workspace_root, cx);
            });
        }
        cx.notify();
    }

    /// The browser that shows gets the shown thread's project and annotations. Hidden ones,
    /// which may belong to other threads, get nothing: each script call reaches a live page.
    /// A hidden page catches up from its own thread's project when it shows again.
    fn refresh_shown_browser(&self, cx: &mut Context<'_, Self>) {
        if !self.surface_visible || self.tab != RightPanelTab::Browser {
            return;
        }
        if declarative_browser::is_enabled() {
            if let Some(panel) = &self.declarative_browser {
                let annotations = self.annotations.clone();
                panel.update(cx, |p, cx| {
                    if let Some((records, claimers, ready)) = annotations {
                        p.sync_annotations(records, claimers, ready, cx);
                    } else {
                        p.refresh_active_surface_context(cx);
                    }
                });
            }
            return;
        }
        let Some(browser) = self.active_browser_entity() else {
            return;
        };
        let (project, root) = (self.project_id.clone(), self.workspace_root.clone());
        let annotations = self.annotations.clone();
        browser.update(cx, |p, cx| {
            p.set_project(project, cx);
            p.set_workspace_root(root, cx);
            if let Some((annotations, claimers, ready)) = annotations {
                p.sync_annotations(annotations, claimers, ready, cx);
            }
        });
    }

    /// Points the Diff panel at one turn's checkpoint diff (`Turn n-1 → n`), or every turn when
    /// the run has no ordinal, and reveals `file_path` once it loads. The caller selects the Diff
    /// tab.
    pub fn open_turn_diff(
        &mut self,
        turn: Option<i64>,
        file_path: Option<String>,
        cx: &mut Context<'_, Self>,
    ) {
        self.ensure_diff(cx)
            .update(cx, |p, cx| p.open_turn_diff(turn, file_path, cx));
    }

    /// The Diff panel's scope label and the file still waiting to be revealed, for tests.
    #[cfg(test)]
    pub(crate) fn diff_focus_state(&self, cx: &gpui_kit::App) -> Option<(String, Option<String>)> {
        self.diff.as_ref().map(|diff| diff.read(cx).focus_state())
    }

    /// Shows one Orbit task's detail in the Tasks web panel via WebMCP. The caller selects the Tasks tab.
    pub fn open_task(&mut self, task_id: i64, cx: &mut Context<'_, Self>) {
        self.selected_task_id = Some(task_id);
        if self.task_agent_overlay.take().is_some() {
            cx.emit(RightPanelEvent::CloseTaskAgent);
        }
        if let Some(host) = self.addon_hosts.get(addons::TASKS_ADDON_ID).cloned() {
            self.pending_open_task_id = None;
            host.update(cx, |panel, cx| {
                let rx = panel.invoke_tool_with(
                    "open_task",
                    serde_json::json!({ "taskId": task_id }),
                    web_panel::TOOL_CALL_TIMEOUT,
                    web_panel::ToolCallContextScope::Any,
                    cx,
                );
                cx.spawn(async move |_, _| {
                    let _ = rx.await;
                })
                .detach();
            });
        } else {
            self.pending_open_task_id = Some(task_id);
        }
        self.sync_surface_visibility(cx);
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn selected_task_for_test(&self, _cx: &gpui_kit::App) -> Option<i64> {
        self.selected_task_id
    }

    #[cfg(test)]
    pub(crate) fn task_agent_overlay_open_for_test(&self) -> bool {
        self.task_agent_overlay.is_some()
    }

    #[cfg(test)]
    pub(crate) fn open_task_agent_overlay_for_test(
        &mut self,
        task_id: i64,
        cx: &mut Context<'_, Self>,
    ) {
        let action = web_host_bridge::HostPanelAction::OpenTaskAgent {
            environment_id: "env-a".to_owned(),
            thread_id: "t-agent".to_owned(),
            task_id: Some(task_id),
            agent_label: Some("Worker".to_owned()),
            agent_role: Some("coder".to_owned()),
        };
        let owner = self.owner.clone();
        self.handle_web_panel_host_action(owner, &action, cx);
    }

    /// Whether live surfaces (native CEF browser view, device video/input streams) may run:
    /// the shell passes `true` only when the right panel is open and no GPUI overlay covers it.
    pub fn set_surface_visible(&mut self, visible: bool, cx: &mut Context<'_, Self>) {
        self.surface_visible = visible;
        self.sync_surface_visibility(cx);
    }

    pub(crate) fn file_modifiers_changed(
        &self,
        modifiers: gpui_kit::Modifiers,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if self.surface_visible && self.tab == RightPanelTab::File {
            self.files.update(cx, |panel, cx| {
                panel.php_modifiers_changed(modifiers, window, cx)
            });
        }
    }

    fn sync_surface_visibility(&mut self, cx: &mut Context<'_, Self>) {
        if !self.surface_visible || self.tab != RightPanelTab::File {
            self.files.update(cx, |files, cx| {
                files.cancel_reveal();
                files.cancel_hover(cx);
            });
        }
        let shows = |tab: RightPanelTab| self.surface_visible && self.tab == tab;
        let (show_browser, show_device) =
            (shows(RightPanelTab::Browser), shows(RightPanelTab::Device));
        let show_diff = shows(RightPanelTab::Diff);
        for (id, browser) in &self.browsers {
            let show = show_browser && self.active_browser == Some(*id);
            browser.update(cx, |b, cx| b.set_visible(show, cx));
        }
        if let Some(panel) = &self.declarative_browser {
            panel.update(cx, |p, cx| p.set_visible(show_browser, cx));
        }
        if let Some(shown) = self.shown_browser()
            && self.browser(shown).is_some()
        {
            self.browsers_by_use.retain(|id| *id != shown);
            self.browsers_by_use.push(shown);
        }
        self.evict_parked_browsers(cx);
        self.refresh_shown_browser(cx);
        if let Some(device) = &self.device {
            device.update(cx, |d, cx| d.set_visible(show_device, cx));
        }
        for (id, host) in &self.addon_hosts {
            let is_tasks = id == addons::TASKS_ADDON_ID;
            let is_pull_request = id == addons::PULL_REQUEST_ADDON_ID;
            let show = self.surface_visible
                && !(is_tasks && self.task_agent_overlay.is_some())
                && (matches!(&self.tab, RightPanelTab::Addon(active_id) if active_id == id)
                    || (self.tab == RightPanelTab::Api && id == addons::API_CLIENT_ADDON_ID)
                    || (self.tab == RightPanelTab::Mcp && id == addons::MCP_ADDON_ID)
                    || (self.tab == RightPanelTab::LinkedItems
                        && id == addons::LINKED_ITEMS_ADDON_ID)
                    || (is_tasks && self.tab == RightPanelTab::Tasks)
                    || (is_pull_request
                        && matches!(
                            self.tab,
                            RightPanelTab::PullRequest | RightPanelTab::PullRequests
                        )));
            host.update(cx, |p, cx| p.set_visible(show, cx));
        }
        // Diff loads only while shown, as in Conn.
        if let Some(diff) = &self.diff {
            diff.update(cx, |p, cx| p.set_active(show_diff, cx));
        }
    }

    #[cfg(test)]
    pub(crate) fn pending_pr_command_for_test(&self) -> Option<&'static str> {
        self.pending_pr_command.as_ref().map(|(tool, _)| *tool)
    }

    #[cfg(test)]
    pub(crate) fn handle_pr_host_action_for_test(
        &mut self,
        inbox: bool,
        cx: &mut Context<'_, Self>,
    ) {
        let action = if inbox {
            web_host_bridge::HostPanelAction::OpenPullRequestsInbox
        } else {
            web_host_bridge::HostPanelAction::OpenPullRequest {
                project_id: Some("proj-1".to_owned()),
                host: "github.com".to_owned(),
                repository: "nckrtl/conn".to_owned(),
                number: 709,
                url: "https://github.com/nckrtl/conn/pull/709".to_owned(),
            }
        };
        let owner = self.owner.clone();
        self.handle_web_panel_host_action(owner, &action, cx);
    }

    fn dispatch_or_queue_pr_command(
        &mut self,
        mode: PrAddonMode,
        tool: &'static str,
        args: serde_json::Value,
        cx: &mut Context<'_, Self>,
    ) {
        self.pr_addon_last_mode = Some(mode);
        self.pending_pr_command = None;
        if let Some(panel_host) = self.addon_hosts.get(addons::PULL_REQUEST_ADDON_ID).cloned() {
            let (done_tx, done_rx) = tokio::sync::watch::channel(false);
            self.in_flight_pr_transition = Some(done_rx);
            panel_host.update(cx, |panel, cx| {
                let rx = panel.invoke_tool_with(
                    tool,
                    args,
                    web_panel::TOOL_CALL_TIMEOUT,
                    web_panel::ToolCallContextScope::Any,
                    cx,
                );
                cx.spawn(async move |_, _| {
                    let _ = rx.await;
                    let _ = done_tx.send(true);
                })
                .detach();
            });
        } else {
            self.pending_pr_command = Some((tool, args));
        }
    }

    /// Switches the active right-panel tab (opening it if not yet open), lazily spawning the
    /// terminal PTY on first visit. Browser shows the browser tab shown last, or a new one.
    pub fn set_tab(&mut self, tab: RightPanelTab, cx: &mut Context<'_, Self>) {
        self.set_tab_internal(tab, true, cx);
    }

    fn set_tab_internal(
        &mut self,
        tab: RightPanelTab,
        sync_pr_mode: bool,
        cx: &mut Context<'_, Self>,
    ) {
        let tab = match tab {
            RightPanelTab::Api => RightPanelTab::Addon(addons::API_CLIENT_ADDON_ID.to_owned()),
            RightPanelTab::Mcp => RightPanelTab::Addon(addons::MCP_ADDON_ID.to_owned()),
            RightPanelTab::LinkedItems => {
                RightPanelTab::Addon(addons::LINKED_ITEMS_ADDON_ID.to_owned())
            }
            RightPanelTab::Addon(id) if id == addons::TASKS_ADDON_ID => RightPanelTab::Tasks,
            RightPanelTab::Addon(id) if id == addons::PULL_REQUEST_ADDON_ID => {
                RightPanelTab::PullRequest
            }
            other => other,
        };
        if tab == RightPanelTab::File {
            if let Some(path) = self.file.clone() {
                self.set_file(path, cx);
            }
            return;
        }
        if tab == RightPanelTab::Browser {
            let surface = self.tabs.open(RightPanelTab::Browser);
            self.set_surface(&surface, cx);
            return;
        }
        self.tabs.activate(PanelSurface::Kind(tab.clone()));
        self.add_menu_open = false;
        if self.tab == RightPanelTab::File || tab == RightPanelTab::Files {
            self.files.update(cx, |p, cx| p.show_tree(cx));
        }
        let tab_changed = self.tab != tab;
        let is_terminal = tab == RightPanelTab::Terminal;
        self.tab = tab.clone();
        if sync_pr_mode {
            if tab == RightPanelTab::PullRequests
                && self.pr_addon_last_mode != Some(PrAddonMode::Inbox)
            {
                self.dispatch_or_queue_pr_command(
                    PrAddonMode::Inbox,
                    "open_inbox",
                    serde_json::json!({}),
                    cx,
                );
            } else if tab == RightPanelTab::PullRequest
                && self.pr_addon_last_mode != Some(PrAddonMode::Detail)
            {
                let preserve_explicit_open =
                    matches!(self.pending_pr_command, Some(("open_pull_request", _)));
                if preserve_explicit_open {
                    self.pr_addon_last_mode = Some(PrAddonMode::Detail);
                } else {
                    self.dispatch_or_queue_pr_command(
                        PrAddonMode::Detail,
                        "open_detail",
                        serde_json::json!({}),
                        cx,
                    );
                }
            }
        }
        if !tab_changed {
            cx.notify();
            return;
        }
        self.sync_surface_visibility(cx);
        if is_terminal {
            self.terminal.update(cx, |p, cx| p.ensure_started(cx));
        }
        cx.notify();
    }

    /// Shows browser tab `id`, opening it if it is new.
    fn set_browser(&mut self, id: BrowserTabId, cx: &mut Context<'_, Self>) {
        self.tabs.activate(PanelSurface::Browser(id));
        self.add_menu_open = false;
        self.tab = RightPanelTab::Browser;
        self.active_browser = Some(id);
        if declarative_browser::is_enabled()
            && let Some(panel) = &self.declarative_browser
        {
            let owner_key = self.declarative_owner_key();
            let pending = self
                .pending_browser_urls
                .iter()
                .position(|(tab, ..)| *tab == id)
                .map(|idx| {
                    let (_, url, source) = self.pending_browser_urls.remove(idx);
                    (url, source)
                });
            panel.update(cx, |p, cx| {
                if let Some((url, source)) = pending {
                    p.queue_tab_url(id, url, source, cx);
                }
                p.select_tab(id, &owner_key, None, cx);
            });
        }
        self.sync_surface_visibility(cx);
        cx.notify();
    }

    /// Reveals `line` of the file tab now showing (or loading) and flashes it.
    pub fn reveal_line(&mut self, line: usize, cx: &mut Context<'_, Self>) {
        self.files.update(cx, |p, cx| p.reveal_line(line, cx));
    }

    #[cfg(feature = "automation")]
    pub(crate) fn spike_files_state(
        &self,
        window: &Window,
        cx: &gpui_kit::App,
    ) -> serde_json::Value {
        self.files.read(cx).spike_files_state(window, cx)
    }
    pub(crate) fn selected_source(
        &self,
        cx: &gpui_kit::App,
    ) -> Option<conn_contract::source::SourceSelection> {
        (self.tab == RightPanelTab::File)
            .then(|| self.files.read(cx).selected_source(cx))
            .flatten()
    }

    pub(crate) fn reveal_lines(
        &mut self,
        path: String,
        lines: conn_contract::source::SourceLines,
        excerpt: Option<String>,
        cx: &mut Context<'_, Self>,
    ) -> tokio::sync::oneshot::Receiver<Result<(), String>> {
        self.files
            .update(cx, |files, cx| files.reveal_lines(path, lines, excerpt, cx))
    }

    /// Shows the Files tree with the workspace folder `folder` expanded and selected (a link to
    /// a folder was clicked).
    pub fn reveal_folder(&mut self, folder: String, cx: &mut Context<'_, Self>) {
        self.files
            .update(cx, |files, cx| files.reveal_folder(folder, cx));
    }

    /// Shows the file at `path` (project-relative) as its own surface, as Conn's `file` tab.
    pub fn set_file(&mut self, path: String, cx: &mut Context<'_, Self>) {
        self.tabs.activate(PanelSurface::File(path.clone()));
        self.add_menu_open = false;
        self.tab = RightPanelTab::File;
        self.file = Some(path.clone());
        self.files.update(cx, |p, cx| p.show_preview_at(path, cx));
        self.sync_surface_visibility(cx);
        cx.notify();
    }

    /// Shows `surface`.
    pub fn set_surface(&mut self, surface: &PanelSurface, cx: &mut Context<'_, Self>) {
        match surface {
            PanelSurface::Kind(tab) => self.set_tab(tab.clone(), cx),
            PanelSurface::File(path) => self.set_file(path.clone(), cx),
            PanelSurface::Browser(id) => self.set_browser(*id, cx),
        }
    }

    pub(crate) fn displayed_surface(
        &self,
        requested: PanelSurface,
        tabs: &[PanelSurface],
        cx: &gpui_kit::App,
    ) -> PanelSurface {
        if matches!(requested, PanelSurface::File(_))
            && let Some(held) = self.files.read(cx).held_file()
            && let Some(tab) = tabs.iter().find(|tab| matches!(tab, PanelSurface::File(path) if file_path::split_line_suffix(path).0 == held))
        {
            return tab.clone();
        }
        requested
    }

    /// The active surface.
    #[must_use]
    pub fn surface(&self) -> PanelSurface {
        match (&self.tab, &self.file, self.active_browser) {
            (RightPanelTab::File, Some(path), _) => PanelSurface::File(path.clone()),
            (RightPanelTab::Browser, _, Some(id)) => PanelSurface::Browser(id),
            (tab, _, _) => PanelSurface::Kind(tab.clone()),
        }
    }

    /// Forgets a tab the shell closed; a browser tab's Chromium view closes with it.
    pub fn close_surface(&mut self, surface: &PanelSurface, cx: &mut Context<'_, Self>) {
        self.tabs.close(surface);
        self.drop_closed_web_panel(surface, cx);
        self.drop_browser(surface, cx);
        self.release_closed_file(surface, cx);
        cx.notify();
    }

    fn drop_closed_web_panel(&mut self, surface: &PanelSurface, cx: &mut Context<'_, Self>) {
        let is_tasks = matches!(surface, PanelSurface::Kind(RightPanelTab::Tasks))
            || matches!(
                surface,
                PanelSurface::Kind(RightPanelTab::Addon(id)) if id == addons::TASKS_ADDON_ID
            );
        if is_tasks {
            self.selected_task_id = None;
            self.pending_open_task_id = None;
            if self.task_agent_overlay.take().is_some() {
                cx.emit(RightPanelEvent::CloseTaskAgent);
            }
        }
        let is_pr_surface = matches!(
            surface,
            PanelSurface::Kind(RightPanelTab::PullRequest | RightPanelTab::PullRequests)
        ) || matches!(
            surface,
            PanelSurface::Kind(RightPanelTab::Addon(id)) if id == addons::PULL_REQUEST_ADDON_ID
        );
        let host = if is_pr_surface {
            let other_pr_open = self.tabs.tabs().iter().any(|open| {
                matches!(
                    open,
                    PanelSurface::Kind(RightPanelTab::PullRequest | RightPanelTab::PullRequests)
                ) || matches!(
                    open,
                    PanelSurface::Kind(RightPanelTab::Addon(id))
                        if id == addons::PULL_REQUEST_ADDON_ID
                )
            });
            if other_pr_open {
                None
            } else {
                self.pending_pr_command = None;
                self.pr_addon_last_mode = None;
                self.in_flight_pr_transition = None;
                self.addon_hosts.remove(addons::PULL_REQUEST_ADDON_ID)
            }
        } else {
            match surface {
                PanelSurface::Kind(RightPanelTab::Addon(id)) => self.addon_hosts.remove(id),
                PanelSurface::Kind(RightPanelTab::Tasks) => {
                    self.addon_hosts.remove(addons::TASKS_ADDON_ID)
                }
                _ => None,
            }
        };
        if let Some(host) = host {
            host.update(cx, |page, cx| page.tab_closed(cx));
        }
    }

    pub(crate) fn release_closed_file(&mut self, tab: &PanelSurface, cx: &mut Context<'_, Self>) {
        if let PanelSurface::File(path) = tab {
            self.files.update(cx, |files, cx| {
                files.release_closed_file(file_path::split_line_suffix(path).0, cx)
            });
        }
    }

    /// Closes an open tab if more than one tab is open, activating an adjacent tab if needed.
    pub fn close_tab(&mut self, surface: &PanelSurface, cx: &mut Context<'_, Self>) {
        if self.tabs.tabs().len() <= 1 {
            return;
        }
        if let Some(closed) = self.tabs.close(surface) {
            self.drop_closed_web_panel(surface, cx);
            self.drop_browser(surface, cx);
            self.release_closed_file(surface, cx);
            if let Some(next) = closed.activated {
                self.set_surface(&next, cx);
            }
            cx.notify();
        }
    }

    /// The add menu's choice: Browser adds a new tab, other kinds show their one tab.
    fn add_tab(&mut self, tab: RightPanelTab, cx: &mut Context<'_, Self>) {
        let surface = self.tabs.add(tab);
        self.set_surface(&surface, cx);
    }

    /// Returns the currently active right-panel tab.
    #[must_use]
    pub fn tab(&self) -> RightPanelTab {
        self.tab.clone()
    }

    /// Returns the list of currently open right-panel tabs.
    #[must_use]
    pub fn open_tabs(&self) -> &[PanelSurface] {
        self.tabs.tabs()
    }

    /// The titles of browser tabs `ids`, for the tab strip.
    #[must_use]
    pub fn browser_titles(
        &self,
        ids: impl IntoIterator<Item = BrowserTabId>,
        cx: &App,
    ) -> Vec<(BrowserTabId, String)> {
        ids.into_iter()
            .map(|id| (id, self.browser_tab_title(id, cx)))
            .collect()
    }

    /// Renders the 44px header tab strip (`RightPanelTabs`), suitable for mounting either
    /// inside [`RightPanel::render`] or directly in the shell's glass header row.
    pub fn render_tabs(&self, cx: &mut Context<'_, Self>) -> AnyElement {
        let entity = cx.entity();
        let callbacks = PanelHeaderCallbacks {
            on_select_tab: {
                let entity = entity.clone();
                Rc::new(move |surface: PanelSurface, _, cx| {
                    entity.update(cx, |this, cx| this.set_surface(&surface, cx));
                })
            },
            on_close_tab: Some({
                let entity = entity.clone();
                Rc::new(move |surface: PanelSurface, _, cx| {
                    entity.update(cx, |this, cx| this.close_tab(&surface, cx));
                })
            }),
            on_toggle_add_menu: {
                let entity = entity.clone();
                Rc::new(move |_, cx| {
                    entity.update(cx, |this, cx| {
                        this.add_menu_open = !this.add_menu_open;
                        cx.notify();
                    });
                })
            },
            on_add_tab: {
                let entity = entity.clone();
                Rc::new(move |tab, _, cx| {
                    entity.update(cx, |this, cx| this.add_tab(tab, cx));
                })
            },
            on_toggle_maximize: {
                let entity = entity.clone();
                Rc::new(move |_, cx| {
                    entity.update(cx, |this, cx| {
                        this.maximized = !this.maximized;
                        cx.notify();
                    });
                })
            },
            on_toggle_panel: Rc::new(move |_, cx| {
                entity.update(cx, |this, cx| {
                    this.add_menu_open = false;
                    cx.notify();
                });
            }),
            on_open_sidebar: Rc::new(|_, _| {}),
        };

        let active = self.displayed_surface(self.surface(), self.tabs.tabs(), cx);
        let browser_titles = self.browser_titles(self.tabs.browser_ids(), cx);
        let terminal_machine = self.terminal_machine(cx);
        let mut available_tabs: Vec<RightPanelTab> =
            RightPanelTab::MENU_ORDER.into_iter().collect();
        for addon in self.addons.iter() {
            available_tabs.push(RightPanelTab::Addon(addon.manifest.id.clone()));
        }
        render_panel_header(
            PanelHeaderProps {
                open_tabs: self.tabs.tabs(),
                browser_titles: &browser_titles,
                active_tab: &active,
                maximized: self.maximized,
                owns_window_leading_edge: false,
                panel_open: true,
                add_menu_open: self.add_menu_open,
                available_tabs: &available_tabs,
                addons: &self.addons,
                has_project: true,
                terminal_machine: terminal_machine.as_deref(),
                route_switcher: None,
                tokens: &self.tokens,
            },
            callbacks,
        )
        .into_any_element()
    }
}

impl Render for RightPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        #[cfg(test)]
        crate::render_stats::rendered(|c| &mut c.right_panel);
        if self.tab == RightPanelTab::Terminal {
            self.terminal.update(cx, |p, cx| p.ensure_started(cx));
        }

        let card_bg = to_hsla(self.tokens.shell_card);
        let divider = to_hsla(self.tokens.shell_divider);
        let body: AnyElement = match &self.tab {
            RightPanelTab::Files | RightPanelTab::File => self.files.clone().into_any_element(),
            RightPanelTab::Diff => self.ensure_diff(cx).into_any_element(),
            RightPanelTab::Terminal => self.terminal.clone().into_any_element(),
            RightPanelTab::Browser => {
                if declarative_browser::is_enabled() {
                    self.ensure_declarative_browser(window, cx)
                        .into_any_element()
                } else {
                    match self.active_browser {
                        Some(id) => self.ensure_browser(id, window, cx).into_any_element(),
                        None => div().into_any_element(),
                    }
                }
            }
            RightPanelTab::Api => {
                match self.ensure_addon_host(addons::API_CLIENT_ADDON_ID, window, cx) {
                    Some(host) => host.into_any_element(),
                    None => {
                        chrome::empty_state(&self.tokens, "The API panel add-on is not installed.")
                            .into_any_element()
                    }
                }
            }
            #[cfg(feature = "panel-database")]
            RightPanelTab::Database => self.ensure_database(window, cx).into_any_element(),
            #[cfg(not(feature = "panel-database"))]
            RightPanelTab::Database => chrome::empty_state(
                &self.tokens,
                "The Database panel is not enabled in this build.",
            )
            .into_any_element(),
            RightPanelTab::Mcp => match self.ensure_addon_host(addons::MCP_ADDON_ID, window, cx) {
                Some(host) => host.into_any_element(),
                None => chrome::empty_state(&self.tokens, "The MCP panel add-on is not installed.")
                    .into_any_element(),
            },
            RightPanelTab::Tasks => self.render_tasks_surface(window, cx),
            RightPanelTab::PullRequests => self.render_pull_request_surface(true, window, cx),
            RightPanelTab::PullRequest => self.render_pull_request_surface(false, window, cx),
            RightPanelTab::LinkedItems => {
                match self.ensure_addon_host(addons::LINKED_ITEMS_ADDON_ID, window, cx) {
                    Some(host) => host.into_any_element(),
                    None => chrome::empty_state(
                        &self.tokens,
                        "The Linked items panel add-on is not installed.",
                    )
                    .into_any_element(),
                }
            }
            RightPanelTab::Device => self.ensure_device(window, cx).into_any_element(),
            RightPanelTab::Addon(id) => {
                let id = id.clone();
                if id == addons::TASKS_ADDON_ID {
                    self.render_tasks_surface(window, cx)
                } else if id == addons::PULL_REQUEST_ADDON_ID {
                    self.render_pull_request_surface(false, window, cx)
                } else {
                    match self.ensure_addon_host(&id, window, cx) {
                        Some(host) => host.into_any_element(),
                        None => chrome::empty_state(
                            &self.tokens,
                            format!("Add-on panel \"{id}\" is not installed."),
                        )
                        .into_any_element(),
                    }
                }
            }
        };

        let surface_label = header::panel_tab_label(&self.tab, &self.addons).to_owned();
        let surface_ax_id = gpui_kit::SharedString::from(format!(
            "panel.surface.{}",
            match &self.tab {
                RightPanelTab::Addon(id) => format!("addon.{id}"),
                _ => surface_label.to_ascii_lowercase().replace(' ', "-"),
            }
        ));
        let wrapped_body = div()
            .id(gpui_kit::SharedString::from(format!(
                "right-panel-surface-{surface_label}"
            )))
            .a11y(gpui_kit::Role::TabPanel, surface_ax_id, surface_label)
            .flex_1()
            .min_h_0()
            .w_full()
            .child(body);

        if !self.chrome {
            return v_flex()
                .size_full()
                .children(self.render_mcp_legacy_recovery_banner(cx))
                .child(wrapped_body);
        }
        v_flex()
            .size_full()
            .bg(card_bg)
            .child(self.render_tabs(cx))
            .child(div().w_full().h(px(1.0)).bg(divider))
            .children(self.render_mcp_legacy_recovery_banner(cx))
            .child(wrapped_body)
    }
}

impl RightPanel {
    /// Renders a trusted local-only recovery banner above the packaged `mcp-addon` surface when
    /// unassigned legacy raw-key servers exist for the shown project. Shows only a neutral count
    /// and destination; never reachable by agents.
    fn render_mcp_legacy_recovery_banner(&self, cx: &mut Context<'_, Self>) -> Option<AnyElement> {
        #[cfg(not(feature = "panel-mcp"))]
        {
            let _ = cx;
            None
        }
        #[cfg(feature = "panel-mcp")]
        {
            let is_mcp_surface = (self.tab == RightPanelTab::Mcp
                || matches!(&self.tab, RightPanelTab::Addon(id) if id == addons::MCP_ADDON_ID))
                && matches!(
                    addons::current_mcp_addon_route(&self.addons),
                    addons::McpAddonRoute::Official(_)
                );
            if !is_mcp_surface {
                return None;
            }
            let owner = self.owner.clone()?;
            let raw_pid = self.project_id.clone()?;
            let scoped_key = self.mcp_project_key.clone()?;
            let count = conn_mcp_client::disk::unclaimed_legacy_server_count(
                &owner.environment,
                &raw_pid,
                &scoped_key,
            )?;
            let target = (owner.clone(), raw_pid.clone(), scoped_key);
            let confirming = self.mcp_legacy_confirm.as_ref() == Some(&target);
            let label = format!(
                "{count} legacy saved MCP server{} found for {raw_pid} — assign to {}?",
                if count == 1 { "" } else { "s" },
                owner.environment
            );
            let bg = to_hsla(self.tokens.shell_card);
            let border = to_hsla(self.tokens.shell_divider);
            let fg = to_hsla(self.tokens.foreground);
            let muted = to_hsla(self.tokens.muted_foreground);

            let mut actions = h_flex().items_center().gap_2();
            if confirming {
                actions = actions
                    .child(
                        div()
                            .id("mcp-legacy-confirm")
                            .px_2()
                            .py_1()
                            .rounded_sm()
                            .cursor_pointer()
                            .text_xs()
                            .text_color(fg)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let (expected_owner, expected_raw, expected_scoped) =
                                    target.clone();
                                if this.owner.as_ref() != Some(&expected_owner)
                                    || this.project_id.as_deref() != Some(expected_raw.as_str())
                                    || this.mcp_project_key.as_deref()
                                        != Some(expected_scoped.as_str())
                                {
                                    this.mcp_legacy_confirm = None;
                                    cx.notify();
                                    return;
                                }
                                match conn_mcp_client::disk::assign_legacy_project_on_disk(
                                    &expected_owner.environment,
                                    &expected_raw,
                                    &expected_scoped,
                                ) {
                                    Ok(true) => {
                                        this.mcp_legacy_confirm = None;
                                        this.mcp_legacy_error = None;
                                        if let Some(host) =
                                            this.addon_hosts.get(addons::MCP_ADDON_ID).cloned()
                                        {
                                            host.update(cx, |panel, cx| {
                                                panel.refresh_mcp_servers(cx);
                                            });
                                        }
                                        this.sync_web_panel_contexts(cx);
                                    }
                                    Ok(false) => {
                                        this.mcp_legacy_confirm = None;
                                    }
                                    Err(err) => {
                                        this.mcp_legacy_confirm = None;
                                        this.mcp_legacy_error = Some(err);
                                    }
                                }
                                cx.notify();
                            }))
                            .child("Confirm assign"),
                    )
                    .child(
                        div()
                            .id("mcp-legacy-cancel")
                            .px_2()
                            .py_1()
                            .rounded_sm()
                            .cursor_pointer()
                            .text_xs()
                            .text_color(muted)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.mcp_legacy_confirm = None;
                                this.mcp_legacy_error = None;
                                cx.notify();
                            }))
                            .child("Cancel"),
                    );
            } else {
                let target_start = target;
                actions = actions.child(
                    div()
                        .id("mcp-legacy-assign")
                        .px_2()
                        .py_1()
                        .rounded_sm()
                        .cursor_pointer()
                        .text_xs()
                        .text_color(fg)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.mcp_legacy_confirm = Some(target_start.clone());
                            this.mcp_legacy_error = None;
                            cx.notify();
                        }))
                        .child("Assign to this environment"),
                );
            }

            let mut banner = v_flex()
                .w_full()
                .px_3()
                .py_2()
                .gap_1()
                .bg(bg)
                .border_b_1()
                .border_color(border)
                .child(
                    h_flex()
                        .w_full()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(div().text_xs().text_color(fg).child(label))
                        .child(actions),
                );
            if let Some(err) = &self.mcp_legacy_error {
                banner = banner.child(div().text_xs().text_color(muted).child(err.clone()));
            }
            Some(banner.into_any_element())
        }
    }
}

/// Handles trusted bundled web-panel host actions.
impl RightPanel {
    fn handle_web_panel_host_action(
        &mut self,
        owner: Option<conn_state::PanelOwner>,
        action: &web_host_bridge::HostPanelAction,
        cx: &mut Context<'_, Self>,
    ) {
        if let web_host_bridge::HostPanelAction::OpenTab { url, background } = action {
            cx.emit(RightPanelEvent::OpenPanelBrowserTab {
                owner,
                url: url.clone(),
                background: *background,
            });
            return;
        }
        // Ignore foreground shell actions coming from a background parked panel of another thread.
        if owner.is_some() && self.owner != owner {
            return;
        }
        match action {
            web_host_bridge::HostPanelAction::OpenPullRequest {
                project_id,
                host,
                repository,
                number,
                url,
            } => {
                let Some(project_id) = project_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .or_else(|| self.project_id.clone())
                else {
                    open_external(url);
                    return;
                };
                let args = serde_json::json!({
                    "projectId": project_id,
                    "host": host,
                    "repository": repository,
                    "number": number,
                    "url": url,
                });
                self.dispatch_or_queue_pr_command(
                    PrAddonMode::Detail,
                    "open_pull_request",
                    args,
                    cx,
                );
                self.set_tab_internal(RightPanelTab::PullRequest, false, cx);
                cx.emit(RightPanelEvent::OpenTab(RightPanelTab::PullRequest));
            }
            web_host_bridge::HostPanelAction::OpenPullRequestsInbox => {
                self.dispatch_or_queue_pr_command(
                    PrAddonMode::Inbox,
                    "open_inbox",
                    serde_json::json!({}),
                    cx,
                );
                self.set_tab_internal(RightPanelTab::PullRequests, false, cx);
                cx.emit(RightPanelEvent::OpenTab(RightPanelTab::PullRequests));
            }
            web_host_bridge::HostPanelAction::OpenIssue { url, .. }
            | web_host_bridge::HostPanelAction::OpenExternal { url } => open_external(url),
            web_host_bridge::HostPanelAction::SendPrompt { prompt } => {
                cx.emit(RightPanelEvent::SendPrompt(prompt.clone()));
            }
            web_host_bridge::HostPanelAction::OpenTaskAgent {
                environment_id,
                thread_id,
                task_id,
                agent_label,
                agent_role,
            } => {
                if let Some(id) = task_id {
                    self.selected_task_id = Some(*id);
                }
                self.task_agent_overlay = Some(TaskAgentOverlayState {
                    task_id: *task_id,
                    title: agent_label
                        .clone()
                        .unwrap_or_else(|| "Task agent".to_owned()),
                    detail: agent_role.clone().unwrap_or_default(),
                    chat: None,
                });
                self.sync_surface_visibility(cx);
                cx.emit(RightPanelEvent::OpenTaskAgent {
                    environment_id: environment_id.clone(),
                    thread_id: thread_id.clone(),
                });
                cx.notify();
            }
            web_host_bridge::HostPanelAction::CloseTaskAgent => {
                self.task_agent_overlay = None;
                self.sync_surface_visibility(cx);
                cx.emit(RightPanelEvent::CloseTaskAgent);
                cx.notify();
            }
            web_host_bridge::HostPanelAction::OpenTab { .. } => {}
        }
    }
    fn render_tasks_surface(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        if let Some(overlay) = &self.task_agent_overlay {
            let entity = cx.entity();
            let on_board_entity = entity.clone();
            let on_task_entity = entity;
            return render_task_agent_overlay(
                &self.tokens,
                overlay,
                TaskAgentOverlayCallbacks {
                    on_board: Rc::new(move |_, cx| {
                        on_board_entity.update(cx, |this, cx| {
                            this.task_agent_overlay = None;
                            this.selected_task_id = None;
                            if let Some(host) =
                                this.addon_hosts.get(addons::TASKS_ADDON_ID).cloned()
                            {
                                host.update(cx, |panel, cx| {
                                    let rx = panel.invoke_tool_with(
                                        "close_task",
                                        serde_json::json!({}),
                                        web_panel::TOOL_CALL_TIMEOUT,
                                        web_panel::ToolCallContextScope::Any,
                                        cx,
                                    );
                                    cx.spawn(async move |_, _| {
                                        let _ = rx.await;
                                    })
                                    .detach();
                                });
                            }
                            this.sync_surface_visibility(cx);
                            cx.emit(RightPanelEvent::CloseTaskAgent);
                            cx.notify();
                        });
                    }),
                    on_task: Rc::new(move |_, cx| {
                        on_task_entity.update(cx, |this, cx| {
                            this.task_agent_overlay = None;
                            this.sync_surface_visibility(cx);
                            cx.emit(RightPanelEvent::CloseTaskAgent);
                            cx.notify();
                        });
                    }),
                },
            );
        }
        match self.ensure_addon_host(addons::TASKS_ADDON_ID, window, cx) {
            Some(host) => {
                if let Some(task_id) = self.pending_open_task_id.take() {
                    host.update(cx, |panel, cx| {
                        let rx = panel.invoke_tool_with(
                            "open_task",
                            serde_json::json!({ "taskId": task_id }),
                            web_panel::TOOL_CALL_TIMEOUT,
                            web_panel::ToolCallContextScope::Any,
                            cx,
                        );
                        cx.spawn(async move |_, _| {
                            let _ = rx.await;
                        })
                        .detach();
                    });
                }
                host.into_any_element()
            }
            None => chrome::empty_state(&self.tokens, "The Tasks panel add-on is not installed.")
                .into_any_element(),
        }
    }

    fn render_pull_request_surface(
        &mut self,
        inbox: bool,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        if inbox {
            self.pull_requests_opened = true;
        }
        match self.ensure_addon_host(addons::PULL_REQUEST_ADDON_ID, window, cx) {
            Some(host) => {
                self.flush_pending_pr_command(&host, cx);
                host.into_any_element()
            }
            None => chrome::empty_state(
                &self.tokens,
                if inbox {
                    "The Pull requests panel add-on is not installed."
                } else {
                    "The Pull request panel add-on is not installed."
                },
            )
            .into_any_element(),
        }
    }
}

/// Opens `url` in the default browser.
fn open_external(url: &str) {
    if let Err(err) = std::process::Command::new("open").arg(url).spawn() {
        log::warn!("could not open {url}: {err}");
    }
}

/// Hands the selected thread and its folder to the thread-scoped surfaces.
fn for_each_thread_panel(
    panel: &RightPanel,
    workspace_root: Option<String>,
    thread_id: Option<String>,
    _thread_shell: Option<&conn_state::ThreadShell>,
    cx: &mut Context<'_, RightPanel>,
) {
    if let Some(device) = &panel.device {
        device.update(cx, |p, cx| {
            p.set_thread(workspace_root, thread_id, cx);
        });
    }
}

fn for_each_project_panel(
    panel: &RightPanel,
    project_key: Option<String>,
    workspace_root: Option<String>,
    cx: &mut Context<'_, RightPanel>,
) {
    #[cfg(feature = "panel-database")]
    if let Some(database) = &panel.database {
        database.update(cx, |p, cx| {
            p.set_project(project_key.clone(), workspace_root.clone(), cx);
        });
    }
    #[cfg(not(feature = "panel-database"))]
    let _ = (panel, project_key, workspace_root, cx);
}

#[cfg(feature = "panel-mcp")]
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

#[cfg(test)]
mod right_panel_bridge_tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use conn_state::{PanelOwner, RightPanelTab};
    use conn_theme::Tokens;
    use gpui_kit::AppContext as _;
    use serde_json::json;

    use super::{RightPanel, RightPanelEvent, addons, web_host_bridge, web_panel};
    use web_panel::{WebPanelContext, WebPanelEvent};

    #[gpui_kit::test]
    fn cross_environment_panel_switch_preserves_owner_connections_and_filters_parked_actions(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let tokens = Tokens::derive(&conn_theme::theme_by_id("dark-ocean").expect("theme"));
        cx.update(|cx| {
            gpui_kit::init(cx);
            conn_ui::theme::apply_kit_theme(&tokens, cx);
        });

        let temp = tempfile::TempDir::new().expect("tempdir");
        let bundled = temp.path().join("bundled");
        let pr_dir = bundled.join(web_host_bridge::PULL_REQUEST_ADDON_ID);
        std::fs::create_dir_all(pr_dir.join("dist")).expect("mkdir");
        std::fs::write(pr_dir.join("dist/index.html"), "<!doctype html>").expect("write html");
        std::fs::write(
            pr_dir.join("conn-panel.json"),
            json!({
                "id": web_host_bridge::PULL_REQUEST_ADDON_ID,
                "name": "Pull request",
                "entry": "dist/index.html",
                "capabilities": [
                    web_host_bridge::CAPABILITY_CONN_RPC_PULL_REQUESTS,
                    web_host_bridge::CAPABILITY_CONN_EVENTS_PULL_REQUESTS,
                    web_host_bridge::CAPABILITY_CONN_HOST_ACTIONS
                ]
            })
            .to_string(),
        )
        .expect("write manifest");
        let _user = addons::set_test_panels_dir(temp.path().join("user"));
        let _bundled = addons::set_test_bundled_panels_dir(Some(bundled));

        let (conn_a, _ev_a) = conn_client::Connection::start(
            conn_client::ServerConfig {
                http_base_url: url::Url::parse("http://127.0.0.1:1").expect("url"),
                credential: conn_client::Credential::Bearer("tok-a".to_owned()),
            },
            conn_ui::RT.handle(),
        );
        let (conn_b, _ev_b) = conn_client::Connection::start(
            conn_client::ServerConfig {
                http_base_url: url::Url::parse("http://127.0.0.1:2").expect("url"),
                credential: conn_client::Credential::Bearer("tok-b".to_owned()),
            },
            conn_ui::RT.handle(),
        );

        let owner_a = PanelOwner::new("env-a", "thread-a");
        let owner_b = PanelOwner::new("env-b", "thread-b");
        let addon_id = web_host_bridge::PULL_REQUEST_ADDON_ID;
        let prompts_received = Arc::new(AtomicUsize::new(0));
        let prompts_clone = Arc::clone(&prompts_received);

        let window = cx.update(|cx| {
            cx.open_window(gpui_kit::WindowOptions::default(), |window, cx| {
                let panel = cx.new(|cx| RightPanel::new(tokens.clone(), None, window, cx));
                cx.subscribe(&panel, move |_, event: &RightPanelEvent, _| {
                    if matches!(event, RightPanelEvent::SendPrompt(_)) {
                        prompts_clone.fetch_add(1, Ordering::SeqCst);
                    }
                })
                .detach();
                panel
            })
            .expect("open window")
        });

        let host_a = window
            .update(cx, |panel, window, cx| {
                panel.set_owner(Some(owner_a.clone()), cx);
                panel.set_context(
                    Some("proj-a".to_owned()),
                    None,
                    Some(conn_a.clone()),
                    Some("thread-a".to_owned()),
                    None,
                    cx,
                );
                panel.set_tab(RightPanelTab::Addon(addon_id.to_owned()), cx);
                panel
                    .ensure_owner_web_panel(
                        &owner_a,
                        &RightPanelTab::Addon(addon_id.to_owned()),
                        WebPanelContext::default(),
                        window,
                        cx,
                    )
                    .expect("mount host A")
            })
            .expect("window update");

        let watch_a = cx.read(|cx| {
            let h = host_a.read(cx);
            assert!(
                h.connection_for_test()
                    .as_ref()
                    .is_some_and(|c| c.same_connection(&conn_a)),
                "host A must start with conn_a"
            );
            let mut rx = h.subscribe_connection_for_test();
            let _ = rx.borrow_and_update();
            rx
        });

        let host_b = window
            .update(cx, |panel, window, cx| {
                panel.set_connection(Some(conn_b.clone()), cx);
                assert!(
                    panel
                        .addon_host_for_test(addon_id)
                        .expect("host A still mounted")
                        .read(cx)
                        .connection_for_test()
                        .as_ref()
                        .is_some_and(|c| c.same_connection(&conn_a)),
                    "set_connection must not clobber departing owner's web panel"
                );
                panel.set_owner(Some(owner_b.clone()), cx);
                panel.set_context(
                    Some("proj-b".to_owned()),
                    None,
                    None,
                    Some("thread-b".to_owned()),
                    None,
                    cx,
                );
                let parked_a = panel
                    .parked_addon_host_for_test(&owner_a, addon_id)
                    .expect("host A parked");
                assert!(
                    parked_a
                        .read(cx)
                        .connection_for_test()
                        .as_ref()
                        .is_some_and(|c| c.same_connection(&conn_a)),
                    "parked host A must keep conn_a"
                );
                panel
                    .ensure_owner_web_panel(
                        &owner_b,
                        &RightPanelTab::Addon(addon_id.to_owned()),
                        WebPanelContext::default(),
                        window,
                        cx,
                    )
                    .expect("mount host B")
            })
            .expect("window update");

        cx.read(|cx| {
            assert!(
                host_b.read(cx).connection_for_test().is_none(),
                "disconnected linked thread must not inherit previous environment connection"
            );
        });

        window
            .update(cx, |panel, _, cx| {
                panel.set_owner(Some(owner_a.clone()), cx);
                panel.set_context(
                    Some("proj-a".to_owned()),
                    None,
                    Some(conn_a.clone()),
                    Some("thread-a".to_owned()),
                    None,
                    cx,
                );
            })
            .expect("window update");
        assert!(
            !watch_a.has_changed().unwrap_or(true),
            "re-applying same conn_a must not notify connection_tx"
        );

        cx.update(|cx| {
            host_b.update(cx, |_, cx| {
                cx.emit(WebPanelEvent::HostAction(
                    web_host_bridge::HostPanelAction::SendPrompt {
                        prompt: "from parked B".to_owned(),
                    },
                ));
            });
        });
        cx.run_until_parked();
        assert_eq!(
            prompts_received.load(Ordering::SeqCst),
            0,
            "foreground action from parked owner B must be ignored"
        );

        cx.update(|cx| {
            host_a.update(cx, |_, cx| {
                cx.emit(WebPanelEvent::HostAction(
                    web_host_bridge::HostPanelAction::SendPrompt {
                        prompt: "from active A".to_owned(),
                    },
                ));
            });
        });
        cx.run_until_parked();
        assert_eq!(
            prompts_received.load(Ordering::SeqCst),
            1,
            "foreground action from active owner A must be delivered"
        );
    }

    #[cfg(feature = "panel-api")]
    #[gpui_kit::test]
    fn closing_api_keeps_page_until_save_acknowledgement_or_timeout(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use std::time::Duration;

        use conn_preview_driver::Cdp;
        use conn_state::PanelSurface;
        use serde_json::Value;

        struct Page(tokio::sync::watch::Receiver<bool>);
        impl Cdp for Page {
            fn send(&self, method: &str, params: Value) -> conn_preview_driver::CdpFuture {
                assert_eq!(method, "Runtime.evaluate");
                assert!(
                    params["expression"]
                        .as_str()
                        .unwrap()
                        .contains("flushSavedRequests")
                );
                assert_eq!(params["awaitPromise"], true);
                let mut acknowledged = self.0.clone();
                Box::pin(async move {
                    acknowledged
                        .wait_for(|done| *done)
                        .await
                        .map_err(|e| e.to_string())?;
                    Ok(json!({"result": {"value": true}}))
                })
            }
            fn on_event(
                &self,
                _: conn_preview_driver::EventListener,
            ) -> conn_preview_driver::Subscription {
                unreachable!("no preview attached")
            }
        }

        let tokens = Tokens::derive(&conn_theme::theme_by_id("dark-ocean").unwrap());
        cx.update(|cx| {
            gpui_kit::init(cx);
            conn_ui::theme::apply_kit_theme(&tokens, cx);
        });
        let store = tempfile::tempdir().unwrap();
        let _bundle = addons::set_test_bundled_panels_dir(Some(addons::stage_bundled_api_client(
            store.path(),
        )));
        for responds in [true, false] {
            let (ack, waiting) = tokio::sync::watch::channel(false);
            let (panel, _) = cx.add_window_view(|window, cx| {
                let mut panel = RightPanel::new(tokens.clone(), None, window, cx);
                let context = panel.web_panel_context_for_addon(addons::API_CLIENT_ADDON_ID);
                let addon = addons::find_addon(addons::API_CLIENT_ADDON_ID, &panel.addons).unwrap();
                let mut config = web_panel::WebPanelConfig::for_addon(addon);
                assert!(config.requests_store.is_some());
                config.requests_store = Some(store.path().join("requests.json"));
                let host = cx.new(|cx| {
                    let mut host = web_panel::WebPanelHost::new(
                        config,
                        tokens.clone(),
                        context,
                        panel.card_clip.clone(),
                        window,
                        cx,
                    );
                    host.set_test_page(Arc::new(Page(waiting)));
                    host
                });
                panel
                    .addon_hosts
                    .insert(addons::API_CLIENT_ADDON_ID.into(), host);
                panel
            });
            let surface = panel.update(cx, |panel, cx| {
                let surface = panel.addon_hosts[addons::API_CLIENT_ADDON_ID]
                    .read(cx)
                    .surface_weak();
                panel.close_surface(
                    &PanelSurface::Kind(RightPanelTab::Addon(addons::API_CLIENT_ADDON_ID.into())),
                    cx,
                );
                assert!(!panel.addon_hosts.contains_key(addons::API_CLIENT_ADDON_ID));
                surface
            });
            cx.run_until_parked();
            assert!(
                surface.upgrade().is_some(),
                "keep the closing page alive for its write"
            );
            if responds {
                ack.send(true).unwrap();
            } else {
                cx.executor().advance_clock(Duration::from_secs(2));
            }
            cx.run_until_parked();
            assert!(
                surface.upgrade().is_none(),
                "release the page on acknowledgement or timeout"
            );
        }
    }

    #[cfg(feature = "panel-api")]
    #[gpui_kit::test]
    fn closing_orbit_revokes_nodes_but_switching_tabs_preserves_selection(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use conn_state::PanelSurface;

        let tokens = Tokens::derive(&conn_theme::theme_by_id("dark-ocean").unwrap());
        cx.update(|cx| {
            gpui_kit::init(cx);
            conn_ui::theme::apply_kit_theme(&tokens, cx);
        });
        for shell_close in [false, true] {
            let (panel, _) = cx.add_window_view(|window, cx| {
                let mut panel = RightPanel::new(tokens.clone(), None, window, cx);
                let context = panel.web_panel_context();
                let host = cx.new(|cx| {
                    web_panel::WebPanelHost::new(
                        web_panel::WebPanelConfig {
                            id: "orbit".into(),
                            label: "Orbit".into(),
                            external_url: Some("https://panel-dev.orbit-panel.test:5173".into()),
                            static_root: None,
                            capabilities: vec![super::web_bridge::CAPABILITY_ORBIT_GATEWAY.into()],
                            requests_store: None,
                        },
                        tokens.clone(),
                        context,
                        panel.card_clip.clone(),
                        window,
                        cx,
                    )
                });
                panel.addon_hosts.insert("orbit".into(), host);
                panel
            });
            let relay = panel.read_with(cx, |panel, cx| {
                panel.addon_hosts["orbit"]
                    .read(cx)
                    .nodes_relay_for_test()
                    .unwrap()
            });
            let orbit = PanelSurface::Kind(RightPanelTab::Addon("orbit".into()));
            panel.update(cx, |panel, cx| panel.set_surface(&orbit, cx));
            relay.user_input();
            let selected = relay
                .command(
                    "/api/desktop-nodes/select",
                    br#"{"projectId":89,"instanceId":4197}"#,
                    "http://127.0.0.1:12345",
                )
                .unwrap();
            panel.update(cx, |panel, cx| panel.set_tab(RightPanelTab::Files, cx));
            assert_eq!(
                serde_json::to_value(relay.status()).unwrap()["state"],
                "awaitingBrowser"
            );
            panel.update(cx, |panel, cx| {
                if shell_close {
                    panel.close_surface(&orbit, cx);
                } else {
                    panel.close_tab(&orbit, cx);
                }
                assert!(!panel.addon_hosts.contains_key("orbit"));
            });
            let status = serde_json::to_value(relay.status()).unwrap();
            assert_eq!(status["state"], "detached");
            assert_eq!(status["reason"], "Panel closed");
            let pair = serde_json::to_vec(&json!({
                "selectionId": serde_json::to_value(selected).unwrap()["selectionId"],
                "browserId": uuid::Uuid::new_v4()
            }))
            .unwrap();
            assert_eq!(
                relay
                    .command("/api/desktop-nodes/pair", &pair, "http://127.0.0.1:12345")
                    .err()
                    .unwrap()
                    .0,
                409
            );
        }
    }
}
