//! Browser right-panel surface with Conn's ToolbarGroup navigation controls,
//! soft pill URL bar, and optional CEF-on-demand offscreen-rendered Chromium view.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::fmt;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::runtime_warmup;
use crate::screen_anchor;
use conn_client::Connection;
#[cfg(not(any(test, feature = "test-support")))]
use conn_desktop::vault::VaultClient;
use conn_desktop::vault::{PasskeyAnchor, PasskeyError};
use conn_desktop::vault::{
    VaultLoginField, VaultLoginFillLookup, VaultLoginItem, VaultLoginsResponse, VaultLoginsStatus,
    https_origin,
};
use conn_state::AnnotationRecord;
use conn_theme::Tokens;
use conn_ui::a11y::ConnA11yExt as _;
use conn_web::{
    BrowserView, ContextMenuEvent, CursorKind, Modifiers as WebModifiers,
    MouseButton as WebMouseButton, NewTabRequest, Rect as WebRect, WebRuntime, WebRuntimeState,
};
use gpui_kit::TestSupportExt as _;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::{
    Animation, AnimationExt as _, Context, Entity, EventEmitter, FontWeight, IntoElement,
    ParentElement, Render, Styled, Subscription, Transformation, Window, div, percentage, px,
};
use gpui_kit::{
    CursorStyle, FocusHandle, KeyDownEvent, KeyUpEvent, Modifiers as GpuiModifiers, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, RenderImage, ScrollDelta,
    ScrollEvent, Task, TouchPhase, canvas,
};

use super::annotator_surfaces::{self, SurfaceHitTester};
use super::browser_context_menu::{MenuActions, OpenMenu, render_context_menu};
use super::browser_inline_logins::{
    self as inline, InlineEvent, InlineLogins, KeyOutcome, PickerActions, RowAction,
};
use super::browser_passkeys::{self as passkeys, PasskeyGate, PasskeyMessage, PasskeyOp};
use crate::preview_host::{BrowserHandle, PageFacts};
use conn_annotations::{
    AnnotationAction, AnnotationSubject, AnnotationUiState, QueuePopoverAnchor,
    QueuePopoverCallbacks, is_annotation_toggle_shortcut, render_queue_popover,
};
#[cfg(feature = "panel-web-toolbar")]
use conn_panel_web_toolbar::{WebToolbar, host_script};
use conn_ui::chrome::{self, ConnTooltipExt as _, FloatingSurfaceExt as _};
use conn_ui::color::to_hsla;
use conn_ui::icons::superhero_icon;

mod favicons;
mod history;
mod recent_page;
mod visits;

use self::history::{BrowserHistory, same_page};
use self::visits::{Visit, VisitTracker, now_ms};

const UI_TEXT_PX: f32 = 13.0;
const UI_LINE_HEIGHT_PX: f32 = 20.0;
const TOOLBAR_PAD_Y_PX: f32 = 7.5;
const TOOLBAR_PAD_START_PX: f32 = 8.0;
const TOOLBAR_PAD_END_PX: f32 = TOOLBAR_PAD_START_PX;
const TOOLBAR_HEIGHT_PX: f32 = 32.0;
const TOOLBAR_INNER_PADDING_PX: f32 = 3.0;
const TOOLBAR_BUTTON_SIZE_PX: f32 = 24.0;
const NAV_ICON_SIZE_PX: f32 = 14.0;
const DEFAULT_URL_ENV: &str = "CONN_GPUI_BROWSER_URL";
const DEFAULT_FALLBACK_URL: &str = "about:blank";
/// `PreviewChromeRow`'s address placeholder.
const ADDRESS_PLACEHOLDER: &str = "Search or enter URL";
const SCROLL_LINE_PX: f32 = 40.0;
const OVERLAY_RPC_PREFIX: &str = "__CONN_OVERLAY_RPC__:";
const BROWSER_OVERLAY_BRIDGE_JS: &str = include_str!("browser_overlay_bridge.js");
const CONN_ANNOTATION_OVERLAY_JS: &str = include_str!("../assets/annotation-overlay/inject.js");

#[derive(serde::Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum OverlayBridgeMessage {
    Rpc {
        #[serde(rename = "requestId")]
        request_id: String,
        op: String,
        #[serde(default)]
        payload: serde_json::Value,
    },
    Mode {
        active: bool,
    },
    #[serde(rename = "laravelToolbar", alias = "webToolbar")]
    WebToolbar {
        kind: String,
        #[serde(default)]
        data: serde_json::Value,
        #[serde(default)]
        url: String,
    },
    #[serde(rename = "laravelToolbarDetails", alias = "webToolbarDetails")]
    WebToolbarDetails {
        id: String,
        #[serde(default)]
        raw: serde_json::Value,
    },
    PreviewResult {
        #[serde(rename = "requestId")]
        request_id: String,
        ok: bool,
        #[serde(default)]
        value: serde_json::Value,
        #[serde(default)]
        error: Option<String>,
    },
    /// The focused sign-in field's kind and rectangle, never a value.
    CredentialInline {
        #[serde(default)]
        event: serde_json::Value,
    },
    /// The passkey shim's request or cancel. It holds the page's token and the request options,
    /// never the page's address.
    Passkey {
        token: String,
        op: String,
        id: String,
        #[serde(default)]
        mode: String,
        #[serde(default)]
        options: String,
    },
}

enum BrowserOverlayEvent {
    CredentialInline(InlineEvent),
    /// The page's own icon as PNG, with the address it was reported for.
    Favicon {
        page: String,
        png: Vec<u8>,
    },
    Passkey(PasskeyMessage),
    Rpc {
        request_id: String,
        op: String,
        payload: serde_json::Value,
    },
    Mode(bool),
    WebToolbar {
        kind: String,
        data: serde_json::Value,
        url: String,
    },
    WebToolbarDetails {
        id: String,
        raw: serde_json::Value,
    },
    ToolbarResponse(conn_web::ToolbarResponse),
    LoadStart,
    PreviewResult {
        request_id: String,
        ok: bool,
        value: serde_json::Value,
        error: Option<String>,
    },
    /// The main frame finished a document: its address and CEF's status code.
    LoadEnd {
        url: String,
        status: i32,
    },
    ContextMenu(ContextMenuEvent),
    OpenTab(NewTabRequest),
}

/// Why a browser is told to load an address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Navigation {
    /// The user opened it: the address bar, a link in chat, a Recently used row, an Open URL route.
    /// It goes into the history.
    User,
    /// A tab came back with the address it had: restored at startup, or made again after its
    /// browser was closed. It never goes into the history.
    Restore,
}

/// What a browser tab tells its host.
#[derive(Clone, Debug)]
pub enum BrowserTabEvent {
    /// The tab's title (page title or host) changed.
    TitleChanged,
    /// The page's committed address changed: typed, a link, a redirect, back or forward.
    AddressChanged,
    /// What agents read of the page changed (address, title, loading, history, load failure).
    NavChanged,
    /// The page opened a link in a new tab (`target=_blank`, Cmd-click, middle click).
    OpenTab(NewTabRequest),
}

#[derive(Default)]
struct VaultLoginUiState {
    open: bool,
    loading: bool,
    status: Option<VaultLoginsStatus>,
    items: Vec<VaultLoginItem>,
    /// Vault's icons for `items`, decoded once.
    icons: inline::ItemIcons,
    error: Option<String>,
    feedback: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum RuntimePhase {
    Idle,
    Downloading(u8),
    Starting,
    Running,
    Failed(String),
}

static NEXT_ANNOTATOR_SURFACE_ID: AtomicU64 = AtomicU64::new(1);

/// Lightweight fingerprint of toolbar-owned host chrome state (`Annotations` + `Vault`)
/// so [`super::declarative_browser::DeclarativeBrowserPanel`] only repaints its toolbar
/// when toolbar-visible state changes, never on 60fps CEF page frames.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BrowserChromeSnapshot {
    pub annotating: bool,
    pub queue_open: bool,
    pub project_ready: bool,
    pub confirming_remove: bool,
    pub annotations_revision: u64,
    pub vault_open: bool,
    pub passkey_active: bool,
    pub is_https: bool,
}

/// Browser right-panel surface with navigation toolbar, soft URL field, and
/// on-demand CEF offscreen-rendered view.
pub struct BrowserPanel {
    card_clip: conn_ui::chrome::CardClip,
    tokens: Tokens,
    connection: Option<Connection>,
    project_id: Option<String>,
    /// When true, `DeclarativeBrowserPanel` renders the toolbar chrome around this panel's body.
    hide_toolbar: bool,
    /// Persisted color-scheme emulation applied via CDP `Emulation.setEmulatedMedia`.
    color_scheme: conn_panel_proto::ColorScheme,
    /// Incremented whenever `sync_annotations` updates the project annotation queue.
    annotations_revision: u64,
    url_input: Entity<InputState>,
    url: String,
    /// The URL last written into the address field, so it follows navigation.
    shown_url: String,
    _subscriptions: Vec<Subscription>,
    phase: RuntimePhase,
    focus_handle: FocusHandle,
    view: Rc<RefCell<Option<BrowserView>>>,
    /// Stable surface id published to Annotator while this tab's CEF page is visible.
    annotator_id: String,
    /// Cached CDP hit-tester for the live `BrowserView`.
    hit_tester: Rc<RefCell<Option<Arc<dyn SurfaceHitTester>>>>,
    rendered_frame: Option<(u64, Arc<RenderImage>)>,
    wake_task: Option<Task<()>>,
    overlay_task: Option<Task<()>>,
    overlay_injected_load_count: Cell<Option<u32>>,
    last_bounds: Rc<Cell<Option<WebRect>>>,
    last_scale: Rc<Cell<f32>>,
    creating_view: Rc<Cell<bool>>,
    /// Whether the shell shows this panel (right panel open, Browser tab active).
    /// When false, CEF is marked hidden so it stops painting.
    visible: Rc<Cell<bool>>,
    /// Size and scale last sent to CEF (`(width_px, height_px, scale_bits)`).
    applied_size: Rc<Cell<Option<(i32, i32, u32)>>>,
    /// Hidden state last sent to CEF.
    applied_hidden: Rc<Cell<Option<bool>>>,
    /// Paint rate last sent to CEF, from the display's refresh rate.
    applied_frame_rate: Rc<Cell<Option<i32>>>,
    /// Sub-pixel trackpad scroll carried between wheel events.
    wheel: conn_web::WheelAccumulator,
    /// Pending `preview_*` JS evaluations / snapshots / actions awaiting console reply.
    pending_preview:
        HashMap<String, tokio::sync::oneshot::Sender<Result<serde_json::Value, String>>>,
    #[cfg(feature = "automation")]
    preview_seq: u64,
    /// Shared project annotations queue & click-to-annotate state.
    annotations: AnnotationUiState,
    /// Vault login autofill popover state for HTTPS pages.
    vault_logins: VaultLoginUiState,
    /// The picker under a focused sign-in field of an HTTPS page.
    inline_logins: InlineLogins,
    /// The tab's passkey ceremony, if Vault is being waited for.
    passkeys: PasskeyGate,
    /// The token of the page the main frame shows, set by the browser as each document starts.
    passkey_token: passkeys::SharedToken,
    /// The window this panel last drew in. A passkey request asks it where the page area is on
    /// screen, so Vault can open its panel there.
    window_handle: Option<gpui_kit::AnyWindowHandle>,
    /// Replies sent to the page's passkey shim, view or not, so tests can read them.
    #[cfg(any(test, feature = "test-support"))]
    passkey_replies: RefCell<Vec<String>>,
    /// The Laravel debug bar under the page (`x-toolbar` headers and `__LARAVEL_TOOLBAR_DATA__`).
    #[cfg(feature = "panel-web-toolbar")]
    laravel_toolbar: Entity<WebToolbar>,
    /// The toolbar's overflow menu (`PreviewMoreMenu`) is open.
    more_menu_open: bool,
    /// A task follows the runtime warm-up and updates `phase`.
    polling_runtime: bool,
    /// The page's right-click menu while it is open. Dropping it cancels it.
    context_menu: Option<OpenMenu>,
    /// The user has asked for a page (typed an address, used back, forward or reload, or clicked
    /// in the page), so a load is theirs and the reload button may spin.
    user_load: bool,
    /// The project history this panel feeds: the addresses it opens, and their titles.
    visits: VisitTracker,
    /// Redraws the new-tab page when any panel changes the app's history. Dropping it stops it.
    _history_changes: Task<()>,
    /// The history revision the new-tab page last drew, so a change this panel already shows does
    /// not draw it twice.
    shown_history_revision: Cell<u64>,
    /// What agents read of this page (`preview_status`): thread-safe, and the same handle across
    /// the browsers the panel closes and makes again for this tab.
    host_handle: Arc<BrowserHandle>,
    /// The tab title last reported with [`BrowserTabEvent::TitleChanged`].
    reported_title: String,
    /// The address last reported with [`BrowserTabEvent::AddressChanged`].
    reported_url: String,
    /// `__connAnnotationsChanged` calls, CEF view or not, so tests can count them.
    #[cfg(any(test, feature = "test-support"))]
    annotation_scripts: Cell<usize>,
    /// What the page's overlay was answered, by request id, so tests can read it.
    #[cfg(any(test, feature = "test-support"))]
    overlay_replies: std::cell::RefCell<Vec<(String, Result<serde_json::Value, String>)>>,
    /// A page loaded while hidden; its bridge and pins go in when it shows.
    load_injection_pending: bool,
    /// A page started loading while hidden; the debug bar's host script goes in when it shows.
    host_script_pending: bool,
    #[cfg(any(test, feature = "test-support"))]
    host_scripts: Cell<usize>,
    /// The automation hook needs this page while it is hidden, so its view is made anyway.
    view_while_hidden: Rc<Cell<bool>>,
    /// Preview requests the automation hook sent this page, view or not.
    #[cfg(all(any(test, feature = "test-support"), feature = "automation"))]
    preview_requests: Cell<usize>,
    #[cfg(any(test, feature = "test-support"))]
    bridge_injections: Cell<usize>,
    #[cfg(any(test, feature = "test-support"))]
    overlay_injections: Cell<usize>,
    /// Fields the Vault fill path put into the page, in order.
    #[cfg(any(test, feature = "test-support"))]
    filled: RefCell<Vec<VaultLoginField>>,
    #[cfg(any(test, feature = "test-support"))]
    sent_pointer: Vec<(&'static str, i32, i32)>,
}

impl EventEmitter<AnnotationAction> for BrowserPanel {}
impl EventEmitter<BrowserTabEvent> for BrowserPanel {}

impl Drop for BrowserPanel {
    fn drop(&mut self) {
        self.hit_tester.borrow_mut().take();
        annotator_surfaces::remove(&self.annotator_id);
    }
}

impl fmt::Debug for BrowserPanel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BrowserPanel")
            .field("url", &self.url)
            .finish_non_exhaustive()
    }
}

impl BrowserPanel {
    pub fn new(
        tokens: Tokens,
        connection: Option<Connection>,
        card_clip: conn_ui::chrome::CardClip,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let initial_url = default_browser_url();
        let url_input = cx.new(|cx| {
            let mut input = InputState::new(window, cx).placeholder(ADDRESS_PLACEHOLDER);
            input.set_value(address_text(&initial_url), window, cx);
            input
        });

        let mut subscriptions = Vec::new();
        subscriptions.push(cx.subscribe_in(
            &url_input,
            window,
            |this, input, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    let raw = input.read(cx).value().to_string();
                    let normalized = normalize_url(&raw);
                    if address_text(&normalized) != raw {
                        let value = address_text(&normalized);
                        input.update(cx, |state, cx| state.set_value(value, window, cx));
                    }
                    this.navigate(normalized, cx);
                }
            },
        ));

        let focus_handle = cx.focus_handle();
        subscriptions.push(cx.on_focus(&focus_handle, window, |this, _window, _cx| {
            if let Some(view) = this.view.borrow().as_ref() {
                view.set_focus(true);
            }
        }));
        subscriptions.push(cx.on_blur(&focus_handle, window, |this, _window, _cx| {
            if let Some(view) = this.view.borrow().as_ref() {
                view.set_focus(false);
            }
        }));

        // A closed tab releases this panel: free its last frame from the sprite atlas (only a
        // newer frame frees the one before) and close its Chromium browser.
        cx.on_release(|this: &mut Self, cx| this.release(cx))
            .detach();

        let annotations = AnnotationUiState::new(AnnotationSubject::Page, window, cx, |_, _, _| {});
        let view = Rc::new(RefCell::new(None));
        let last_bounds = Rc::new(Cell::new(None));
        #[cfg(feature = "panel-web-toolbar")]
        let laravel_toolbar = cx.new(|cx| {
            let clip = card_clip.clone();
            WebToolbar::new(tokens.clone(), view.clone(), last_bounds.clone(), cx)
                .with_frame_corners(move |bounds| clip.frame_corners(bounds))
        });

        // The history is shared by every panel and window: a page another panel records, titles
        // or removes shows here as soon as it changes, with no polling. A panel that does not show
        // the new-tab page has nothing to redraw.
        let mut history_changes = BrowserHistory::global().subscribe();
        let history_task = cx.spawn(async move |this, cx| {
            while history_changes.changed().await.is_ok() {
                let alive = this.update(cx, |panel, cx| {
                    if panel.visible.get()
                        && panel.recent_page_visible()
                        && panel.shown_history_revision.get() != BrowserHistory::global().revision()
                    {
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        });

        Self {
            card_clip,
            tokens,
            connection,
            project_id: None,
            hide_toolbar: false,
            color_scheme: conn_panel_proto::ColorScheme::System,
            annotations_revision: 0,
            url_input,
            shown_url: initial_url.clone(),
            url: initial_url,
            _subscriptions: subscriptions,
            phase: initial_phase(),
            focus_handle,
            view,
            annotator_id: format!(
                "browser.tab.{}",
                NEXT_ANNOTATOR_SURFACE_ID.fetch_add(1, Ordering::Relaxed)
            ),
            hit_tester: Rc::new(RefCell::new(None)),
            rendered_frame: None,
            wake_task: None,
            overlay_task: None,
            overlay_injected_load_count: Cell::new(None),
            last_bounds,
            last_scale: Rc::new(Cell::new(window.scale_factor().max(1.0))),
            creating_view: Rc::new(Cell::new(false)),
            visible: Rc::new(Cell::new(false)),
            applied_size: Rc::new(Cell::new(None)),
            applied_hidden: Rc::new(Cell::new(None)),
            applied_frame_rate: Rc::new(Cell::new(None)),
            wheel: conn_web::WheelAccumulator::default(),
            pending_preview: HashMap::new(),
            #[cfg(feature = "automation")]
            preview_seq: 0,
            annotations,
            vault_logins: VaultLoginUiState::default(),
            inline_logins: InlineLogins::default(),
            passkeys: PasskeyGate::default(),
            passkey_token: passkeys::SharedToken::default(),
            window_handle: None,
            #[cfg(any(test, feature = "test-support"))]
            passkey_replies: RefCell::new(Vec::new()),
            #[cfg(feature = "panel-web-toolbar")]
            laravel_toolbar,
            more_menu_open: false,
            polling_runtime: false,
            context_menu: None,
            user_load: false,
            visits: VisitTracker::default(),
            _history_changes: history_task,
            shown_history_revision: Cell::new(0),
            host_handle: Arc::new(BrowserHandle::default()),
            reported_title: String::new(),
            reported_url: String::new(),
            #[cfg(any(test, feature = "test-support"))]
            annotation_scripts: Cell::new(0),
            #[cfg(any(test, feature = "test-support"))]
            overlay_replies: std::cell::RefCell::default(),
            load_injection_pending: false,
            host_script_pending: false,
            #[cfg(any(test, feature = "test-support"))]
            host_scripts: Cell::new(0),
            view_while_hidden: Rc::new(Cell::new(false)),
            #[cfg(all(any(test, feature = "test-support"), feature = "automation"))]
            preview_requests: Cell::new(0),
            #[cfg(any(test, feature = "test-support"))]
            bridge_injections: Cell::new(0),
            #[cfg(any(test, feature = "test-support"))]
            overlay_injections: Cell::new(0),
            #[cfg(any(test, feature = "test-support"))]
            filled: RefCell::new(Vec::new()),
            #[cfg(any(test, feature = "test-support"))]
            sent_pointer: Vec::new(),
        }
        .with_reported_title()
    }

    fn release(&mut self, cx: &mut gpui_kit::App) {
        self.hit_tester.borrow_mut().take();
        annotator_surfaces::remove(&self.annotator_id);
        if let Some((_, image)) = self.rendered_frame.take() {
            cx.defer(move |cx| cx.drop_image(image, None));
        }
        self.wake_task = None;
        self.overlay_task = None;
        self.host_handle.set_control(None);
        // Closing the tab ends a ceremony Vault is still showing.
        self.passkeys.cancel();
        let view = self.view.borrow_mut().take();
        if let Some(view) = view {
            view.close();
        }
    }

    fn with_reported_title(mut self) -> Self {
        self.reported_title = self.tab_title();
        self
    }

    /// Names the project whose history this panel reads and feeds, and the host its environment
    /// runs on (so a page on that host is the page on `localhost`). An absent or empty key means
    /// the context is still loading: addresses opened meanwhile wait and are recorded once it is
    /// known. The history is the app's own, so this is also where the new-tab rows come from.
    pub fn set_history_context(
        &mut self,
        project_key: Option<String>,
        environment_hostname: Option<String>,
        cx: &mut Context<'_, Self>,
    ) {
        for visit in self.visits.set_context(project_key, environment_hostname) {
            self.record_visit(&visit);
        }
        self.sync_history_title();
        cx.notify();
    }

    fn record_visit(&self, visit: &Visit) {
        if let Some(key) = self.visits.project_key() {
            BrowserHistory::global().record_visit(
                key,
                &visit.url,
                visit.at_ms,
                self.visits.environment_hostname(),
            );
        }
    }

    /// Gives the history the title of the opened page, once Chromium has settled on that address.
    /// It never adds a page, so a page removed from the history stays out.
    fn sync_history_title(&mut self) {
        if !self.visits.is_watching() {
            return;
        }
        let (url, title) = {
            let guard = self.view.borrow();
            let Some(view) = guard.as_ref() else {
                return;
            };
            (view.url(), view.title())
        };
        if let Some((opened, title)) = self.visits.title_for(&url, &title)
            && let Some(key) = self.visits.project_key()
        {
            BrowserHistory::global().set_title(
                key,
                &opened,
                &title,
                self.visits.environment_hostname(),
            );
        }
    }

    /// The main frame settled on `url`. This never records a visit: it only lets the title of the
    /// address the user opened follow, when this is that page and it loaded.
    fn page_settled(&mut self, url: &str, status: i32) {
        let failed = self
            .view
            .borrow()
            .as_ref()
            .is_some_and(|view| view.load_error().is_some());
        let host = self.visits.environment_hostname().map(str::to_owned);
        self.visits
            .load_finished(url, status, failed, |opened, page| {
                same_page(opened, page, host.as_deref())
            });
        self.sync_history_title();
    }

    /// The project key this panel keeps its history under, once the app named it.
    #[cfg(any(test, feature = "test-support"))]
    pub fn history_context_for_test(&self) -> Option<String> {
        self.visits.project_key().map(str::to_owned)
    }

    /// `(address, title)` of the pages the app's history holds under `key`, newest first.
    #[cfg(any(test, feature = "test-support"))]
    pub fn history_for_test(key: &str) -> Vec<(String, Option<String>)> {
        BrowserHistory::global()
            .recent(key, history::MAX_ENTRIES_PER_PROJECT)
            .into_iter()
            .map(|entry| (entry.url, entry.title))
            .collect()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn target_url(&self) -> &str {
        &self.url
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn visible_for_test(&self) -> bool {
        self.visible.get()
    }

    /// Feeds the page's watcher message (the JSON `credentialInline` carries) as the console
    /// bridge would after parsing. Malformed ones are dropped, as there.
    #[cfg(any(test, feature = "test-support"))]
    pub fn inline_event_for_test(&mut self, event: &serde_json::Value, cx: &mut Context<'_, Self>) {
        if let Some(event) = inline::parse_inline_event(event) {
            self.on_inline_event(event, cx);
        }
    }

    /// A plain key press; `true` when the picker took it.
    #[cfg(any(test, feature = "test-support"))]
    pub fn inline_key_for_test(&mut self, key: &str, cx: &mut Context<'_, Self>) -> bool {
        self.handle_inline_key(key, cx)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn inline_shown_for_test(&self) -> bool {
        self.inline_logins.shown()
    }

    /// The picker's rows as their accessible labels.
    #[cfg(any(test, feature = "test-support"))]
    pub fn inline_labels_for_test(&self) -> Vec<String> {
        self.inline_logins.labels()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn filled_for_test(&self) -> Vec<VaultLoginField> {
        self.filled.borrow().clone()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn annotations_for_test(&self) -> &AnnotationUiState {
        &self.annotations
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn focus_for_test(&self, window: &mut Window, cx: &mut Context<'_, Self>) {
        window.focus(&self.focus_handle, cx);
    }

    /// A request from the page's annotation overlay (`__CONN_ANNOTATIONS__.submit` and the
    /// others), as the page sends it.
    #[cfg(any(test, feature = "test-support"))]
    pub fn overlay_rpc_for_test(
        &mut self,
        request_id: &str,
        op: &str,
        payload: serde_json::Value,
        cx: &mut Context<'_, Self>,
    ) {
        self.handle_overlay_rpc(request_id.to_owned(), op.to_owned(), payload, cx);
    }

    /// What the page's overlay was answered so far.
    #[cfg(any(test, feature = "test-support"))]
    pub fn overlay_replies_for_test(&self) -> Vec<(String, Result<serde_json::Value, String>)> {
        self.overlay_replies.borrow().clone()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn annotation_scripts(&self) -> usize {
        self.annotation_scripts.get()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn project_for_test(&self) -> Option<&str> {
        self.project_id.as_deref()
    }

    /// The tab strip's title (`surfaceTitle`): the page title, else its host, else Browser.
    pub fn tab_title(&self) -> String {
        let view = self.view.borrow();
        match view.as_ref() {
            Some(view) => conn_state::browser_tab_title(&view.title(), &view.url()),
            None => conn_state::browser_tab_title("", &self.url),
        }
    }

    /// Whether the page's title, address, loading or history state changed since `seen`, which
    /// it then records. A wake with no change is a new frame.
    fn page_state_changed(&self, seen: &mut Option<u64>) -> bool {
        let current = self
            .view
            .borrow()
            .as_ref()
            .map(BrowserView::page_state_generation);
        page_state_advanced(current, seen)
    }

    /// Tells the host when the tab title or the committed address changed.
    fn report_title(&mut self, cx: &mut Context<'_, Self>) {
        let title = self.tab_title();
        if title != self.reported_title {
            self.reported_title = title;
            cx.emit(BrowserTabEvent::TitleChanged);
        }
        let url = self.current_url();
        if url != self.reported_url {
            self.reported_url = url;
            cx.emit(BrowserTabEvent::AddressChanged);
        }
        if self.host_handle.set_facts(self.page_facts()) {
            cx.emit(BrowserTabEvent::NavChanged);
        }
        // A title can arrive after the page settles.
        self.sync_history_title();
    }

    /// What agents read of the page now.
    fn page_facts(&self) -> PageFacts {
        let view = self.view.borrow();
        let Some(view) = view.as_ref() else {
            let blank = is_blank_page(&self.url);
            return PageFacts {
                url: if blank {
                    String::new()
                } else {
                    self.url.clone()
                },
                loading: self.user_load && !blank,
                ..PageFacts::default()
            };
        };
        let url = Some(view.url())
            .filter(|u| !u.is_empty())
            .unwrap_or_else(|| self.url.clone());
        let blank = is_blank_page(&url);
        PageFacts {
            loading: view.is_loading() && !blank,
            title: view.title(),
            url: if blank { String::new() } else { url },
            can_go_back: view.can_go_back(),
            can_go_forward: view.can_go_forward(),
            load_error: view
                .load_error()
                .map(|error| (i64::from(error.code), error.text)),
        }
    }

    /// Shares the tab's handle with the preview host, so one handle serves the tab for as long
    /// as the tab lives.
    pub fn set_host_handle(&mut self, handle: Arc<BrowserHandle>) {
        if !Arc::ptr_eq(&self.host_handle, &handle) {
            self.host_handle.set_control(None);
        }
        handle.set_control(self.view.borrow().as_ref().and_then(BrowserView::control));
        handle.set_facts(self.page_facts());
        self.host_handle = handle;
    }

    /// Returns the shared [`BrowserHandle`] attached to this panel.
    #[cfg(any(test, feature = "test-support"))]
    pub fn host_handle(&self) -> Arc<BrowserHandle> {
        Arc::clone(&self.host_handle)
    }

    /// Detaches the current [`BrowserHandle`] (used when a declarative surface is unbound).
    pub fn clear_host_handle(&mut self) {
        self.host_handle.set_control(None);
        self.host_handle = Arc::new(BrowserHandle::default());
    }

    /// Hides the built-in toolbar row when `DeclarativeBrowserPanel` supplies the toolbar chrome.
    pub fn set_hide_toolbar(&mut self, hide: bool, cx: &mut Context<'_, Self>) {
        if self.hide_toolbar != hide {
            self.hide_toolbar = hide;
            cx.notify();
        }
    }

    /// Returns whether page annotation mode is currently active.
    #[must_use]
    pub fn is_annotating(&self) -> bool {
        self.annotations.annotating
    }

    /// Returns the persisted color-scheme override for this page.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn color_scheme(&self) -> conn_panel_proto::ColorScheme {
        self.color_scheme
    }

    /// Sets the page's emulated `prefers-color-scheme` via CDP and persists it across view creation.
    pub fn set_color_scheme(
        &mut self,
        scheme: conn_panel_proto::ColorScheme,
        cx: &mut Context<'_, Self>,
    ) {
        self.color_scheme = scheme;
        if let Some(view) = self.view.borrow().as_ref() {
            apply_color_scheme(view, scheme);
        }
        cx.notify();
    }

    /// Queues an initial URL before CEF creates a view, if the tab is still blank.
    pub fn queue_initial_url(&mut self, url: String) -> bool {
        if self.view.borrow().is_none() && is_blank_page(&self.url) {
            self.url = normalize_url(&url);
            self.user_load = !is_blank_page(&self.url);
            true
        } else {
            false
        }
    }

    /// Syncs navigation facts after an external `preview_host` agent operation.
    pub fn sync_from_agent(&mut self, navigated_url: Option<String>, cx: &mut Context<'_, Self>) {
        if let Some(url) = navigated_url
            && (self.view.borrow().is_none() || is_blank_page(&self.current_url()))
            && self.url != url
        {
            self.url = url;
            self.user_load = !is_blank_page(&self.url);
        }
        self.report_title(cx);
        cx.notify();
    }

    /// Dismisses host-rendered toolbar popovers (annotations queue and Vault logins).
    pub fn dismiss_chrome_popovers(&mut self, cx: &mut Context<'_, Self>) {
        let mut changed = false;
        if self.annotations.queue_open || self.annotations.confirming_remove {
            self.annotations.queue_open = false;
            self.annotations.confirming_remove = false;
            changed = true;
        }
        if self.vault_logins.open {
            self.vault_logins.open = false;
            changed = true;
        }
        if changed {
            cx.notify();
        }
    }

    /// Snapshot of toolbar-visible host chrome state for declarative host change detection.
    #[must_use]
    pub fn chrome_snapshot(&self) -> BrowserChromeSnapshot {
        BrowserChromeSnapshot {
            annotating: self.annotations.annotating,
            queue_open: self.annotations.queue_open,
            project_ready: self.annotations.project_ready,
            confirming_remove: self.annotations.confirming_remove,
            annotations_revision: self.annotations_revision,
            vault_open: self.vault_logins.open,
            passkey_active: self.passkeys.is_active(),
            is_https: https_origin(&self.current_url()).is_some(),
        }
    }

    /// Authoritative navigation snapshot formatted for `conn-browser-panel`.
    #[must_use]
    pub fn nav_state_for_declarative(&self, surface_id: &str) -> conn_panel_proto::PanelInbound {
        let url = self.current_url();
        let blank = is_blank_page(&url);
        let (title, loading, can_go_back, can_go_forward) = {
            let guard = self.view.borrow();
            match guard.as_ref() {
                Some(view) => (
                    view.title(),
                    view.is_loading() && !blank,
                    view.can_go_back(),
                    view.can_go_forward(),
                ),
                None => (String::new(), self.user_load && !blank, false, false),
            }
        };
        conn_panel_proto::PanelInbound::BrowserState {
            surface_id: surface_id.to_owned(),
            url,
            title,
            loading,
            can_go_back,
            can_go_forward,
            appearance: Some(self.color_scheme),
        }
    }

    /// A page the view committed while no frame ran, as the CEF view reports one in tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn commit_url_for_test(&mut self, url: &str, cx: &mut Context<'_, Self>) {
        self.url = url.to_owned();
        self.report_title(cx);
    }

    pub fn set_connection(&mut self, connection: Option<Connection>, cx: &mut Context<'_, Self>) {
        self.connection = connection;
        cx.notify();
    }

    /// The Laravel debug bar entity, for the host to follow its events.
    #[cfg(feature = "panel-web-toolbar")]
    pub fn laravel_toolbar(&self) -> Entity<WebToolbar> {
        self.laravel_toolbar.clone()
    }

    /// The Conn server the thread runs on: the debug bar changes only its Orbit Instance.
    pub fn set_environment(&mut self, environment_id: String, cx: &mut Context<'_, Self>) {
        #[cfg(feature = "panel-web-toolbar")]
        self.laravel_toolbar
            .update(cx, |bar, cx| bar.set_environment(environment_id, cx));
        #[cfg(not(feature = "panel-web-toolbar"))]
        let _ = (environment_id, cx);
    }

    /// The workspace root: the debug bar opens source files only inside it.
    pub fn set_workspace_root(&mut self, root: Option<String>, cx: &mut Context<'_, Self>) {
        #[cfg(feature = "panel-web-toolbar")]
        self.laravel_toolbar.update(cx, |bar, cx| {
            bar.set_project_root(root.map(std::path::PathBuf::from), cx);
        });
        #[cfg(not(feature = "panel-web-toolbar"))]
        let _ = (root, cx);
    }

    pub fn set_project(&mut self, project_id: Option<String>, cx: &mut Context<'_, Self>) {
        if self.project_id != project_id {
            self.project_id = project_id;
            self.notify_overlay_annotations_changed();
            cx.notify();
        }
    }

    pub fn sync_annotations(
        &mut self,
        annotations: Vec<AnnotationRecord>,
        claimers: conn_state::ClaimerTitles,
        project_ready: bool,
        cx: &mut Context<'_, Self>,
    ) {
        if self.annotations.annotations == annotations
            && self.annotations.claimers == claimers
            && self.annotations.project_ready == project_ready
        {
            return;
        }
        self.annotations.sync(annotations, claimers, project_ready);
        self.annotations_revision = self.annotations_revision.wrapping_add(1);
        self.notify_overlay_annotations_changed();
        self.maybe_show_existing_pins();
        cx.notify();
    }

    /// Where the page is drawn, once it has been.
    pub fn web_bounds(&self) -> Option<WebRect> {
        self.last_bounds.get()
    }

    /// Makes this page's view while it is hidden, at `bounds` if it was never drawn, so an agent
    /// can act on a tab that is not on screen.
    pub fn make_view_while_hidden(&mut self, bounds: Option<WebRect>, cx: &mut Context<'_, Self>) {
        self.view_while_hidden.set(true);
        if self.last_bounds.get().is_none() {
            self.last_bounds.set(bounds);
        }
        // Chromium may not run yet: an agent's page can be its first use. The page is made
        // once it runs ([`Self::poll_runtime_ready`]).
        if self.view.borrow().is_none() && WebRuntime::global().state() != WebRuntimeState::Running
        {
            runtime_warmup::begin(cx);
            if !runtime_warmup::disabled() {
                self.phase = runtime_phase(&WebRuntime::global().state());
                self.poll_runtime_ready(cx);
                return;
            }
        }
        self.maybe_create_view_deferred(cx);
    }

    #[cfg(all(any(test, feature = "test-support"), feature = "automation"))]
    pub fn preview_requests(&self) -> usize {
        self.preview_requests.get()
    }

    /// The page's address now, else the one it was asked to load.
    pub fn page_url(&self) -> String {
        self.current_url()
    }

    fn current_url(&self) -> String {
        self.view
            .borrow()
            .as_ref()
            .map(BrowserView::url)
            .filter(|u| !u.is_empty())
            .unwrap_or_else(|| self.url.clone())
    }

    fn current_origin(&self) -> Option<String> {
        page_origin(&self.current_url())
    }

    fn toggle_annotating_mode(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if !self.annotations.project_ready {
            return;
        }
        let next = !self.annotations.annotating;
        self.annotations.annotating = next;
        // The popover stays open: its Annotate switch shows the mode, also after the shortcut.
        self.annotations.confirming_remove = false;
        if next {
            window.focus(&self.focus_handle, cx);
            if let Some(view) = self.view.borrow().as_ref() {
                view.set_focus(true);
            }
            self.ensure_overlay_injected(false);
        }
        if let Some(view) = self.view.borrow().as_ref() {
            view.execute_javascript(&format!(
                "window.__CONN_GPUI_OVERLAY_BRIDGE__?.setMode({next});"
            ));
        }
        cx.notify();
    }

    /// A page finished loading. Its bridge and pins go in now only if it shows; a hidden tab
    /// takes them when it is shown, so a page in the background runs none of our scripts.
    fn on_load_end(&mut self, cx: &mut Context<'_, Self>) {
        // The shim goes in at document start; this is the backstop, and does nothing when it ran.
        self.ensure_passkey_shim();
        self.overlay_injected_load_count.set(None);
        self.annotations.annotating = false;
        self.vault_logins.open = false;
        if self.visible.get() {
            self.inject_after_load();
        } else {
            self.load_injection_pending = true;
        }
        cx.notify();
    }

    /// A page started loading. The debug bar's host script goes in now only if it shows, as
    /// the bridge does on load end.
    fn on_load_start(&mut self, cx: &mut Context<'_, Self>) {
        // A new document has no focused field yet; its watcher reports one once the bridge is in.
        self.inline_logins.reset();
        self.visits.load_started();
        // The page that asked for a passkey is gone: end its ceremony and close the pipe to Vault.
        self.cancel_passkey(cx);
        if self.visible.get() {
            self.inject_host_script();
        } else {
            self.host_script_pending = true;
        }
        #[cfg(feature = "panel-web-toolbar")]
        self.laravel_toolbar
            .update(cx, |bar, cx| bar.on_load_start(cx));
    }

    /// Puts the passkey shim into the main frame of an HTTPS page that has a token. Safe to run
    /// again: a page that already has it ignores a second copy.
    fn ensure_passkey_shim(&self) {
        let token = self
            .passkey_token
            .lock()
            .ok()
            .and_then(|token| token.clone());
        let Some(script) = token.as_deref().and_then(passkeys::shim_script) else {
            return;
        };
        if let Some(view) = self.view.borrow().as_ref() {
            view.execute_javascript(&script);
        }
    }

    fn page_passkey_token(&self) -> Option<String> {
        self.passkey_token
            .lock()
            .ok()
            .and_then(|token| token.clone())
    }

    /// Answers the page's shim.
    fn reply_passkey(&self, id: &str, result: &Result<String, PasskeyError>) {
        #[cfg(any(test, feature = "test-support"))]
        self.passkey_replies.borrow_mut().push(match result {
            Ok(credential) => format!("{id}:ok:{credential}"),
            Err(error) => format!("{id}:{}", error.name()),
        });
        if let Some(view) = self.view.borrow().as_ref() {
            view.execute_javascript(&passkeys::reply_script(id, result));
        }
    }

    /// Ends the ceremony without an answer: the page that asked is gone.
    fn cancel_passkey(&mut self, cx: &mut Context<'_, Self>) {
        if self.passkeys.is_active() {
            self.passkeys.cancel();
            cx.notify();
        }
    }

    /// Runs one message from the page's passkey shim. The address Vault sees is the browser's
    /// own, never the message's.
    fn on_passkey(&mut self, message: PasskeyMessage, cx: &mut Context<'_, Self>) {
        let page_token = self.page_passkey_token();
        match message.op {
            PasskeyOp::Abort { id } => {
                self.passkeys
                    .abort(page_token.as_deref(), &message.token, &id);
                cx.notify();
            }
            PasskeyOp::Start { id, mode, options } => {
                let page_url = self.current_url();
                let admitted = self.passkeys.admit(
                    page_token.as_deref(),
                    &page_url,
                    &message.token,
                    &id,
                    &mode,
                    &options,
                );
                let admitted = match admitted {
                    Ok(admitted) => admitted,
                    Err(error) => {
                        self.reply_passkey(&id, &Err(error));
                        return;
                    }
                };
                // Read when the page asks, not when it last drew: the window may have moved since.
                let anchor = self.page_anchor_on_screen(cx);
                let task = Self::run_vault_passkey(admitted, anchor);
                self.passkeys.attach(&id, task.abort_handle());
                cx.notify();
                cx.spawn(async move |this, cx| {
                    let outcome = task.await;
                    let _ = this.update(cx, |panel, cx| panel.on_passkey_done(&id, outcome, cx));
                })
                .detach();
            }
        }
    }

    fn on_passkey_done(
        &mut self,
        id: &str,
        outcome: Result<Result<String, PasskeyError>, tokio::task::JoinError>,
        cx: &mut Context<'_, Self>,
    ) {
        // A ceremony that was cancelled (a new page, an abort or a closed tab) gets no answer.
        if !self.passkeys.finish(id) {
            return;
        }
        let result = outcome.unwrap_or(Err(PasskeyError::NotAllowed));
        self.reply_passkey(id, &result);
        cx.notify();
    }

    /// Where the page area is on screen right now, in AppKit screen coordinates. `None` when this
    /// panel has not drawn, the window is busy or has no native view, or nothing of the page shows:
    /// Vault then opens its panel where it always did. Placement only.
    fn page_anchor_on_screen(&self, cx: &mut Context<'_, Self>) -> Option<PasskeyAnchor> {
        let page = self.last_bounds.get()?;
        let handle = self.window_handle?;
        cx.update_window(handle, |_, window, _| {
            screen_anchor::page_anchor(window, (page.x, page.y, page.width, page.height))
        })
        .ok()
        .flatten()
    }

    /// Runs the ceremony in Vault off the UI thread. Aborting the task closes the pipe.
    #[cfg(not(any(test, feature = "test-support")))]
    fn run_vault_passkey(
        request: passkeys::Admitted,
        anchor: Option<PasskeyAnchor>,
    ) -> tokio::task::JoinHandle<Result<String, PasskeyError>> {
        conn_ui::RT.spawn(async move {
            VaultClient::new()
                .passkey(request.mode, &request.url, &request.options, anchor)
                .await
        })
    }

    /// Tests never reach the real Vault: the options say what the stand-in does.
    #[cfg(any(test, feature = "test-support"))]
    fn run_vault_passkey(
        request: passkeys::Admitted,
        _anchor: Option<PasskeyAnchor>,
    ) -> tokio::task::JoinHandle<Result<String, PasskeyError>> {
        conn_ui::RT.spawn(async move { passkeys::stub_vault(&request).await })
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn passkey_message_for_test(
        &mut self,
        (token, op, id): (&str, &str, &str),
        (mode, options): (&str, &str),
        cx: &mut Context<'_, Self>,
    ) {
        if let Some(message) = passkeys::parse_message(
            token.to_owned(),
            op,
            id.to_owned(),
            mode.to_owned(),
            options.to_owned(),
        ) {
            self.on_passkey(message, cx);
        }
    }

    /// Makes the page's token as the browser does when a document starts.
    #[cfg(any(test, feature = "test-support"))]
    pub fn document_start_for_test(&self, url: &str) -> Option<String> {
        passkeys::document_script(url, &self.passkey_token)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn passkey_token_for_test(&self) -> Option<String> {
        self.page_passkey_token()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn passkey_replies_for_test(&self) -> Vec<String> {
        self.passkey_replies.borrow().clone()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn passkey_waiting_for_test(&self) -> bool {
        self.passkeys.is_active()
    }

    fn inject_host_script(&mut self) {
        self.host_script_pending = false;
        #[cfg(any(test, feature = "test-support"))]
        self.host_scripts.set(self.host_scripts.get() + 1);
        #[cfg(feature = "panel-web-toolbar")]
        if let Some(view) = self.view.borrow().as_ref() {
            view.execute_javascript(&host_script());
        }
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn load_start_for_test(&mut self, cx: &mut Context<'_, Self>) {
        self.on_load_start(cx);
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn host_scripts_for_test(&self) -> usize {
        self.host_scripts.get()
    }

    fn inject_after_load(&mut self) {
        self.load_injection_pending = false;
        self.ensure_bridge_injected();
        self.maybe_show_existing_pins();
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn load_end_for_test(&mut self, cx: &mut Context<'_, Self>) {
        self.on_load_end(cx);
    }

    /// Bridge and overlay injections so far, CEF view or not.
    #[cfg(any(test, feature = "test-support"))]
    pub fn injections_for_test(&self) -> (usize, usize) {
        (self.bridge_injections.get(), self.overlay_injections.get())
    }

    fn ensure_bridge_injected(&self) {
        #[cfg(any(test, feature = "test-support"))]
        self.bridge_injections.set(self.bridge_injections.get() + 1);
        if let Some(view) = self.view.borrow().as_ref() {
            view.execute_javascript(BROWSER_OVERLAY_BRIDGE_JS);
        }
    }

    fn ensure_overlay_injected(&self, force: bool) {
        #[cfg(any(test, feature = "test-support"))]
        self.overlay_injections
            .set(self.overlay_injections.get() + 1);
        let guard = self.view.borrow();
        let Some(view) = guard.as_ref() else {
            return;
        };
        let load_count = view.load_count();
        if !force && self.overlay_injected_load_count.get() == Some(load_count) {
            return;
        }
        view.execute_javascript(BROWSER_OVERLAY_BRIDGE_JS);
        view.execute_javascript(
            r#"window.__CONN_GPUI_OVERLAY_BRIDGE__?.configure({ floatingControl: false, dictation: { provider: "host", autoStart: true, stopOnNextElement: true } });"#,
        );
        view.execute_javascript(CONN_ANNOTATION_OVERLAY_JS);
        view.execute_javascript("window.__CONN_GPUI_OVERLAY_BRIDGE__?.attachModeSync();");
        self.overlay_injected_load_count.set(Some(load_count));
    }

    /// Evaluates JS in the active CEF page and returns its JSON result via the bridge.
    #[cfg(feature = "automation")]
    pub fn start_preview_eval(
        &mut self,
        expression: &str,
    ) -> Result<tokio::sync::oneshot::Receiver<Result<serde_json::Value, String>>, String> {
        #[cfg(any(test, feature = "test-support"))]
        self.preview_requests.set(self.preview_requests.get() + 1);
        self.ensure_bridge_injected();
        let guard = self.view.borrow();
        let Some(view) = guard.as_ref() else {
            return Err("No active browser view.".to_owned());
        };
        self.preview_seq += 1;
        let req_id = format!("p{}", self.preview_seq);
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.pending_preview.insert(req_id.clone(), tx);
        let id_json = serde_json::to_string(&req_id).unwrap_or_else(|_| "\"\"".to_owned());
        let expr_json = serde_json::to_string(expression).unwrap_or_else(|_| "\"\"".to_owned());
        view.execute_javascript(&format!(
            "window.__CONN_GPUI_OVERLAY_BRIDGE__?.previewEval({id_json}, {expr_json});"
        ));
        Ok(rx)
    }

    /// Runs a structured `preview_*` helper (`snapshot` or `act`) in the active CEF page.
    #[cfg(feature = "automation")]
    pub fn start_preview_call(
        &mut self,
        op: &str,
        params: &serde_json::Value,
    ) -> Result<tokio::sync::oneshot::Receiver<Result<serde_json::Value, String>>, String> {
        #[cfg(any(test, feature = "test-support"))]
        self.preview_requests.set(self.preview_requests.get() + 1);
        self.ensure_bridge_injected();
        let guard = self.view.borrow();
        let Some(view) = guard.as_ref() else {
            return Err("No active browser view.".to_owned());
        };
        self.preview_seq += 1;
        let req_id = format!("p{}", self.preview_seq);
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.pending_preview.insert(req_id.clone(), tx);
        let id_json = serde_json::to_string(&req_id).unwrap_or_else(|_| "\"\"".to_owned());
        let op_json = serde_json::to_string(op).unwrap_or_else(|_| "\"\"".to_owned());
        let params_json = serde_json::to_string(params).unwrap_or_else(|_| "{}".to_owned());
        view.execute_javascript(&format!(
            "window.__CONN_GPUI_OVERLAY_BRIDGE__?.previewCall({id_json}, {op_json}, {params_json});"
        ));
        Ok(rx)
    }

    /// Saves the active CEF view's latest BGRA frame as a PNG file.
    #[cfg(feature = "automation")]
    pub fn save_browser_screenshot(
        &self,
        path: &std::path::Path,
    ) -> Result<serde_json::Value, String> {
        use image::ImageEncoder as _;

        let frame = self
            .latest_frame()
            .ok_or_else(|| "No browser frame available yet.".to_owned())?;
        if frame.width == 0 || frame.height == 0 {
            return Err("Empty browser frame.".to_owned());
        }
        let mut rgba = Vec::with_capacity((frame.width as usize) * (frame.height as usize) * 4);
        for px in frame.bgra.as_chunks::<4>().0 {
            rgba.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
        }
        let mut png = Vec::new();
        image::codecs::png::PngEncoder::new(&mut png)
            .write_image(
                &rgba,
                frame.width,
                frame.height,
                image::ExtendedColorType::Rgba8,
            )
            .map_err(|e| e.to_string())?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        std::fs::write(path, &png).map_err(|e| e.to_string())?;
        Ok(serde_json::json!({
            "path": path.display().to_string(),
            "width": frame.width,
            "height": frame.height,
            "bytes": png.len(),
        }))
    }

    fn toggle_vault_logins_popover(&mut self, allow_unlock: bool, cx: &mut Context<'_, Self>) {
        if !allow_unlock && self.vault_logins.open {
            self.vault_logins.open = false;
            cx.notify();
            return;
        }
        self.vault_logins.open = true;
        self.vault_logins.loading = true;
        self.vault_logins.error = None;
        self.vault_logins.feedback = None;
        self.annotations.queue_open = false;
        // One Vault card at a time: the picker under a field gives way to the toolbar's.
        self.inline_logins.close();
        cx.notify();

        let task = Self::lookup_vault_logins(self.current_url(), allow_unlock);
        cx.spawn(async move |this, cx| {
            let resp = Self::logins_or_error(task.await);
            let _ = this.update(cx, |panel, cx| {
                panel.vault_logins.loading = false;
                panel.vault_logins.status = Some(resp.status);
                panel.vault_logins.icons.update(&resp.items);
                panel.vault_logins.items = resp.items;
                panel.vault_logins.error = resp.error;
                cx.notify();
            });
        })
        .detach();
    }

    /// Lists the Vault logins of `url` off the UI thread. The toolbar popover and the inline
    /// picker both look up this way.
    #[cfg(not(any(test, feature = "test-support")))]
    fn lookup_vault_logins(
        url: String,
        allow_unlock: bool,
    ) -> tokio::task::JoinHandle<VaultLoginsResponse> {
        conn_ui::RT.spawn(async move {
            inline::bounded_lookup(
                allow_unlock,
                VaultClient::new().list_logins(&url, allow_unlock),
            )
            .await
        })
    }

    /// Tests never reach the real Vault: canned answers by host.
    #[cfg(any(test, feature = "test-support"))]
    fn lookup_vault_logins(
        url: String,
        allow_unlock: bool,
    ) -> tokio::task::JoinHandle<VaultLoginsResponse> {
        conn_ui::RT.spawn(async move {
            inline::bounded_lookup(allow_unlock, inline::stub_lookup(url, allow_unlock)).await
        })
    }

    /// Reads one field of a Vault login off the UI thread.
    #[cfg(not(any(test, feature = "test-support")))]
    fn lookup_vault_fill(
        url: String,
        origin: String,
        item_id: String,
        field: VaultLoginField,
    ) -> tokio::task::JoinHandle<VaultLoginFillLookup> {
        conn_ui::RT.spawn(async move {
            VaultClient::new()
                .login_credential(&url, &origin, &item_id, field)
                .await
        })
    }

    /// Tests never reach the real Vault: canned answers by login id.
    #[cfg(any(test, feature = "test-support"))]
    fn lookup_vault_fill(
        _url: String,
        _origin: String,
        item_id: String,
        _field: VaultLoginField,
    ) -> tokio::task::JoinHandle<VaultLoginFillLookup> {
        conn_ui::RT.spawn(async move { inline::stub_fill(&item_id) })
    }

    /// A lookup that could not run reads as a Vault error.
    fn logins_or_error(
        outcome: Result<VaultLoginsResponse, tokio::task::JoinError>,
    ) -> VaultLoginsResponse {
        outcome.unwrap_or_else(|err| VaultLoginsResponse {
            status: VaultLoginsStatus::Error,
            items: Vec::new(),
            error: Some(err.to_string()),
        })
    }

    fn fill_vault_login(
        &mut self,
        item_id: String,
        field: VaultLoginField,
        cx: &mut Context<'_, Self>,
    ) {
        self.fill_vault_fields(item_id, vec![field], false, cx);
    }

    /// Fills `fields` of the page from one Vault login, one field at a time like T3: Vault reads
    /// each value and the panel inserts it, and a field that cannot fill stops the rest.
    /// `inline` says the picker under a field asked, so a failure shows there.
    fn fill_vault_fields(
        &mut self,
        item_id: String,
        fields: Vec<VaultLoginField>,
        inline: bool,
        cx: &mut Context<'_, Self>,
    ) {
        let page_url = self.current_url();

        let Some(expected_origin) = https_origin(&page_url) else {
            self.report_fill_failure("Autofill requires an HTTPS page.".to_owned(), inline);
            cx.notify();
            return;
        };
        cx.spawn(async move |this, cx| {
            for field in fields {
                let task = Self::lookup_vault_fill(
                    page_url.clone(),
                    expected_origin.clone(),
                    item_id.clone(),
                    field,
                );
                let outcome = task.await;
                let origin = expected_origin.clone();
                let proceed = this.update(cx, |panel, cx| {
                    let filled = panel.apply_fill_lookup(field, &origin, outcome, inline);
                    cx.notify();
                    filled
                });
                if !matches!(proceed, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
    }

    /// Acts on one field's Vault lookup. Returns `true` when the value went into the page.
    fn apply_fill_lookup(
        &mut self,
        field: VaultLoginField,
        expected_origin: &str,
        outcome: Result<VaultLoginFillLookup, tokio::task::JoinError>,
        inline: bool,
    ) -> bool {
        match outcome {
            Ok(VaultLoginFillLookup::Value(secret)) => {
                let live_url = self.current_url();
                if https_origin(&live_url).as_deref() != Some(expected_origin) {
                    self.report_fill_failure("Page origin changed before fill.".to_owned(), inline);
                    return false;
                }
                self.ensure_bridge_injected();
                #[cfg(any(test, feature = "test-support"))]
                self.filled.borrow_mut().push(field);
                let guard = self.view.borrow();
                let Some(view) = guard.as_ref() else {
                    // No Chromium view to fill, as in tests: the lookup itself succeeded.
                    return conn_ui::in_test();
                };
                let field_json =
                    serde_json::to_string(field.as_str()).unwrap_or_else(|_| "\"\"".to_owned());
                let origin_json =
                    serde_json::to_string(expected_origin).unwrap_or_else(|_| "\"\"".to_owned());
                let val_json = serde_json::to_string(&secret).unwrap_or_else(|_| "\"\"".to_owned());
                view.execute_javascript(&format!(
                    "window.__CONN_GPUI_OVERLAY_BRIDGE__?.fillCredential({field_json}, {origin_json}, {val_json});"
                ));
                drop(guard);
                if !inline {
                    self.vault_logins.feedback = Some(format!("Filled {}.", field.as_str()));
                    self.vault_logins.open = false;
                }
                return true;
            }
            Ok(VaultLoginFillLookup::OriginMismatch) => {
                self.report_fill_failure("Page origin mismatch.".to_owned(), inline);
            }
            Ok(VaultLoginFillLookup::Denied) => {
                self.report_fill_failure("Vault unlock cancelled.".to_owned(), inline);
            }
            Ok(VaultLoginFillLookup::NoValue) => {
                self.report_fill_failure(format!("Login has no {}.", field.as_str()), inline);
            }
            Ok(VaultLoginFillLookup::ItemNotFound) => {
                self.report_fill_failure("Login item not found.".to_owned(), inline);
            }
            Ok(_) | Err(_) => {
                self.report_fill_failure("Could not fill from Vault.".to_owned(), inline);
            }
        }
        false
    }

    /// Says why a fill did not happen: in the picker that asked, else in the toolbar popover.
    fn report_fill_failure(&mut self, message: String, inline: bool) {
        if inline {
            self.inline_logins.fail(&message);
        } else {
            self.vault_logins.feedback = Some(message);
        }
    }

    // ── Inline Vault login suggestions under a focused sign-in field ──────────────────────

    /// The page reported its focused sign-in field (or that none is). Only an HTTPS page on
    /// screen gets a picker.
    fn on_inline_event(&mut self, event: InlineEvent, cx: &mut Context<'_, Self>) {
        if !self.visible.get() || https_origin(&self.current_url()).is_none() {
            self.inline_logins.reset();
        } else if self.inline_logins.apply_event(&event) {
            self.refresh_inline_logins(false, cx);
        }
        cx.notify();
    }

    /// Looks up the page's Vault logins for the picker, unless a lookup is running. An unlock
    /// asks Vault to prompt.
    fn refresh_inline_logins(&mut self, allow_unlock: bool, cx: &mut Context<'_, Self>) {
        let url = self.current_url();
        if https_origin(&url).is_none() {
            return;
        }
        let Some(generation) = self.inline_logins.begin_lookup(allow_unlock) else {
            return;
        };
        let task = Self::lookup_vault_logins(url, allow_unlock);
        cx.spawn(async move |this, cx| {
            let response = Self::logins_or_error(task.await);
            let _ = this.update(cx, |panel, cx| {
                if panel.inline_logins.finish_lookup(generation, response) {
                    cx.notify();
                }
            });
        })
        .detach();

        // A timer of the panel's own, in case the lookup never comes back at all (its task is
        // gone, or the runtime is stuck): the picker then shows an error to retry from, never
        // "Loading…" for good.
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(inline::watchdog_delay(allow_unlock))
                .await;
            let _ = this.update(cx, |panel, cx| {
                if panel.inline_logins.expire_lookup(generation) {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Runs what a picker row does. A pick closes the picker and fills the page's sign-in
    /// fields; Unlock asks Vault again with a prompt.
    fn run_inline_action(&mut self, action: RowAction, cx: &mut Context<'_, Self>) {
        match action {
            RowAction::Fill(item_id) => {
                let fields = self.inline_logins.fields_to_fill();
                self.inline_logins.close();
                self.dismiss_inline_in_page();
                self.fill_vault_fields(item_id, fields, true, cx);
            }
            RowAction::Unlock => self.refresh_inline_logins(true, cx),
        }
        cx.notify();
    }

    /// A plain key while the picker may be up. Returns `true` when the picker took it and the
    /// page must not see it. Escape closes the picker and still reaches the page, as in T3.
    fn handle_inline_key(&mut self, key: &str, cx: &mut Context<'_, Self>) -> bool {
        match self.inline_logins.handle_key(key) {
            KeyOutcome::Pass => false,
            KeyOutcome::Handled => {
                cx.notify();
                true
            }
            KeyOutcome::Run(action) => {
                self.run_inline_action(action, cx);
                true
            }
            KeyOutcome::Dismissed => {
                cx.notify();
                false
            }
        }
    }

    /// Tells the page's watcher the picker is closed, so it stays closed for this field.
    fn dismiss_inline_in_page(&self) {
        if let Some(view) = self.view.borrow().as_ref() {
            view.execute_javascript(
                "window.__CONN_GPUI_OVERLAY_BRIDGE__?.dismissCredentialInline?.(false);",
            );
        }
    }

    fn choose_inline_row(
        &mut self,
        index: usize,
        _window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if let Some(action) = self.inline_logins.action(index) {
            self.run_inline_action(action, cx);
        }
    }

    /// A press outside the picker. A press on the field itself reopens it through the page's
    /// own focus report, so the page is not told.
    fn dismiss_inline_picker(&mut self, _window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.inline_logins.shown() {
            self.inline_logins.close();
            cx.notify();
        }
    }

    /// The picker under the focused field, when there is one to show.
    fn render_inline_logins_picker(
        &self,
        cx: &mut Context<'_, Self>,
    ) -> Option<gpui_kit::AnyElement> {
        if !self.inline_logins.shown()
            || !self.visible.get()
            || self.vault_logins.open
            || self.context_menu.is_some()
            || self.annotations.annotating
        {
            return None;
        }
        let view = self.last_bounds.get()?;
        let field = inline::anchor_rect(self.inline_logins.anchor()?, view);
        let size = self.inline_logins.size(field, view);
        let origin = inline::picker_origin(field, size, view);
        let actions = PickerActions {
            choose: Self::choose_inline_row,
            dismiss: Self::dismiss_inline_picker,
        };
        let icon = self.inline_logins.icon_for(&self.current_url());
        Some(inline::render_picker(
            &self.inline_logins,
            origin,
            size,
            &self.tokens,
            icon.as_ref(),
            &actions,
            cx,
        ))
    }

    fn notify_overlay_annotations_changed(&self) {
        #[cfg(any(test, feature = "test-support"))]
        self.annotation_scripts
            .set(self.annotation_scripts.get() + 1);
        if let Some(view) = self.view.borrow().as_ref() {
            view.execute_javascript("window.__connAnnotationsChanged?.();");
        }
    }

    fn maybe_show_existing_pins(&self) {
        let Some(origin) = self.current_origin() else {
            return;
        };
        let has_pins = self
            .annotations
            .annotations
            .iter()
            .any(|record| annotation_belongs_to_origin(record, &origin));
        if has_pins {
            self.ensure_overlay_injected(false);
        }
    }

    fn reply_overlay_rpc(&self, request_id: &str, result: Result<serde_json::Value, String>) {
        #[cfg(any(test, feature = "test-support"))]
        self.overlay_replies
            .borrow_mut()
            .push((request_id.to_owned(), result.clone()));
        let guard = self.view.borrow();
        let Some(view) = guard.as_ref() else {
            return;
        };
        let id_json = serde_json::to_string(request_id).unwrap_or_else(|_| "\"\"".to_owned());
        let script = match result {
            Ok(value) => {
                let val_json = serde_json::to_string(&value).unwrap_or_else(|_| "null".to_owned());
                format!("window.__CONN_OVERLAY_REPLY__?.({id_json}, true, {val_json});")
            }
            Err(err) => {
                let err_json =
                    serde_json::to_string(&err).unwrap_or_else(|_| "\"Error\"".to_owned());
                format!("window.__CONN_OVERLAY_REPLY__?.({id_json}, false, {err_json});")
            }
        };
        view.execute_javascript(&script);
    }

    fn handle_overlay_rpc(
        &mut self,
        request_id: String,
        op: String,
        payload: serde_json::Value,
        cx: &mut Context<'_, Self>,
    ) {
        match op.as_str() {
            "list" => {
                let origin = self.current_origin();
                let value = match origin.as_deref() {
                    Some(origin) => overlay_annotation_list(
                        &self.annotations.annotations,
                        &self.annotations.claimers,
                        origin,
                    ),
                    None => serde_json::json!([]),
                };
                self.reply_overlay_rpc(&request_id, Ok(value));
            }
            "capture" => {
                let rect = (
                    payload.get("x").and_then(serde_json::Value::as_f64),
                    payload.get("y").and_then(serde_json::Value::as_f64),
                    payload.get("width").and_then(serde_json::Value::as_f64),
                    payload.get("height").and_then(serde_json::Value::as_f64),
                );
                let result = match rect {
                    (Some(x), Some(y), Some(w), Some(h)) => {
                        let frame = self.latest_frame();
                        let scale = self.last_scale.get().max(1.0);
                        frame
                            .and_then(|f| encode_bgra_crop_png_data_url(&f, scale, x, y, w, h, 0.0))
                            .map(serde_json::Value::String)
                            .ok_or_else(|| "Could not capture browser frame.".to_owned())
                    }
                    _ => Err("Invalid capture rectangle.".to_owned()),
                };
                self.reply_overlay_rpc(&request_id, result);
            }
            "submit" => {
                let capture: conn_contract::AnnotationCapture =
                    match serde_json::from_value(payload) {
                        Ok(c) => c,
                        Err(err) => {
                            self.reply_overlay_rpc(
                                &request_id,
                                Err(format!("Invalid annotation payload: {err}")),
                            );
                            return;
                        }
                    };
                // The shell saves the pin in the thread that owns this tab and answers here. A
                // refusal reaches the page's overlay, which keeps the pin with the error.
                let panel = cx.entity().downgrade();
                let reply = conn_annotations::CreateReply::new(move |result, cx| {
                    let outcome = result.and_then(|record| {
                        serde_json::to_value(&record).map_err(|e| e.to_string())
                    });
                    let request_id = request_id.clone();
                    let _ = panel.update(cx, |panel, _| {
                        panel.reply_overlay_rpc(&request_id, outcome);
                    });
                });
                cx.emit(AnnotationAction::Create {
                    capture,
                    reply: Some(reply),
                });
            }
            "remove" => {
                let (Some(conn), Some(project_id)) =
                    (self.connection.clone(), self.project_id.clone())
                else {
                    self.reply_overlay_rpc(
                        &request_id,
                        Err("Select a thread to remove annotations.".to_owned()),
                    );
                    return;
                };
                let ids: Vec<String> = payload
                    .get("ids")
                    .and_then(serde_json::Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(serde_json::Value::as_str)
                            .map(ToOwned::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                if ids.is_empty() {
                    self.reply_overlay_rpc(&request_id, Ok(serde_json::Value::Null));
                    return;
                }
                let input = conn_contract::AnnotationRemoveInput {
                    project_id,
                    ids: Some(ids),
                    scope: None,
                };
                cx.spawn(async move |this, cx| {
                    let outcome = conn_ui::RT
                        .spawn(async move {
                            conn.call::<conn_contract::AnnotationRemoveInput, conn_contract::AnnotationRemoveResult>(
                                "annotations.remove",
                                &input,
                            )
                            .await
                            .map(|_| serde_json::Value::Null)
                            .map_err(|e| e.to_string())
                        })
                        .await
                        .unwrap_or_else(|e| Err(e.to_string()));
                    let _ = this.update(cx, |panel, _| {
                        panel.reply_overlay_rpc(&request_id, outcome);
                    });
                })
                .detach();
            }
            "dictation" => {
                let origin = self.current_origin();
                cx.spawn(async move |this, cx| {
                    let ok = conn_ui::RT
                        .spawn(async move {
                            let Ok(mut client) =
                                conn_desktop::operator::OperatorClient::from_config()
                            else {
                                return false;
                            };
                            if let Some(origin) = origin {
                                client = client.with_origin(origin);
                            }
                            client.legacy_toggle().await.is_ok()
                        })
                        .await
                        .unwrap_or(false);
                    let _ = this.update(cx, |panel, _| {
                        panel.reply_overlay_rpc(&request_id, Ok(serde_json::Value::Bool(ok)));
                    });
                })
                .detach();
            }
            "dictationSession" => {
                let action = payload
                    .get("action")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let session = payload
                    .get("session")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let origin = self.current_origin();
                cx.spawn(async move |this, cx| {
                    let value = conn_ui::RT
                        .spawn(async move {
                            use conn_desktop::operator::{
                                DictationStart, DictationWait, OperatorClient,
                            };
                            let Ok(mut client) = OperatorClient::from_config() else {
                                return serde_json::json!(false);
                            };
                            if let Some(origin) = origin {
                                client = client.with_origin(origin);
                            }
                            match action.as_str() {
                                "start" => match client.start(&session).await {
                                    Ok(DictationStart::Started) => serde_json::json!(true),
                                    Ok(DictationStart::Unsupported) => {
                                        serde_json::json!({ "unsupported": true })
                                    }
                                    Err(_) => serde_json::json!(false),
                                },
                                "stop" => match client.stop(&session).await {
                                    Ok(text) => serde_json::json!({ "text": text }),
                                    Err(_) => serde_json::json!(false),
                                },
                                "wait" => match client.wait(&session).await {
                                    Ok(DictationWait::Transcript(text)) => {
                                        serde_json::json!({ "text": text })
                                    }
                                    Ok(DictationWait::StillWaiting) => {
                                        serde_json::json!({ "waiting": true })
                                    }
                                    Ok(DictationWait::Unsupported) => {
                                        serde_json::json!({ "unsupported": true })
                                    }
                                    Err(_) => serde_json::json!(false),
                                },
                                "cancel" => {
                                    serde_json::json!(client.cancel(&session).await.is_ok())
                                }
                                _ => serde_json::json!(false),
                            }
                        })
                        .await
                        .unwrap_or_else(|_| serde_json::json!(false));
                    let _ = this.update(cx, |panel, _| {
                        panel.reply_overlay_rpc(&request_id, Ok(value));
                    });
                })
                .detach();
            }
            _ => {
                self.reply_overlay_rpc(&request_id, Err(format!("Unknown overlay op: {op}")));
            }
        }
    }

    /// Shows or hides the browser panel. When hidden, CEF stops painting; when
    /// shown again, painting resumes without reloading.
    pub fn set_visible(&mut self, visible: bool, cx: &mut Context<'_, Self>) {
        if self.visible.get() != visible {
            self.visible.set(visible);
            apply_hidden(&self.view, &self.applied_hidden, !visible);
            if visible {
                self.prewarm_runtime(cx);
                if self.host_script_pending {
                    self.inject_host_script();
                }
                if self.load_injection_pending {
                    self.inject_after_load();
                }
            } else {
                self.context_menu = None;
                self.inline_logins.reset();
                annotator_surfaces::remove(&self.annotator_id);
            }
            cx.notify();
        }
    }

    pub fn set_tokens(&mut self, tokens: Tokens, cx: &mut Context<'_, Self>) {
        #[cfg(feature = "panel-web-toolbar")]
        self.laravel_toolbar
            .update(cx, |bar, cx| bar.set_tokens(tokens.clone(), cx));
        self.tokens = tokens;
        cx.notify();
    }

    /// Navigates the embedded browser to `url`, lazily installing and starting
    /// the CEF runtime on first use.
    pub fn navigate(&mut self, url: impl Into<String>, cx: &mut Context<'_, Self>) {
        self.load(url, Navigation::User, cx);
    }

    /// Loads the address of a tab that comes back: restored at startup, or made again after its
    /// browser was closed. The user opened nothing, so this records no visit and follows no title.
    pub fn restore(&mut self, url: impl Into<String>, cx: &mut Context<'_, Self>) {
        self.load(url, Navigation::Restore, cx);
    }

    fn load(&mut self, url: impl Into<String>, source: Navigation, cx: &mut Context<'_, Self>) {
        let target = normalize_url(&url.into());
        trace_browser(&format!(
            "navigate to {target} ({source:?}, runtime {:?}, view {})",
            WebRuntime::global().state(),
            if self.view.borrow().is_some() {
                "ready"
            } else {
                "not yet"
            }
        ));
        match source {
            // The address bar, a Recently used row and an Open URL route all arrive here: the
            // address is recorded now, so a dev server that is down is still one click away.
            // Back, forward, reload and the warm start do not pass through here.
            Navigation::User => {
                if let Some(visit) = self.visits.opened(&target, now_ms()) {
                    self.record_visit(&visit);
                }
            }
            // A restored tab's address is Chromium's final URL (a redirect, an auth callback), so
            // it is neither a visit nor an address whose title follows.
            Navigation::Restore => self.visits.restored(),
        }
        self.url = target;
        self.user_load = true;
        self.context_menu = None;
        self.ensure_runtime_and_load(cx);
        self.report_title(cx);
    }

    /// Diagnostic state for the automation hook.
    #[cfg(feature = "automation")]
    pub fn automation_state(&self) -> serde_json::Value {
        let view = self.view.borrow();
        serde_json::json!({
            "phase": format!("{:?}", self.phase),
            "hasView": view.is_some(),
            "target": self.url,
            "url": view.as_ref().map(BrowserView::url),
            "title": view.as_ref().map(BrowserView::title),
            "visible": self.visible.get(),
            "frameGeneration": view.as_ref().map(BrowserView::frame_generation),
            "bounds": self.last_bounds.get().map(|b| [b.x, b.y, b.width, b.height]),
            "annotating": self.annotations.annotating,
            "overlayInjected": self.overlay_injected_load_count.get().is_some(),
        })
    }

    /// Returns the active document title reported by CEF, or an empty string
    /// when no page is loaded.
    #[must_use]
    pub fn title(&self) -> String {
        self.view
            .borrow()
            .as_ref()
            .map_or_else(String::new, BrowserView::title)
    }

    pub fn go_back(&mut self, cx: &mut Context<'_, Self>) {
        self.user_load = true;
        if let Some(view) = self.view.borrow().as_ref() {
            view.go_back();
            cx.notify();
        }
    }

    pub fn go_forward(&mut self, cx: &mut Context<'_, Self>) {
        self.user_load = true;
        if let Some(view) = self.view.borrow().as_ref() {
            view.go_forward();
            cx.notify();
        }
    }

    pub fn reload(&mut self, cx: &mut Context<'_, Self>) {
        self.user_load = true;
        if let Some(view) = self.view.borrow().as_ref() {
            view.reload();
            cx.notify();
        } else {
            self.ensure_runtime_and_load(cx);
        }
    }

    pub fn stop_loading(&mut self, cx: &mut Context<'_, Self>) {
        if let Some(view) = self.view.borrow().as_ref() {
            if let Some(cdp) = view.cdp() {
                cdp.send("Page.stopLoading", serde_json::json!({}), Box::new(|_| {}));
            } else {
                view.execute_javascript("window.stop()");
            }
            cx.notify();
        }
    }

    pub fn open_dev_tools(&self) {
        if let Some(view) = self.view.borrow().as_ref() {
            view.show_dev_tools(None);
        }
    }

    /// Whether a page the user asked for is loading, from CEF's loading state. The first
    /// `about:blank` and the page of a warm start are not: the warm-up shows in the page area and
    /// never on the reload button.
    fn is_loading(&self) -> bool {
        self.user_load
            && self
                .view
                .borrow()
                .as_ref()
                .is_some_and(|view| view.is_loading() && !is_blank_page(&view.url()))
    }

    fn can_go_back(&self) -> bool {
        self.view
            .borrow()
            .as_ref()
            .is_some_and(BrowserView::can_go_back)
    }

    fn can_go_forward(&self) -> bool {
        self.view
            .borrow()
            .as_ref()
            .is_some_and(BrowserView::can_go_forward)
    }

    /// Loads `self.url`. Before the view exists this only keeps the address: the view is made on
    /// it as soon as Chromium runs, so typing never waits for the runtime.
    fn ensure_runtime_and_load(&mut self, cx: &mut Context<'_, Self>) {
        if let Some(view) = self.view.borrow().as_ref() {
            view.load_url(&self.url);
            if self.visible.get() {
                apply_hidden(&self.view, &self.applied_hidden, false);
            }
            cx.notify();
            return;
        }
        if runtime_warmup::disabled() {
            // Counted, so tests see that a load is a first use; it starts nothing here.
            runtime_warmup::begin(cx);
            self.phase = RuntimePhase::Failed("Chromium is turned off in this run".into());
            cx.notify();
            return;
        }

        if WebRuntime::global().state() == WebRuntimeState::Running {
            self.phase = RuntimePhase::Running;
            self.maybe_create_view_deferred(cx);
        } else {
            // The launch warm-up is normally under way; this joins it, or retries after a failure.
            runtime_warmup::begin(cx);
            self.phase = runtime_phase(&WebRuntime::global().state());
            self.poll_runtime_ready(cx);
        }
        cx.notify();
    }

    /// Joins the runtime warm-up when the Browser tab shows, so the view exists by the first
    /// address typed. Tests never show this panel, and `CONN_GPUI_NO_CEF=1` keeps CEF off.
    fn prewarm_runtime(&mut self, cx: &mut Context<'_, Self>) {
        if runtime_warmup::disabled() || self.view.borrow().is_some() {
            return;
        }
        self.ensure_runtime_and_load(cx);
    }

    /// Follows the warm-up (download, helpers, start) until Chromium runs or fails, showing its
    /// progress in the page area. The toolbar is never gated by this.
    fn poll_runtime_ready(&mut self, cx: &mut Context<'_, Self>) {
        if self.polling_runtime {
            return;
        }
        self.polling_runtime = true;
        cx.spawn(async move |this, cx| {
            let mut starting_since: Option<std::time::Instant> = None;
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(20))
                    .await;
                let state = WebRuntime::global().state();
                let failure = runtime_warmup::failure();
                let finished = match (&state, failure) {
                    (WebRuntimeState::Running, _) => Some(RuntimePhase::Running),
                    (_, Some(why)) => Some(RuntimePhase::Failed(why)),
                    (WebRuntimeState::Failed(why), None) if !runtime_warmup::active() => {
                        Some(RuntimePhase::Failed(why.clone()))
                    }
                    (WebRuntimeState::Starting, None)
                        if starting_since
                            .get_or_insert_with(std::time::Instant::now)
                            .elapsed()
                            > Duration::from_secs(60) =>
                    {
                        Some(RuntimePhase::Failed(
                            "timed out waiting for Chromium to start".into(),
                        ))
                    }
                    _ => None,
                };
                let alive = this.update(cx, |panel, cx| {
                    let phase = finished.clone().unwrap_or_else(|| runtime_phase(&state));
                    let ready = matches!(phase, RuntimePhase::Running);
                    if panel.phase != phase {
                        panel.phase = phase;
                        cx.notify();
                    }
                    if finished.is_some() {
                        panel.polling_runtime = false;
                        if ready {
                            panel.maybe_create_view_deferred(cx);
                        }
                    }
                });
                if alive.is_err() || finished.is_some() {
                    break;
                }
            }
        })
        .detach();
    }

    fn maybe_create_view_deferred(&self, cx: &mut Context<'_, Self>) {
        if self.view.borrow().is_some() || self.creating_view.get() {
            return;
        }
        let Some(bounds) = self.last_bounds.get() else {
            return;
        };
        if bounds.width < 1.0 || bounds.height < 1.0 {
            return;
        }

        self.creating_view.set(true);
        let url = self.url.clone();
        let initial_scheme = self.color_scheme;
        let view_slot = self.view.clone();
        let hit_tester_slot = self.hit_tester.clone();
        let creating_flag = self.creating_view.clone();
        let last_bounds = self.last_bounds.clone();
        let last_scale = self.last_scale.clone();
        let visible = self.visible.clone();
        let view_while_hidden = self.view_while_hidden.clone();
        let applied_hidden = self.applied_hidden.clone();
        let applied_frame_rate = self.applied_frame_rate.clone();
        let host_handle = self.host_handle.clone();
        let passkey_token = self.passkey_token.clone();
        let entity = cx.entity().downgrade();

        // Defer BrowserView creation until after GPUI finishes the current frame.
        cx.defer(move |cx| {
            creating_flag.set(false);
            // A tab closed or hidden since the frame gets no Chromium view: nothing would close it.
            // The automation hook's page is the exception; the cap closes it like any other.
            let wanted = visible.get() || view_while_hidden.get();
            if view_slot.borrow().is_some() || entity.upgrade().is_none() || !wanted {
                return;
            }
            let rect = last_bounds.get().unwrap_or(bounds);
            let scale = last_scale.get().max(1.0);
            let began = std::time::Instant::now();
            let result = BrowserView::create(rect, scale, &url);
            trace_browser(&format!("view created in {:?}", began.elapsed()));
            match result {
                Ok(browser_view) => {
                    host_handle.set_control(browser_view.control());
                    // Bounded channel (capacity 1) coalesces frame bursts into a
                    // single GPUI repaint with no busy loop when the page is idle.
                    let (wake_tx, mut wake_rx) = tokio::sync::mpsc::channel::<()>(1);
                    let wake_cb = move || {
                        let _ = wake_tx.try_send(());
                    };
                    browser_view.on_frame(wake_cb);

                    // Each new HTTPS document gets the passkey shim and a token of its own, from
                    // the browser's own callback, ahead of the page's scripts.
                    browser_view.on_document_start(move |url| {
                        passkeys::document_script(url, &passkey_token)
                    });

                    // Console + load-end bridge for Conn's `@t3tools/annotation-overlay`.
                    let (overlay_tx, mut overlay_rx) =
                        tokio::sync::mpsc::unbounded_channel::<BrowserOverlayEvent>();
                    let console_tx = overlay_tx.clone();
                    browser_view.on_console_message(move |msg| {
                        let Some(json) = msg.strip_prefix(OVERLAY_RPC_PREFIX) else {
                            return false;
                        };
                        if let Ok(parsed) = serde_json::from_str::<OverlayBridgeMessage>(json) {
                            let ev = match parsed {
                                OverlayBridgeMessage::Rpc {
                                    request_id,
                                    op,
                                    payload,
                                } => BrowserOverlayEvent::Rpc {
                                    request_id,
                                    op,
                                    payload,
                                },
                                OverlayBridgeMessage::Mode { active } => {
                                    BrowserOverlayEvent::Mode(active)
                                }
                                OverlayBridgeMessage::WebToolbar { kind, data, url } => {
                                    BrowserOverlayEvent::WebToolbar { kind, data, url }
                                }
                                OverlayBridgeMessage::WebToolbarDetails { id, raw } => {
                                    BrowserOverlayEvent::WebToolbarDetails { id, raw }
                                }
                                OverlayBridgeMessage::PreviewResult {
                                    request_id,
                                    ok,
                                    value,
                                    error,
                                } => BrowserOverlayEvent::PreviewResult {
                                    request_id,
                                    ok,
                                    value,
                                    error,
                                },
                                OverlayBridgeMessage::Passkey {
                                    token,
                                    op,
                                    id,
                                    mode,
                                    options,
                                } => {
                                    // A malformed request is dropped.
                                    let Some(message) =
                                        passkeys::parse_message(token, &op, id, mode, options)
                                    else {
                                        return true;
                                    };
                                    BrowserOverlayEvent::Passkey(message)
                                }
                                OverlayBridgeMessage::CredentialInline { event } => {
                                    // Malformed or off-page metadata is dropped.
                                    let Some(event) = inline::parse_inline_event(&event) else {
                                        return true;
                                    };
                                    BrowserOverlayEvent::CredentialInline(event)
                                }
                            };
                            let _ = console_tx.send(ev);
                        }
                        true
                    });
                    let menu_tx = overlay_tx.clone();
                    browser_view.on_context_menu(move |event| {
                        let _ = menu_tx.send(BrowserOverlayEvent::ContextMenu(event));
                    });
                    let tab_tx = overlay_tx.clone();
                    browser_view.on_open_tab(move |request| {
                        let _ = tab_tx.send(BrowserOverlayEvent::OpenTab(request));
                    });
                    let start_tx = overlay_tx.clone();
                    let response_tx = overlay_tx.clone();
                    browser_view.on_load_start(move |_url| {
                        let _ = start_tx.send(BrowserOverlayEvent::LoadStart);
                    });
                    browser_view.on_toolbar_response(move |response| {
                        let _ = response_tx.send(BrowserOverlayEvent::ToolbarResponse(response));
                    });
                    let favicon_tx = overlay_tx.clone();
                    browser_view.on_favicon(move |page, png| {
                        let _ = favicon_tx.send(BrowserOverlayEvent::Favicon {
                            page: page.to_owned(),
                            png,
                        });
                    });
                    browser_view.on_load_end(move |url, status| {
                        let _ = overlay_tx.send(BrowserOverlayEvent::LoadEnd {
                            url: url.to_owned(),
                            status,
                        });
                    });

                    if initial_scheme != conn_panel_proto::ColorScheme::System {
                        apply_color_scheme(&browser_view, initial_scheme);
                    }
                    let hidden = !visible.get();
                    browser_view.set_hidden(hidden);
                    applied_hidden.set(Some(hidden));
                    // A new view paints at the default rate until the next draw matches the display.
                    applied_frame_rate.set(Some(conn_web::DEFAULT_FRAME_RATE));

                    *hit_tester_slot.borrow_mut() =
                        browser_view.cdp().map(annotator_surfaces::cdp_hit_tester);
                    *view_slot.borrow_mut() = Some(browser_view);
                    if let Some(panel) = entity.upgrade() {
                        panel.update(cx, |panel, cx| {
                            panel.phase = RuntimePhase::Running;
                            panel.wake_task = Some(cx.spawn(async move |this, cx| {
                                // A new frame only repaints; the tab's title, address and history
                                // are read again only when the page says one of them changed.
                                let mut seen_page_state = None;
                                while wake_rx.recv().await.is_some() {
                                    let alive = this.update(cx, |panel, cx| {
                                        if panel.page_state_changed(&mut seen_page_state) {
                                            panel.report_title(cx);
                                        }
                                        cx.notify();
                                    });
                                    if alive.is_err() {
                                        break;
                                    }
                                }
                            }));
                            panel.overlay_task = Some(cx.spawn(async move |this, cx| {
                                while let Some(ev) = overlay_rx.recv().await {
                                    let alive = this.update(cx, |panel, cx| match ev {
                                        BrowserOverlayEvent::CredentialInline(event) => {
                                            panel.on_inline_event(event, cx);
                                        }
                                        BrowserOverlayEvent::Favicon { page, png } => {
                                            // The same icon tiles the page in Recently used.
                                            let kept = favicons::global().set(&page, &png);
                                            if panel.inline_logins.set_icon(&page, png) || kept {
                                                cx.notify();
                                            }
                                        }
                                        BrowserOverlayEvent::Passkey(message) => {
                                            panel.on_passkey(message, cx);
                                        }
                                        BrowserOverlayEvent::Rpc {
                                            request_id,
                                            op,
                                            payload,
                                        } => {
                                            panel.handle_overlay_rpc(request_id, op, payload, cx);
                                        }
                                        BrowserOverlayEvent::Mode(active) => {
                                            if panel.annotations.annotating != active {
                                                panel.annotations.annotating = active;
                                                cx.notify();
                                            }
                                        }
                                        BrowserOverlayEvent::WebToolbar { kind, data, url } => {
                                            #[cfg(feature = "panel-web-toolbar")]
                                            {
                                                let map = data.as_object().cloned();
                                                panel.laravel_toolbar.update(cx, |bar, cx| match (
                                                    kind.as_str(),
                                                    map,
                                                ) {
                                                    ("page", Some(map)) => {
                                                        bar.on_page_data(Some(map), &url, cx)
                                                    }
                                                    ("ready", _) => {
                                                        bar.on_page_data(None, &url, cx)
                                                    }
                                                    ("update", Some(map)) => {
                                                        bar.on_page_update(map, cx)
                                                    }
                                                    _ => {}
                                                });
                                                cx.notify();
                                            }
                                            #[cfg(not(feature = "panel-web-toolbar"))]
                                            let _ = (kind, data, url);
                                        }
                                        BrowserOverlayEvent::WebToolbarDetails { id, raw } => {
                                            #[cfg(feature = "panel-web-toolbar")]
                                            if let Some(map) = raw.as_object().cloned() {
                                                panel.laravel_toolbar.update(cx, |bar, cx| {
                                                    bar.on_details(&id, map, cx)
                                                });
                                            }
                                            #[cfg(not(feature = "panel-web-toolbar"))]
                                            let _ = (id, raw);
                                        }
                                        BrowserOverlayEvent::ToolbarResponse(response) => {
                                            #[cfg(feature = "panel-web-toolbar")]
                                            panel.laravel_toolbar.update(cx, |bar, cx| {
                                                bar.on_response(response, cx)
                                            });
                                            #[cfg(not(feature = "panel-web-toolbar"))]
                                            let _ = response;
                                        }
                                        BrowserOverlayEvent::LoadStart => {
                                            panel.on_load_start(cx);
                                        }
                                        BrowserOverlayEvent::PreviewResult {
                                            request_id,
                                            ok,
                                            value,
                                            error,
                                        } => {
                                            if let Some(tx) =
                                                panel.pending_preview.remove(&request_id)
                                            {
                                                let reply = if ok {
                                                    Ok(value)
                                                } else {
                                                    Err(error.unwrap_or_else(|| {
                                                        "Preview script failed.".to_owned()
                                                    }))
                                                };
                                                let _ = tx.send(reply);
                                            }
                                        }
                                        BrowserOverlayEvent::ContextMenu(
                                            ContextMenuEvent::Open(request),
                                        ) => {
                                            // A menu still open is replaced, which cancels it.
                                            panel.context_menu = Some(OpenMenu::new(request));
                                            cx.notify();
                                        }
                                        BrowserOverlayEvent::ContextMenu(
                                            ContextMenuEvent::Dismissed,
                                        ) => {
                                            if panel.context_menu.take().is_some() {
                                                cx.notify();
                                            }
                                        }
                                        BrowserOverlayEvent::OpenTab(request) => {
                                            cx.emit(BrowserTabEvent::OpenTab(request));
                                        }
                                        BrowserOverlayEvent::LoadEnd { url, status } => {
                                            panel.page_settled(&url, status);
                                            panel.on_load_end(cx);
                                        }
                                    });
                                    if alive.is_err() {
                                        break;
                                    }
                                }
                            }));
                            cx.notify();
                        });
                    }
                }
                Err(err) => {
                    if let Some(panel) = entity.upgrade() {
                        panel.update(cx, |panel, cx| {
                            panel.phase = RuntimePhase::Failed(err.to_string());
                            cx.notify();
                        });
                    }
                }
            }
        });
    }

    /// Pulls a new BGRA frame from CEF only when `frame_generation` advances,
    /// keeping the previous frame on screen across navigations so there is no
    /// blank flash or fade. The frame moves out of the view without a copy;
    /// [`Self::latest_frame`] serves captures from the image drawn here.
    fn refresh_frame(&mut self, cx: &mut Context<'_, Self>) {
        let last_gen = self
            .rendered_frame
            .as_ref()
            .map_or(0, |(generation, _)| *generation);
        let snapshot = {
            let guard = self.view.borrow();
            let Some(view) = guard.as_ref() else {
                return;
            };
            view.take_frame_if_newer(last_gen)
        };
        let Some(snapshot) = snapshot else {
            return;
        };
        // GPUI's `RenderImage` stores premultiplied 32-bit BGRA pixels directly
        // inside `image::RgbaImage`, matching CEF's `on_paint` buffer format.
        let Some(buffer) =
            image::RgbaImage::from_raw(snapshot.width, snapshot.height, snapshot.bgra)
        else {
            return;
        };
        let new_image = Arc::new(RenderImage::new(vec![image::Frame::new(buffer)]));
        let previous = self
            .rendered_frame
            .replace((snapshot.generation, new_image));
        if let Some((_, old_image)) = previous {
            cx.defer(move |cx| cx.drop_image(old_image, None));
        }
    }

    #[cfg(all(
        any(test, feature = "test-support"),
        target_os = "macos",
        feature = "panel-web-toolbar"
    ))]
    pub fn set_frame_for_test(&mut self, frame: Arc<RenderImage>, cx: &mut Context<'_, Self>) {
        self.rendered_frame = Some((1, frame));
        cx.notify();
    }

    /// The newest frame for a capture: one CEF painted since the last draw, else the frame drawn.
    fn latest_frame(&self) -> Option<conn_web::FrameSnapshot> {
        let drawn = self.rendered_frame.as_ref();
        let newer =
            self.view.borrow().as_ref().and_then(|view| {
                view.frame_if_newer(drawn.map_or(0, |(generation, _)| *generation))
            });
        newer.or_else(|| {
            let (generation, image) = drawn?;
            snapshot_of_image(*generation, image)
        })
    }

    /// The page point under `position`. A captured drag or release past the page's top or left
    /// edge keeps its negative offset, so drag controls and selection autoscroll follow it.
    fn local_coords(&self, position: Point<Pixels>) -> Option<(i32, i32)> {
        let bounds = self.last_bounds.get()?;
        let x = (f32::from(position.x) - bounds.x).round() as i32;
        let y = (f32::from(position.y) - bounds.y).round() as i32;
        Some((x, y))
    }

    /// Records a pointer event as the page receives it, view or not.
    fn note_sent(&mut self, _kind: &'static str, _x: i32, _y: i32) {
        #[cfg(any(test, feature = "test-support"))]
        self.sent_pointer.push((_kind, _x, _y));
    }

    /// The pointer events sent to the page, in page coordinates.
    #[cfg(any(test, feature = "test-support"))]
    pub fn sent_pointer_for_test(&self) -> &[(&'static str, i32, i32)] {
        &self.sent_pointer
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn page_origin_for_test(&self) -> Option<Point<Pixels>> {
        let bounds = self.last_bounds.get()?;
        Some(gpui_kit::point(px(bounds.x), px(bounds.y)))
    }
}

impl crate::web_pointer::WebPointer for BrowserPanel {
    fn handle_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if self.annotations.queue_open {
            self.annotations.queue_open = false;
            self.annotations.confirming_remove = false;
            cx.notify();
        }
        window.focus(&self.focus_handle, cx);
        self.user_load = true;
        let Some((x, y)) = self.local_coords(event.position) else {
            return;
        };
        let Some(button) = map_mouse_button(event.button) else {
            return;
        };
        self.note_sent("down", x, y);
        if let Some(view) = self.view.borrow().as_ref() {
            view.set_focus(true);
            let click_count = i32::try_from(event.click_count).unwrap_or(1).max(1);
            view.send_mouse_down(
                x,
                y,
                button,
                click_count,
                map_modifiers(event.modifiers, Some(event.button), false),
            );
        }
    }

    fn handle_mouse_up(&mut self, event: &MouseUpEvent) {
        let Some((x, y)) = self.local_coords(event.position) else {
            return;
        };
        let Some(button) = map_mouse_button(event.button) else {
            return;
        };
        self.note_sent("up", x, y);
        if let Some(view) = self.view.borrow().as_ref() {
            let click_count = i32::try_from(event.click_count).unwrap_or(1).max(1);
            view.send_mouse_up(
                x,
                y,
                button,
                click_count,
                map_modifiers(event.modifiers, None, false),
            );
        }
    }

    fn handle_mouse_move(&mut self, event: &MouseMoveEvent, leave: bool) {
        let Some((x, y)) = self.local_coords(event.position) else {
            return;
        };
        self.note_sent("move", x, y);
        if let Some(view) = self.view.borrow().as_ref() {
            view.send_mouse_move(
                x,
                y,
                map_modifiers(event.modifiers, event.pressed_button, false),
                leave,
            );
        }
    }

    fn handle_scroll(&mut self, event: &ScrollEvent) {
        let Some((x, y)) = self.local_coords(event.position) else {
            return;
        };
        let Some(wheel) = wheel_deltas(&mut self.wheel, event, std::time::Instant::now()) else {
            return;
        };
        if let Some(view) = self.view.borrow().as_ref() {
            let modifiers = map_modifiers(event.modifiers, None, false);
            if wheel.precise {
                view.send_precise_mouse_wheel(x, y, wheel.dx, wheel.dy, modifiers);
            } else {
                view.send_mouse_wheel(x, y, wheel.dx, wheel.dy, modifiers);
            }
        }
    }
}

impl BrowserPanel {
    /// Escape cancels the open menu; Up and Down move through it; Enter runs the highlighted row.
    fn handle_context_menu_key(&mut self, key: &str, cx: &mut Context<'_, Self>) {
        match key {
            "escape" => self.context_menu = None,
            "down" | "up" => {
                if let Some(menu) = self.context_menu.as_mut() {
                    menu.step(key == "down");
                }
            }
            "enter" => {
                if self
                    .context_menu
                    .as_ref()
                    .is_some_and(OpenMenu::choose_cursor)
                {
                    self.context_menu = None;
                }
            }
            _ => return,
        }
        cx.notify();
    }

    fn choose_context_row(
        &mut self,
        index: usize,
        _window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if self
            .context_menu
            .as_ref()
            .is_some_and(|menu| menu.choose(index))
        {
            self.context_menu = None;
            cx.notify();
        }
    }

    fn hover_context_row(&mut self, index: usize, cx: &mut Context<'_, Self>) {
        if let Some(menu) = self.context_menu.as_mut() {
            menu.hover(index);
            cx.notify();
        }
    }

    fn dismiss_context_menu(&mut self, _window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.context_menu.take().is_some() {
            cx.notify();
        }
    }

    fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if !self.focus_handle.is_focused(window) {
            return;
        }
        if self.context_menu.is_some() {
            // The open menu takes the keyboard; nothing reaches the page.
            self.handle_context_menu_key(event.keystroke.key.as_str(), cx);
            cx.stop_propagation();
            return;
        }
        if is_annotation_toggle_shortcut(&event.keystroke) {
            // Conn's `isAnnotationToggleShortcut` (`Cmd/Ctrl+Shift+A`): the page never sees it, so
            // the overlay's own handler cannot toggle a second time.
            if !event.is_held {
                self.toggle_annotating_mode(window, cx);
            }
            cx.stop_propagation();
            return;
        }
        // The picker under a sign-in field takes the arrow keys and Enter on a highlighted row.
        // Escape closes it and still reaches the page, as in T3.
        let modifiers = event.keystroke.modifiers;
        if !modifiers.platform
            && !modifiers.control
            && !modifiers.alt
            && !modifiers.shift
            && self.handle_inline_key(event.keystroke.key.as_str(), cx)
        {
            cx.stop_propagation();
            return;
        }
        let guard = self.view.borrow();
        let Some(view) = guard.as_ref() else {
            return;
        };

        let ks = &event.keystroke;

        // Toggle Developer Tools (`Alt+Command+I`, as in Conn desktop's View menu).
        if ks.modifiers.platform && ks.modifiers.alt && !ks.modifiers.control && ks.key == "i" {
            if view.has_dev_tools() {
                view.close_dev_tools();
            } else {
                view.show_dev_tools(None);
            }
            cx.stop_propagation();
            return;
        }

        // Dispatch standard macOS Cmd+edit shortcuts directly to the focused frame.
        if let Some(edit_cmd) = crate::web_keyboard::standard_edit_command(ks) {
            view.execute_edit_command(edit_cmd);
            cx.stop_propagation();
            return;
        }

        crate::web_keyboard::dispatch_key_down(view, ks, event.is_held);
        cx.stop_propagation();
    }

    fn handle_key_up(
        &mut self,
        event: &KeyUpEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        if !self.focus_handle.is_focused(window) {
            return;
        }
        let guard = self.view.borrow();
        let Some(view) = guard.as_ref() else {
            return;
        };

        crate::web_keyboard::dispatch_key_up(view, &event.keystroke);
        cx.stop_propagation();
    }

    fn render_nav_toolbar_group(&self, cx: &mut Context<'_, Self>) -> gpui_kit::Div {
        let fg = to_hsla(self.tokens.foreground);
        let muted = to_hsla(self.tokens.muted_foreground);
        let hover_bg = to_hsla(self.tokens.shell_highlight);
        let control_bg = to_hsla(self.tokens.shell_control);
        let border = to_hsla(self.tokens.shell_divider_header);

        let back_color = if self.can_go_back() { fg } else { muted };
        let forward_color = if self.can_go_forward() { fg } else { muted };

        let back_btn = div()
            .id("browser-nav-back")
            .a11y_button("browser.nav.back", "Back")
            .size(px(TOOLBAR_BUTTON_SIZE_PX))
            .rounded(px(9999.0))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .on_click(cx.listener(|this, _, _, cx| this.go_back(cx)))
            .child(superhero_icon(
                "superhero/arrow-left.svg",
                NAV_ICON_SIZE_PX,
                back_color,
            ));

        let forward_btn = div()
            .id("browser-nav-forward")
            .a11y_button("browser.nav.forward", "Forward")
            .size(px(TOOLBAR_BUTTON_SIZE_PX))
            .rounded(px(9999.0))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .on_click(cx.listener(|this, _, _, cx| this.go_forward(cx)))
            .child(superhero_icon(
                "superhero/arrow-right.svg",
                NAV_ICON_SIZE_PX,
                forward_color,
            ));

        // Web's `RefreshIcon` spins while the page loads (`motion-safe:visible-animate-spin`,
        // one linear turn per second). GPUI's animation stays still under Reduce Motion.
        let loading = self.is_loading();
        let reload_icon = superhero_icon("superhero/refresh.svg", NAV_ICON_SIZE_PX, fg);
        let reload_icon = if loading {
            reload_icon
                .with_animation(
                    "browser-reload-spin",
                    Animation::new(Duration::from_secs(1)).repeat(),
                    |icon, delta| {
                        icon.with_transformation(Transformation::rotate(percentage(delta)))
                    },
                )
                .into_any_element()
        } else {
            reload_icon.into_any_element()
        };

        let reload_btn = div()
            .id("browser-nav-reload")
            .a11y_button("browser.nav.reload", "Reload")
            .size(px(TOOLBAR_BUTTON_SIZE_PX))
            .rounded(px(9999.0))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .hover(move |s| s.bg(hover_bg))
            .on_click(cx.listener(|this, _, _, cx| this.reload(cx)))
            .child(reload_icon);

        h_flex()
            .flex_shrink_0()
            .h(px(TOOLBAR_HEIGHT_PX))
            .px(px(TOOLBAR_INNER_PADDING_PX))
            .gap(px(2.0))
            .items_center()
            .rounded(px(9999.0))
            .bg(control_bg)
            .border_1()
            .border_color(border)
            .child(back_btn)
            .child(forward_btn)
            .child(reload_btn)
    }

    fn render_vault_logins_popover(
        &self,
        cx: &mut Context<'_, Self>,
    ) -> Option<gpui_kit::AnyElement> {
        if !self.vault_logins.open {
            return None;
        }
        let fg = to_hsla(self.tokens.foreground);
        let muted = to_hsla(self.tokens.muted_foreground);
        let bg = to_hsla(self.tokens.popover);
        let border = to_hsla(self.tokens.shell_inner_border);
        let hover = to_hsla(self.tokens.shell_highlight);
        let btn_bg = to_hsla(self.tokens.shell_control_raised);
        let btn_border = to_hsla(self.tokens.shell_control_raised_border);

        let mut list = v_flex()
            .id("browser-vault-popover")
            .a11y_group("browser.vault.popover", "Vault logins")
            .w(px(280.0))
            .max_h(px(320.0))
            .p(px(8.0))
            .gap(px(6.0))
            .rounded(px(12.0))
            .bg(bg)
            .border_1()
            .border_color(border)
            .shadow_lg()
            .floating_surface()
            .child(
                h_flex()
                    .items_center()
                    .justify_between()
                    .px(px(4.0))
                    .child(
                        h_flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(superhero_icon("superhero/key.svg", 13.0, fg))
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(fg)
                                    .child("Vault logins"),
                            ),
                    )
                    .child(
                        div()
                            .id("browser-vault-close")
                            .a11y_button("browser.vault.close", "Close Vault logins")
                            .px(px(5.0))
                            .py(px(2.0))
                            .rounded(px(5.0))
                            .cursor_pointer()
                            .hover(move |s| s.bg(hover))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.vault_logins.open = false;
                                cx.notify();
                            }))
                            .child(superhero_icon("superhero/close.svg", 11.0, muted)),
                    ),
            );

        if let Some(feedback) = &self.vault_logins.feedback {
            list = list.child(
                div()
                    .px(px(6.0))
                    .text_size(px(11.0))
                    .text_color(muted)
                    .child(feedback.clone()),
            );
        }

        if self.vault_logins.loading {
            list = list.child(
                div()
                    .px(px(6.0))
                    .py(px(8.0))
                    .text_size(px(12.0))
                    .text_color(muted)
                    .child("Checking Vault…"),
            );
        } else if self.vault_logins.status == Some(VaultLoginsStatus::Locked) {
            list = list.child(
                v_flex()
                    .gap(px(6.0))
                    .px(px(4.0))
                    .py(px(4.0))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(muted)
                            .child("Vault is locked."),
                    )
                    .child(
                        div()
                            .id("browser-vault-unlock")
                            .a11y_button("browser.vault.unlock", "Unlock Vault")
                            .px(px(10.0))
                            .py(px(5.0))
                            .rounded(px(6.0))
                            .bg(btn_bg)
                            .border_1()
                            .border_color(btn_border)
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(fg)
                            .cursor_pointer()
                            .hover(move |s| s.bg(hover))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.toggle_vault_logins_popover(true, cx);
                            }))
                            .child("Unlock Vault…"),
                    ),
            );
        } else if let Some(err) = &self.vault_logins.error {
            list = list.child(
                div()
                    .px(px(6.0))
                    .py(px(4.0))
                    .text_size(px(12.0))
                    .text_color(muted)
                    .child(err.clone()),
            );
        } else if self.vault_logins.items.is_empty() {
            list = list.child(
                div()
                    .px(px(6.0))
                    .py(px(6.0))
                    .text_size(px(12.0))
                    .text_color(muted)
                    .child("No saved Vault logins for this HTTPS origin."),
            );
        } else {
            for item in &self.vault_logins.items {
                let id_u = item.id.clone();
                let id_p = item.id.clone();
                let id_o = item.id.clone();
                let pill =
                    |id: String, label: &'static str, field: VaultLoginField, item_id: String| {
                        div()
                            .id(gpui_kit::SharedString::from(id))
                            .a11y_button(
                                gpui_kit::SharedString::from(format!(
                                    "browser.vault.fill.{}.{}",
                                    item_id,
                                    field.as_str()
                                )),
                                format!("Fill {label}"),
                            )
                            .px(px(6.0))
                            .py(px(2.0))
                            .rounded(px(5.0))
                            .bg(btn_bg)
                            .border_1()
                            .border_color(btn_border)
                            .text_size(px(11.0))
                            .text_color(fg)
                            .cursor_pointer()
                            .hover(move |s| s.bg(hover))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.fill_vault_login(item_id.clone(), field, cx);
                            }))
                            .child(label)
                    };
                list = list.child(
                    v_flex()
                        .gap(px(4.0))
                        .px(px(6.0))
                        .py(px(6.0))
                        .rounded(px(8.0))
                        .bg(to_hsla(self.tokens.shell_settings_card))
                        .border_1()
                        .border_color(to_hsla(self.tokens.shell_settings_card_border))
                        .child(inline::popover_title(
                            &item.id,
                            self.vault_logins.icons.get(&item.id),
                            item.title.clone(),
                            fg,
                        ))
                        .children(item.username.as_ref().map(|u| {
                            div()
                                .text_size(px(11.0))
                                .text_color(muted)
                                .truncate()
                                .child(u.clone())
                        }))
                        .child(
                            h_flex()
                                .gap(px(4.0))
                                .pt(px(2.0))
                                .child(pill(
                                    format!("vault-fill-user-{}", item.id),
                                    "User",
                                    VaultLoginField::Username,
                                    id_u,
                                ))
                                .child(pill(
                                    format!("vault-fill-pass-{}", item.id),
                                    "Password",
                                    VaultLoginField::Password,
                                    id_p,
                                ))
                                .child(pill(
                                    format!("vault-fill-otp-{}", item.id),
                                    "OTP",
                                    VaultLoginField::Otp,
                                    id_o,
                                )),
                        ),
                );
            }
        }

        let top_px = if self.hide_toolbar { 4.0 } else { 42.0 };
        Some(
            div()
                .absolute()
                .top(px(top_px))
                .right(px(72.0))
                .child(list)
                .into_any_element(),
        )
    }

    /// The overflow menu (`PreviewMoreMenu`), below the right edge of the toolbar. It lists only
    /// what the embedded browser can do today; see the report for the items still missing.
    fn render_more_menu(&self, cx: &mut Context<'_, Self>) -> gpui_kit::AnyElement {
        let tokens = &self.tokens;
        let hover = to_hsla(tokens.shell_highlight);
        let text_color = to_hsla(tokens.popover_foreground);
        let muted = to_hsla(tokens.muted_foreground);
        let page = self.shown_url.clone();
        let can_open_external = page.starts_with("http://") || page.starts_with("https://");

        // Web's `PreviewMoreMenu` has one DevTools item, "Open DevTools": it opens Chrome's
        // DevTools in a separate window, or focuses it when it is already open.
        let has_view = self.view.borrow().is_some();
        let dev_tools = div()
            .id("browser-more-devtools")
            .a11y_button("browser.more.devtools", "Open DevTools")
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .min_h(px(28.0))
            .px(px(8.0))
            .py(px(4.0))
            .rounded(px(8.0))
            .text_size(px(UI_TEXT_PX))
            .line_height(px(UI_LINE_HEIGHT_PX))
            .text_color(text_color)
            .when(has_view, |el| {
                el.cursor_pointer()
                    .hover(move |s| s.bg(hover))
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some(view) = this.view.borrow().as_ref() {
                            view.show_dev_tools(None);
                        }
                        this.more_menu_open = false;
                        cx.notify();
                    }))
            })
            .when(!has_view, |el| el.opacity(0.5))
            .child(superhero_icon("superhero/code.svg", 14.0, muted))
            .child("Open DevTools");

        let open_external = div()
            .id("browser-more-open-external")
            .a11y_button("browser.more.open-external", "Open in system browser")
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .min_h(px(28.0))
            .px(px(8.0))
            .py(px(4.0))
            .rounded(px(8.0))
            .text_size(px(UI_TEXT_PX))
            .line_height(px(UI_LINE_HEIGHT_PX))
            .text_color(text_color)
            .when(can_open_external, |el| {
                el.cursor_pointer()
                    .hover(move |s| s.bg(hover))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.open_url(&page);
                        this.more_menu_open = false;
                        cx.notify();
                    }))
            })
            .when(!can_open_external, |el| el.opacity(0.5))
            .child(superhero_icon("superhero/external-link.svg", 14.0, muted))
            .child("Open in system browser");

        let menu = v_flex()
            .id("browser-more-menu-popup")
            .a11y(gpui_kit::Role::Menu, "browser.more.menu", "Browser menu")
            .min_w(px(200.0))
            .p(px(4.0))
            .rounded(px(12.0))
            .bg(to_hsla(tokens.popover))
            .border_1()
            .border_color(to_hsla(tokens.foreground.with_alpha(0.08)))
            .shadow(vec![conn_ui::chrome::dropdown_glass_shadow(tokens)])
            .floating_surface()
            .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                this.more_menu_open = false;
                cx.notify();
            }))
            .child(dev_tools)
            .child(open_external);

        conn_ui::overlay::deferred(
            div()
                .absolute()
                .top(px(TOOLBAR_HEIGHT_PX + 6.0))
                .right(px(0.0))
                .child(menu),
        )
        .with_priority(3)
        .into_any_element()
    }

    /// Renders the address-bar trailing Vault controls (passkey waiting status + HTTPS Vault button).
    pub fn render_vault_slot(&self, cx: &mut Context<'_, Self>) -> Option<gpui_kit::AnyElement> {
        let passkey_active = self.passkeys.is_active();
        let is_https = https_origin(&self.current_url()).is_some();
        if !passkey_active && !is_https {
            return None;
        }
        let fg = to_hsla(self.tokens.foreground);
        let muted = to_hsla(self.tokens.muted_foreground);
        let vault_hover = to_hsla(self.tokens.shell_highlight);

        let vault_btn = is_https.then(|| {
            div()
                .id("browser-vault-logins-btn")
                .a11y_button("browser.vault.open", "Vault logins")
                .size(px(22.0))
                .rounded(px(9999.0))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .when(self.vault_logins.open, |el| el.bg(vault_hover))
                .hover(move |s| s.bg(vault_hover))
                .conn_tooltip("Fill login from Vault", &self.tokens)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.toggle_vault_logins_popover(false, cx);
                }))
                .child(superhero_icon(
                    "superhero/key.svg",
                    13.0,
                    if self.vault_logins.open { fg } else { muted },
                ))
        });

        Some(
            h_flex()
                .flex_shrink_0()
                .items_center()
                .gap(px(6.0))
                .children(passkey_active.then(|| {
                    div()
                        .id("browser-passkey-status")
                        .a11y_group("browser.passkey-status", "Waiting for Vault")
                        .text_size(px(11.0))
                        .text_color(muted)
                        .child("Waiting for Vault…")
                }))
                .children(vault_btn)
                .into_any_element(),
        )
    }

    /// Renders the toolbar Annotations button (comment icon, active tint, waiting badge).
    pub fn render_annotations_button(&self, cx: &mut Context<'_, Self>) -> gpui_kit::AnyElement {
        let fg = to_hsla(self.tokens.foreground);
        let hover_bg = to_hsla(self.tokens.shell_highlight);
        let primary = to_hsla(self.tokens.primary);
        let primary_fg = to_hsla(self.tokens.primary_foreground);

        let counts = self.annotations.counts();
        let annotating = self.annotations.annotating;
        let annotations_open = self.annotations.queue_open;
        let annotations_label = if counts.waiting > 0 {
            format!("Annotations ({} waiting)", counts.waiting)
        } else {
            "Annotations".to_owned()
        };

        div()
            .id("browser-annotations-queue")
            .test_support()
            .a11y_button("browser.annotations.queue", annotations_label.clone())
            .h(px(TOOLBAR_BUTTON_SIZE_PX))
            .min_w(px(TOOLBAR_BUTTON_SIZE_PX))
            .when(counts.waiting > 0, |el| el.px(px(6.0)))
            .rounded(px(9999.0))
            .flex()
            .flex_row()
            .items_center()
            .justify_center()
            .gap(px(4.0))
            .cursor_pointer()
            .when(annotations_open, |el| el.bg(hover_bg))
            .when(annotating, |el| {
                el.bg(chrome::alpha(self.tokens.primary, 0.22))
            })
            .hover(move |s| s.bg(hover_bg))
            .conn_tooltip(annotations_label, &self.tokens)
            .on_click(cx.listener(|this, _, _, cx| {
                this.annotations.toggle_queue();
                cx.notify();
            }))
            .child(superhero_icon(
                "superhero/comment-text.svg",
                NAV_ICON_SIZE_PX,
                if annotating { primary } else { fg },
            ))
            .when(counts.waiting > 0, |el| {
                el.child(
                    div()
                        .min_w(px(16.0))
                        .h(px(16.0))
                        .px(px(4.0))
                        .rounded(px(9999.0))
                        .bg(primary)
                        .text_color(primary_fg)
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(10.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(counts.waiting.to_string()),
                )
            })
            .into_any_element()
    }

    /// Renders the floating Annotation Queue popover when open, anchored below-right of the right pill.
    pub fn render_annotations_popover(
        &self,
        cx: &mut Context<'_, Self>,
    ) -> Option<gpui_kit::AnyElement> {
        if !self.annotations.queue_open {
            return None;
        }
        let entity = cx.entity();
        let callbacks = QueuePopoverCallbacks {
            on_toggle_annotating: {
                let entity = entity.clone();
                Rc::new(move |window, cx| {
                    entity.update(cx, |this, cx| {
                        this.toggle_annotating_mode(window, cx);
                    });
                })
            },
            on_remove_ids: {
                let entity = entity.clone();
                Rc::new(move |ids, _, cx| {
                    entity.update(cx, |this, cx| {
                        this.annotations.confirming_remove = false;
                        cx.emit(AnnotationAction::Remove { ids });
                        cx.notify();
                    });
                })
            },
            on_change_claim: {
                let entity = entity.clone();
                Rc::new(move |id, change, _, cx| {
                    entity.update(cx, |_this, cx| {
                        cx.emit(AnnotationAction::ChangeClaim { id, change });
                        cx.notify();
                    });
                })
            },
            on_set_confirming_remove: {
                let entity = entity.clone();
                Rc::new(move |confirming, _, cx| {
                    entity.update(cx, |this, cx| {
                        this.annotations.confirming_remove = confirming;
                        cx.notify();
                    });
                })
            },
            on_close: Rc::new(move |_, cx| {
                entity.update(cx, |this, cx| {
                    this.annotations.queue_open = false;
                    this.annotations.confirming_remove = false;
                    cx.notify();
                });
            }),
        };
        Some(render_queue_popover(
            &self.annotations,
            &self.tokens,
            QueuePopoverAnchor::BelowRight,
            callbacks,
        ))
    }

    fn render_annotations_toolbar_group(&self, cx: &mut Context<'_, Self>) -> gpui_kit::Div {
        let fg = to_hsla(self.tokens.foreground);
        let muted = to_hsla(self.tokens.muted_foreground);
        let hover_bg = to_hsla(self.tokens.shell_highlight);
        let control_bg = to_hsla(self.tokens.shell_control);
        let border = to_hsla(self.tokens.shell_divider_header);
        let primary = to_hsla(self.tokens.primary);
        let annotating = self.annotations.annotating;

        let annotations_btn = self.render_annotations_button(cx);

        let more_open = self.more_menu_open;
        let more_btn = div()
            .id("browser-more-menu")
            .a11y_button("browser.more", "Browser menu")
            .size(px(TOOLBAR_BUTTON_SIZE_PX))
            .rounded(px(9999.0))
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .when(more_open, |el| el.bg(hover_bg))
            .hover(move |s| s.bg(hover_bg))
            .conn_tooltip("More", &self.tokens)
            .on_click(cx.listener(|this, _, _, cx| {
                this.more_menu_open = !this.more_menu_open;
                cx.notify();
            }))
            .child(superhero_icon(
                "superhero/more-vertical.svg",
                NAV_ICON_SIZE_PX,
                if more_open { fg } else { muted },
            ));

        let mut anchor = div().relative().flex_shrink_0().child(
            h_flex()
                .h(px(TOOLBAR_HEIGHT_PX))
                .px(px(TOOLBAR_INNER_PADDING_PX))
                .gap(px(2.0))
                .items_center()
                .rounded(px(9999.0))
                .bg(control_bg)
                .border_1()
                .border_color(if annotating { primary } else { border })
                .child(annotations_btn)
                .child(more_btn),
        );

        if more_open {
            anchor = anchor.child(self.render_more_menu(cx));
        }

        if let Some(popover) = self.render_annotations_popover(cx) {
            anchor = anchor.child(popover);
        }

        anchor
    }
}

impl Render for BrowserPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        self.window_handle = Some(window.window_handle());
        // Keep the address field on the page's URL (navigation, redirects, links).
        let current_url = self
            .view
            .borrow()
            .as_ref()
            .map(BrowserView::url)
            .filter(|u| !u.is_empty())
            .unwrap_or_else(|| self.url.clone());
        if current_url != self.shown_url {
            self.shown_url = current_url.clone();
            if !self.hide_toolbar {
                self.url_input.update(cx, |input, cx| {
                    input.set_value(address_text(&current_url), window, cx);
                });
            }
            self.report_title(cx);
        }

        let field_bg = to_hsla(self.tokens.shell_field);
        let field_border = to_hsla(self.tokens.shell_divider_header);
        let divider = to_hsla(self.tokens.shell_divider);
        let muted = to_hsla(self.tokens.muted_foreground);
        let fg = to_hsla(self.tokens.foreground);
        let tile_bg = to_hsla(self.tokens.shell_tile);
        let tile_border = to_hsla(self.tokens.shell_tile_border);

        let body = {
            self.last_scale.set(window.scale_factor().max(1.0));
            if self.visible.get() {
                self.refresh_frame(cx);
            }

            let has_view = self.view.borrow().is_some();
            let cursor_style = self
                .view
                .borrow()
                .as_ref()
                .map_or(CursorStyle::Arrow, |v| map_cursor_style(v.cursor()));
            let current_image = self.rendered_frame.as_ref().map(|(_, img)| img.clone());

            let status_message = match &self.phase {
                RuntimePhase::Downloading(pct) => Some(format!("Downloading Chromium… {pct}%")),
                RuntimePhase::Starting => Some("Starting Chromium…".to_owned()),
                RuntimePhase::Failed(err) => Some(format!("Chromium failed: {err}")),
                RuntimePhase::Idle if !has_view => {
                    Some("Press Enter in the URL bar to load a page.".to_owned())
                }
                RuntimePhase::Running | RuntimePhase::Idle => None,
            };

            let view_for_prepaint = self.view.clone();
            let hit_tester_for_prepaint = self.hit_tester.clone();
            let annotator_id = self.annotator_id.clone();
            let show_cef_surface = !self.recent_page_visible()
                && self
                    .view
                    .borrow()
                    .as_ref()
                    .and_then(BrowserView::load_error)
                    .is_none();
            let last_bounds = self.last_bounds.clone();
            let last_scale = self.last_scale.clone();
            let should_create = matches!(self.phase, RuntimePhase::Running) && !has_view;
            let entity = cx.entity().downgrade();
            let visible = self.visible.clone();
            let applied_size = self.applied_size.clone();
            let applied_hidden = self.applied_hidden.clone();
            let applied_frame_rate = self.applied_frame_rate.clone();

            let card_clip = self.card_clip.clone();
            let pointer_target = cx.entity().downgrade();
            let page_canvas = canvas(
                move |bounds, window, cx| {
                    let scale = window.scale_factor().max(1.0);
                    last_scale.set(scale);
                    let rect = WebRect {
                        x: f32::from(bounds.origin.x),
                        y: f32::from(bounds.origin.y),
                        width: f32::from(bounds.size.width),
                        height: f32::from(bounds.size.height),
                    };
                    last_bounds.set(Some(rect));
                    let usable = rect.width >= 1.0 && rect.height >= 1.0;

                    if view_for_prepaint.borrow().is_some() {
                        if usable {
                            let size_key = (
                                rect.width.round() as i32,
                                rect.height.round() as i32,
                                scale.to_bits(),
                            );
                            if applied_size.get() != Some(size_key) {
                                applied_size.set(Some(size_key));
                                if let Some(view) = view_for_prepaint.borrow().as_ref() {
                                    view.set_size(rect.width, rect.height, scale);
                                }
                            }
                            let frame_rate = conn_web::frame_rate_for_refresh_interval(
                                window.refresh_interval(cx),
                            );
                            if applied_frame_rate.get() != Some(frame_rate) {
                                applied_frame_rate.set(Some(frame_rate));
                                if let Some(view) = view_for_prepaint.borrow().as_ref() {
                                    view.set_frame_rate(frame_rate);
                                }
                            }
                        }
                        apply_hidden(
                            &view_for_prepaint,
                            &applied_hidden,
                            !(usable && visible.get()),
                        );
                    } else if should_create && let Some(panel) = entity.upgrade() {
                        panel.update(cx, |panel, cx| panel.maybe_create_view_deferred(cx));
                    }

                    if usable && visible.get() && show_cef_surface {
                        if let Some(tester) = hit_tester_for_prepaint.borrow().as_ref()
                            && let Some((window_id, global_frame)) =
                                annotator_surfaces::window_surface_frame(window, bounds)
                        {
                            annotator_surfaces::upsert(
                                &annotator_id,
                                Some("Browser"),
                                window_id,
                                global_frame,
                                tester,
                            );
                        }
                    } else {
                        annotator_surfaces::remove(&annotator_id);
                    }
                    window.insert_hitbox(bounds, gpui_kit::HitboxBehavior::Normal)
                },
                move |bounds, hitbox, window, cx| {
                    let corners = card_clip.frame_corners(bounds);
                    crate::web_pointer::listen(
                        pointer_target,
                        hitbox,
                        corners,
                        cursor_style,
                        window,
                        cx,
                    );
                    if let Some(image) = current_image.as_ref() {
                        let _ =
                            window.paint_image(bounds, bounds, corners, image.clone(), 0, false);
                    }
                },
            )
            .size_full();

            let mut container = div()
                .id("browser-page-viewport")
                .a11y(
                    gpui_kit::Role::Document,
                    "browser.viewport",
                    format!("Browser page {}", self.url),
                )
                .relative()
                .flex_1()
                .min_h_0()
                .w_full()
                .overflow_hidden()
                .track_focus(&self.focus_handle)
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                    this.handle_key_down(event, window, cx);
                }))
                .on_key_up(cx.listener(|this, event: &KeyUpEvent, window, cx| {
                    this.handle_key_up(event, window, cx);
                }))
                .child(page_canvas);

            // A page that failed to load: say why, in the page area, with a way to try again.
            let load_error = self
                .view
                .borrow()
                .as_ref()
                .and_then(BrowserView::load_error);
            if let Some(error) = load_error {
                let retry_url = error.url.clone();
                container = container.child(
                    v_flex()
                        .id("browser-load-error")
                        .a11y_group("browser.load-error", "Page failed to load")
                        .absolute()
                        .inset_0()
                        .items_center()
                        .justify_center()
                        .gap(px(10.0))
                        .bg(to_hsla(self.tokens.background))
                        .child(
                            div()
                                .text_size(px(UI_TEXT_PX))
                                .line_height(px(UI_LINE_HEIGHT_PX))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(fg)
                                .child(error.message()),
                        )
                        .child(
                            div()
                                .text_size(px(UI_TEXT_PX))
                                .line_height(px(UI_LINE_HEIGHT_PX))
                                .text_color(muted)
                                .child(error.name()),
                        )
                        .child(
                            div()
                                .id("browser-load-error-retry")
                                .a11y_button("browser.load-error.retry", "Retry")
                                .h(px(28.0))
                                .px(px(12.0))
                                .flex()
                                .items_center()
                                .rounded(px(9999.0))
                                .bg(tile_bg)
                                .border_1()
                                .border_color(tile_border)
                                .text_size(px(UI_TEXT_PX))
                                .text_color(fg)
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.user_load = true;
                                    if let Some(view) = this.view.borrow().as_ref() {
                                        view.load_url(&retry_url);
                                    }
                                    cx.notify();
                                }))
                                .child("Retry"),
                        ),
                );
            }

            if self.recent_page_visible() {
                // The new-tab page replaces the blank page. Its rows open pages even while
                // Chromium starts, so the warm-up or a failed start shows as a line under them.
                let notice = status_message.filter(|_| !matches!(self.phase, RuntimePhase::Idle));
                container = container.child(self.render_recent_page(notice, cx));
            } else if let Some(message) = status_message {
                container = container.child(
                    v_flex()
                        .absolute()
                        .inset_0()
                        .items_center()
                        .justify_center()
                        .gap(px(10.0))
                        .child(
                            div()
                                .size(px(40.0))
                                .rounded(px(10.0))
                                .bg(tile_bg)
                                .border_1()
                                .border_color(tile_border)
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(superhero_icon("superhero/globe.svg", 18.0, fg)),
                        )
                        .child(
                            div()
                                .text_size(px(UI_TEXT_PX))
                                .line_height(px(UI_LINE_HEIGHT_PX))
                                .text_color(muted)
                                .child(message),
                        ),
                );
            }
            container
        };

        let vault_popover = self.render_vault_logins_popover(cx);
        let inline_picker = self.render_inline_logins_picker(cx);
        #[cfg(feature = "panel-web-toolbar")]
        let laravel_bar = self
            .laravel_toolbar
            .read(cx)
            .is_visible()
            .then(|| self.laravel_toolbar.clone());
        #[cfg(not(feature = "panel-web-toolbar"))]
        let laravel_bar: Option<gpui_kit::AnyElement> = None;
        let context_menu = self.context_menu.as_ref().and_then(|menu| {
            let bounds = self.last_bounds.get()?;
            let (x, y) = menu.position();
            let origin = gpui_kit::point(px(bounds.x + x as f32), px(bounds.y + y as f32));
            let actions = MenuActions {
                choose: Self::choose_context_row,
                hover: Self::hover_context_row,
                dismiss: Self::dismiss_context_menu,
            };
            Some(render_context_menu(
                menu,
                origin,
                &self.tokens,
                &actions,
                cx,
            ))
        });

        if self.hide_toolbar {
            return v_flex()
                .relative()
                .flex_1()
                .min_h_0()
                .w_full()
                .child(body)
                .children(laravel_bar)
                .children(vault_popover)
                .children(inline_picker)
                .children(context_menu);
        }

        let vault_slot = self.render_vault_slot(cx);

        v_flex()
            .relative()
            .size_full()
            .child(
                div()
                    .id("browser-toolbar")
                    .a11y(
                        gpui_kit::Role::Toolbar,
                        "browser.toolbar",
                        "Browser toolbar",
                    )
                    .flex()
                    .flex_row()
                    .w_full()
                    .pt(px(TOOLBAR_PAD_Y_PX))
                    .pb(px(TOOLBAR_PAD_Y_PX))
                    .pl(px(TOOLBAR_PAD_START_PX))
                    .pr(px(TOOLBAR_PAD_END_PX))
                    .gap(px(8.0))
                    .items_center()
                    .child(self.render_nav_toolbar_group(cx))
                    .child(
                        div()
                            .id("browser-url-bar")
                            .a11y_group("browser.url-bar", format!("Address bar: {}", self.url))
                            .flex()
                            .flex_row()
                            .flex_1()
                            .min_w_0()
                            .h(px(TOOLBAR_HEIGHT_PX))
                            .rounded(px(9999.0))
                            .bg(field_bg)
                            .border_1()
                            .border_color(field_border)
                            .pl(px(8.0))
                            .pr(px(6.0))
                            .gap(px(6.0))
                            .items_center()
                            .child(superhero_icon("superhero/globe.svg", 14.0, muted))
                            .child(
                                div().flex_1().min_w_0().child(
                                    Input::new(&self.url_input)
                                        .appearance(false)
                                        .px_0()
                                        .text_size(px(UI_TEXT_PX)),
                                ),
                            )
                            .children(vault_slot),
                    )
                    .child(self.render_annotations_toolbar_group(cx)),
            )
            .child(div().w_full().h(px(1.0)).bg(divider))
            .child(body)
            .children(laravel_bar)
            .children(vault_popover)
            .children(inline_picker)
            .children(context_menu)
    }
}

fn apply_color_scheme(view: &BrowserView, scheme: conn_panel_proto::ColorScheme) {
    let Some(cdp) = view.cdp() else {
        return;
    };
    let value = match scheme {
        conn_panel_proto::ColorScheme::System => "",
        conn_panel_proto::ColorScheme::Light => "light",
        conn_panel_proto::ColorScheme::Dark => "dark",
    };
    cdp.send(
        "Emulation.setEmulatedMedia",
        serde_json::json!({
            "features": [{
                "name": "prefers-color-scheme",
                "value": value,
            }]
        }),
        Box::new(|_| {}),
    );
}

/// Logs the browser panel's start-up steps: to stderr with `CONN_WEB_TRACE=1`, and in debug
/// builds to `/tmp/conn-web-trace.log`.
fn trace_browser(what: &str) {
    conn_web::trace("conn-browser", what);
}

fn default_browser_url() -> String {
    std::env::var(DEFAULT_URL_ENV)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_FALLBACK_URL.to_owned())
}

/// A page that shows nothing: the first load and an empty tab.
fn is_blank_page(url: &str) -> bool {
    url.is_empty() || url == DEFAULT_FALLBACK_URL
}

/// What the address field shows for `url`: a blank page shows the placeholder, not `about:blank`.
fn address_text(url: &str) -> String {
    if url == DEFAULT_FALLBACK_URL {
        String::new()
    } else {
        url.to_owned()
    }
}

fn normalize_url(raw: &str) -> String {
    super::address::resolve_address(raw)
}

/// The page-area status for the runtime's state.
fn runtime_phase(state: &WebRuntimeState) -> RuntimePhase {
    match state {
        WebRuntimeState::Running => RuntimePhase::Running,
        WebRuntimeState::Downloading { progress_percent } => {
            RuntimePhase::Downloading(*progress_percent)
        }
        WebRuntimeState::Failed(why) => RuntimePhase::Failed(why.clone()),
        WebRuntimeState::Starting | WebRuntimeState::NotInstalled => RuntimePhase::Starting,
    }
}

fn initial_phase() -> RuntimePhase {
    match WebRuntime::global().state() {
        WebRuntimeState::Running => RuntimePhase::Running,
        WebRuntimeState::Starting => RuntimePhase::Starting,
        WebRuntimeState::Downloading { progress_percent } => {
            RuntimePhase::Downloading(progress_percent)
        }
        WebRuntimeState::Failed(why) => RuntimePhase::Failed(why),
        WebRuntimeState::NotInstalled => RuntimePhase::Idle,
    }
}

/// Sends the hidden state to CEF only when it changes.
fn apply_hidden(
    view: &Rc<RefCell<Option<BrowserView>>>,
    applied: &Rc<Cell<Option<bool>>>,
    hidden: bool,
) {
    if applied.get() == Some(hidden) {
        return;
    }
    if let Some(view) = view.borrow().as_ref() {
        view.set_hidden(hidden);
        applied.set(Some(hidden));
    }
}

fn map_mouse_button(button: MouseButton) -> Option<WebMouseButton> {
    match button {
        MouseButton::Left => Some(WebMouseButton::Left),
        MouseButton::Middle => Some(WebMouseButton::Middle),
        MouseButton::Right => Some(WebMouseButton::Right),
        MouseButton::Navigate(_) => None,
    }
}

fn map_modifiers(
    modifiers: GpuiModifiers,
    pressed_button: Option<MouseButton>,
    is_repeat: bool,
) -> WebModifiers {
    WebModifiers {
        shift: modifiers.shift,
        control: modifiers.control,
        alt: modifiers.alt,
        command: modifiers.platform,
        left_button: pressed_button == Some(MouseButton::Left),
        middle_button: pressed_button == Some(MouseButton::Middle),
        right_button: pressed_button == Some(MouseButton::Right),
        is_repeat,
    }
}

fn map_cursor_style(kind: CursorKind) -> CursorStyle {
    match kind {
        CursorKind::Default | CursorKind::Wait => CursorStyle::Arrow,
        CursorKind::Pointer => CursorStyle::PointingHand,
        CursorKind::Text => CursorStyle::IBeam,
        CursorKind::Crosshair => CursorStyle::Crosshair,
        CursorKind::Move | CursorKind::Grab => CursorStyle::OpenHand,
        CursorKind::Grabbing => CursorStyle::ClosedHand,
        CursorKind::NotAllowed => CursorStyle::OperationNotAllowed,
        CursorKind::ResizeEW => CursorStyle::ResizeLeftRight,
        CursorKind::ResizeNS => CursorStyle::ResizeUpDown,
        CursorKind::ResizeNESW => CursorStyle::ResizeUpLeftDownRight,
        CursorKind::ResizeNWSE => CursorStyle::ResizeUpRightDownLeft,
        CursorKind::ResizeCol => CursorStyle::ResizeColumn,
        CursorKind::ResizeRow => CursorStyle::ResizeRow,
        CursorKind::VerticalText => CursorStyle::IBeamCursorForVerticalLayout,
        CursorKind::ContextMenu => CursorStyle::ContextualMenu,
        CursorKind::Alias => CursorStyle::DragLink,
        CursorKind::Copy => CursorStyle::DragCopy,
    }
}

/// Returns `http(s)://host[:port]` for HTTP/HTTPS URLs, matching Conn's `pageOrigin`.
fn page_origin(raw: &str) -> Option<String> {
    let parsed = url::Url::parse(raw.trim()).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    Some(parsed.origin().ascii_serialization())
}

/// The overlay's `list` reply: the annotations of `origin`'s pages. An annotation in progress
/// carries `connClaimedBy`, the title of the thread working on it, for its pin.
fn overlay_annotation_list(
    records: &[AnnotationRecord],
    claimers: &conn_state::ClaimerTitles,
    origin: &str,
) -> serde_json::Value {
    let records = records
        .iter()
        .filter(|record| annotation_belongs_to_origin(record, origin))
        .filter_map(|record| {
            let mut value = serde_json::to_value(record).ok()?;
            let claimer = conn_state::annotation_claimer(record, claimers);
            if let (Some(claimer), Some(fields)) = (claimer, value.as_object_mut()) {
                fields.insert(
                    "connClaimedBy".to_owned(),
                    serde_json::Value::String(claimer),
                );
            }
            Some(value)
        })
        .collect();
    serde_json::Value::Array(records)
}

/// Only browser annotations belonging to `origin` are visible inside that site's overlay.
fn annotation_belongs_to_origin(record: &AnnotationRecord, origin: &str) -> bool {
    if record.source == Some(conn_state::AnnotationRecordSource::Device) {
        return false;
    }
    record
        .url
        .as_deref()
        .and_then(page_origin)
        .is_some_and(|rec_origin| rec_origin == origin)
}

/// Whether the page-state count `current` differs from `seen`, which then records it.
fn page_state_advanced(current: Option<u64>, seen: &mut Option<u64>) -> bool {
    if current == *seen {
        return false;
    }
    *seen = current;
    true
}

/// Whole-pixel wheel deltas for CEF and whether a trackpad's precise deltas produced them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WheelDeltas {
    dx: i32,
    dy: i32,
    precise: bool,
}

/// Turns a scroll event into whole-pixel deltas, carrying a trackpad's fractions in `wheel`.
/// `None` when nothing whole is left to send.
fn wheel_deltas(
    wheel: &mut conn_web::WheelAccumulator,
    event: &ScrollEvent,
    now: std::time::Instant,
) -> Option<WheelDeltas> {
    let deltas = match event.delta {
        ScrollDelta::Pixels(p) => {
            let phase = match event.touch_phase {
                TouchPhase::Started => conn_web::WheelPhase::Began,
                TouchPhase::Moved => conn_web::WheelPhase::Changed,
                TouchPhase::Ended | TouchPhase::Cancelled => conn_web::WheelPhase::Ended,
            };
            let (dx, dy) = wheel.accumulate(f32::from(p.x), f32::from(p.y), phase, now);
            WheelDeltas {
                dx,
                dy,
                precise: true,
            }
        }
        ScrollDelta::Lines(l) => {
            // A mouse wheel's notches are whole lines; a trackpad fraction must not ride on them.
            wheel.reset();
            WheelDeltas {
                dx: (l.x * SCROLL_LINE_PX).round() as i32,
                dy: (l.y * SCROLL_LINE_PX).round() as i32,
                precise: false,
            }
        }
    };
    (deltas.dx != 0 || deltas.dy != 0).then_some(deltas)
}

/// A capture of a drawn frame: GPUI keeps the pixels CEF painted, in the same BGRA layout.
fn snapshot_of_image(generation: u64, image: &RenderImage) -> Option<conn_web::FrameSnapshot> {
    let size = image.size(0);
    let width = u32::try_from(size.width.0).ok()?;
    let height = u32::try_from(size.height.0).ok()?;
    let bgra = image.as_bytes(0)?.to_vec();
    (width > 0 && height > 0 && bgra.len() == width as usize * height as usize * 4).then_some(
        conn_web::FrameSnapshot {
            generation,
            width,
            height,
            bgra,
        },
    )
}

/// Crops a region around `(x, y, w, h)` (CSS viewport points) out of CEF's BGRA frame
/// snapshot and encodes it as a `data:image/png;base64,...` string for `@t3tools/annotation-overlay`.
fn encode_bgra_crop_png_data_url(
    frame: &conn_web::FrameSnapshot,
    scale: f32,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    pad: f64,
) -> Option<String> {
    use image::ImageEncoder as _;

    if frame.width == 0 || frame.height == 0 {
        return None;
    }
    let s = f64::from(scale.max(1.0));
    let x0 = (((x - pad).max(0.0) * s).floor() as u32).min(frame.width.saturating_sub(1));
    let y0 = (((y - pad).max(0.0) * s).floor() as u32).min(frame.height.saturating_sub(1));
    let x1 = (((x + w + pad) * s).ceil() as u32).clamp(x0 + 1, frame.width);
    let y1 = (((y + h + pad) * s).ceil() as u32).clamp(y0 + 1, frame.height);
    let crop_w = x1.saturating_sub(x0);
    let crop_h = y1.saturating_sub(y0);
    if crop_w == 0 || crop_h == 0 {
        return None;
    }

    let mut rgba = Vec::with_capacity((crop_w as usize) * (crop_h as usize) * 4);
    let stride = (frame.width as usize) * 4;
    for row in y0..y1 {
        let row_start = (row as usize) * stride + (x0 as usize) * 4;
        let row_end = row_start + (crop_w as usize) * 4;
        let slice = frame.bgra.get(row_start..row_end)?;
        for px in slice.as_chunks::<4>().0 {
            // Convert BGRA -> RGBA.
            rgba.extend_from_slice(&[px[2], px[1], px[0], px[3]]);
        }
    }

    let mut png_bytes = Vec::new();
    let encoder = image::codecs::png::PngEncoder::new(&mut png_bytes);
    encoder
        .write_image(&rgba, crop_w, crop_h, image::ExtendedColorType::Rgba8)
        .ok()?;
    Some(format!(
        "data:image/png;base64,{}",
        encode_base64(&png_bytes)
    ))
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = chunk.get(1).copied().map_or(0, u32::from);
        let b2 = chunk.get(2).copied().map_or(0, u32::from);
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[cfg(test)]
mod surface_tests {
    use super::*;
    use gpui_kit::{Modifiers as GpuiModifiers, point};
    use std::time::Instant;

    fn pixels(dy: f32, phase: TouchPhase) -> ScrollEvent {
        ScrollEvent {
            delta: ScrollDelta::Pixels(point(px(0.0), px(dy))),
            touch_phase: phase,
            modifiers: GpuiModifiers::default(),
            ..ScrollEvent::default()
        }
    }

    #[test]
    fn trackpad_fractions_reach_the_page() {
        let mut wheel = conn_web::WheelAccumulator::default();
        let start = Instant::now();
        let mut sent = Vec::new();
        for i in 0..8 {
            let at = start + Duration::from_millis(8 * i);
            if let Some(d) = wheel_deltas(&mut wheel, &pixels(0.25, TouchPhase::Moved), at) {
                sent.push(d);
            }
        }
        // Rounding each 0.25 px event sent nothing; together they move the page 2 px.
        assert_eq!(
            sent,
            vec![
                WheelDeltas {
                    dx: 0,
                    dy: 1,
                    precise: true,
                };
                2
            ]
        );
    }

    #[test]
    fn a_gesture_end_drops_the_fraction() {
        let mut wheel = conn_web::WheelAccumulator::default();
        let start = Instant::now();
        let first = wheel_deltas(&mut wheel, &pixels(0.75, TouchPhase::Started), start);
        assert_eq!(first, None);
        let ended = wheel_deltas(
            &mut wheel,
            &pixels(0.0, TouchPhase::Ended),
            start + Duration::from_millis(8),
        );
        assert_eq!(ended, None);
        let next = wheel_deltas(
            &mut wheel,
            &pixels(0.5, TouchPhase::Moved),
            start + Duration::from_millis(16),
        );
        assert_eq!(
            next, None,
            "0.75 px from the ended gesture must not carry over"
        );
    }

    #[test]
    fn mouse_wheel_lines_are_whole_and_not_precise() {
        let mut wheel = conn_web::WheelAccumulator::default();
        let event = ScrollEvent {
            delta: ScrollDelta::Lines(point(0.0, -1.0)),
            ..ScrollEvent::default()
        };
        assert_eq!(
            wheel_deltas(&mut wheel, &event, Instant::now()),
            Some(WheelDeltas {
                dx: 0,
                dy: -SCROLL_LINE_PX as i32,
                precise: false,
            })
        );
    }

    #[test]
    fn only_a_page_state_change_reports_the_title() {
        let mut seen = None;
        assert!(
            !page_state_advanced(None, &mut seen),
            "no view, nothing to report"
        );
        assert!(
            page_state_advanced(Some(0), &mut seen),
            "a new view reports once"
        );
        // Frames wake the panel without changing the count: no title, address or history work.
        for _ in 0..100 {
            assert!(!page_state_advanced(Some(0), &mut seen));
        }
        assert!(
            page_state_advanced(Some(1), &mut seen),
            "a title change reports"
        );
        assert!(!page_state_advanced(Some(1), &mut seen));
    }

    #[test]
    fn a_drawn_frame_still_serves_captures() {
        let (width, height) = (3_u32, 2_u32);
        let bgra: Vec<u8> = (0..width * height * 4).map(|b| b as u8).collect();
        let buffer = image::RgbaImage::from_raw(width, height, bgra.clone()).expect("buffer");
        let image = RenderImage::new(vec![image::Frame::new(buffer)]);
        let snapshot = snapshot_of_image(7, &image).expect("snapshot");
        assert_eq!(snapshot.generation, 7);
        assert_eq!((snapshot.width, snapshot.height), (width, height));
        assert_eq!(
            snapshot.bgra, bgra,
            "the capture is the drawn BGRA, byte for byte"
        );
    }

    #[test]
    fn overlay_bridge_message_deserializes_legacy_and_web_toolbar_wire_tags() {
        for tag in ["laravelToolbar", "webToolbar"] {
            let raw = serde_json::json!({
                "type": tag,
                "kind": "page",
                "data": { "requestId": "req-1" },
                "url": "https://app.test/"
            })
            .to_string();
            let parsed: OverlayBridgeMessage =
                serde_json::from_str(&raw).expect("toolbar bridge message must deserialize");
            match parsed {
                OverlayBridgeMessage::WebToolbar { kind, data, url } => {
                    assert_eq!(kind, "page");
                    assert_eq!(data["requestId"], "req-1");
                    assert_eq!(url, "https://app.test/");
                }
                _ => panic!("expected WebToolbar variant for tag {tag}"),
            }
        }

        for tag in ["laravelToolbarDetails", "webToolbarDetails"] {
            let raw = serde_json::json!({
                "type": tag,
                "id": "req-42",
                "raw": { "queries": [] }
            })
            .to_string();
            let parsed: OverlayBridgeMessage =
                serde_json::from_str(&raw).expect("toolbar details message must deserialize");
            match parsed {
                OverlayBridgeMessage::WebToolbarDetails { id, raw } => {
                    assert_eq!(id, "req-42");
                    assert!(raw["queries"].is_array());
                }
                _ => panic!("expected WebToolbarDetails variant for tag {tag}"),
            }
        }
    }
}

#[cfg(test)]
mod overlay_list_tests {
    use super::*;

    fn record(id: &str, url: &str, status: &str, thread: Option<&str>) -> AnnotationRecord {
        let mut record = serde_json::json!({
            "id": id, "comment": "Fix it", "source": "browser", "url": url,
            "projectId": "p", "number": 1, "revision": 1, "status": status,
            "hasScreenshot": false, "createdAt": "2026-12-11T12:00:00Z",
        });
        if let Some(thread) = thread {
            record["claimedByThreadId"] = serde_json::json!(thread);
        }
        serde_json::from_value(record).expect("a record")
    }

    #[test]
    fn the_overlay_list_names_the_claiming_thread_of_its_origins_pins() {
        let records = [
            record(
                "held",
                "http://localhost:3000/a",
                "in_progress",
                Some("t-1"),
            ),
            record(
                "lost",
                "http://localhost:3000/b",
                "in_progress",
                Some("t-gone"),
            ),
            record("wait", "http://localhost:3000/c", "todo", None),
            record("other", "https://example.com/", "in_progress", Some("t-1")),
        ];
        let titles = conn_state::ClaimerTitles::from([("t-1".to_owned(), "Fix it".to_owned())]);
        let list = overlay_annotation_list(&records, &titles, "http://localhost:3000");
        let pins: Vec<_> = list
            .as_array()
            .expect("a list")
            .iter()
            .map(|pin| {
                (
                    pin["id"].as_str().expect("an id"),
                    pin.get("connClaimedBy").and_then(serde_json::Value::as_str),
                )
            })
            .collect();
        assert_eq!(
            pins,
            [
                ("held", Some("Fix it")),
                ("lost", Some(conn_state::UNKNOWN_CLAIMER)),
                ("wait", None),
            ],
            "the origin's pins only; one in progress names its claimer"
        );
        assert_eq!(
            list[0]["claimedByThreadId"], "t-1",
            "the record keeps its fields"
        );
    }
}
