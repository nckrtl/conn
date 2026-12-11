//! The isolated CEF surface behind every embedded document and video.
//!
//! It reuses the app's CEF runtime and offscreen frame/input path, and deliberately nothing else
//! of the browser panel: no overlay, annotation, vault, Laravel toolbar, DevTools or context menu,
//! and no way to navigate away from the host page it was made with.
//!
//! The host page is served from a bounded loopback server ([`LocalPage`]), not a `data:` URL:
//! Chromium treats a page with no network address as public and, with its local-network
//! protections on, blocks it from loading a loopback or LAN `conn-server`. A loopback page may
//! load any address, so the protections stay on and the guest keeps its sandbox and CSP.
//!
//! The only channel from the page to the app is the console, and only lines that start with a
//! per-surface random prefix reach the owner. A guest inside the host page cannot read the prefix
//! (the host page's script holds it, and a sandboxed guest cannot reach the host page), so it
//! cannot forge those lines. The owner treats every line as untrusted data. The prefix never
//! leaves this process and the surface logs nothing about page contents or URLs.

use std::cell::{Cell, RefCell};
use std::fmt;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use conn_theme::Tokens;
use conn_web::{BrowserView, Rect as WebRect, WebRuntime, WebRuntimeState};
use gpui_kit::prelude::*;
use gpui_kit::{
    Context, Corners, CursorStyle, EventEmitter, FocusHandle, IntoElement, KeyDownEvent,
    KeyUpEvent, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, Point, Render,
    RenderImage, ScrollDelta, ScrollEvent, SharedString, Styled, Task, TouchPhase, Window, canvas,
    div, px,
};
use serde_json::Value;

use crate::annotator_surfaces::{self, SurfaceHitTester};
use crate::input::{map_cursor_style, map_modifiers, map_mouse_button};
use crate::local_page::{LocalPage, random_hex};
use crate::runtime_warmup;
use conn_ui::a11y::ConnA11yExt as _;
use conn_ui::theme::hsla;

/// Maximum serialized guest-message byte length accepted across the isolated surface bridge.
pub const MAX_MESSAGE_BYTES: usize = 256 * 1024;

const SCROLL_LINE_PX: f32 = 40.0;
const UI_TEXT_PX: f32 = 13.0;
const UI_LINE_HEIGHT_PX: f32 = 20.0;
/// The most events waiting for the main thread; a flooding page loses the rest.
const EVENT_QUEUE: usize = 256;
/// A console line this long can only be abuse (the host page caps messages below it).
const MAX_CONSOLE_BYTES: usize = MAX_MESSAGE_BYTES + 1024;

/// Where the shared Chromium runtime is, as far as this surface can tell.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum SurfacePhase {
    Idle,
    Downloading(u8),
    Starting,
    Running,
    Failed(String),
    /// The loopback server for the host page could not start.
    PageUnavailable,
}

/// A signed URL: a secret, so it never prints.
pub struct SecretUrl(pub String);

impl fmt::Debug for SecretUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretUrl(..)")
    }
}

/// What the page tells the owner.
#[derive(Debug)]
pub enum SurfaceEvent {
    /// The host page finished loading; its script is ready for [`IsolatedSurface::run_js`].
    /// `url` is the main frame's final URL, after redirects.
    PageLoaded { url: String },
    /// The main frame's address changed, a same-document `pushState` included. Sent only by
    /// surfaces held to one origin (web panels).
    AddressChanged { url: String },
    /// One JSON line the host page wrote with the surface prefix. Untrusted.
    Message(Value),
    /// The reader pressed a mouse button or key in the surface. Owners use it to allow
    /// actions that need a recent user gesture, such as opening a link.
    UserInput,
    /// A surface held to one origin asked to show a link in a browser tab: a user's click off
    /// that origin, or a new-tab link.
    OpenTab(conn_web::NewTabRequest),
}

type DocumentStartHook = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

pub struct IsolatedSurface {
    tokens: Tokens,
    ax_id: SharedString,
    ax_label: SharedString,
    panel_clip: Option<conn_ui::chrome::CardClip>,
    prefix: Rc<RefCell<String>>,
    /// The loopback URL of the host page. Its path is a random token, so it stays out of logs;
    /// the page holds no signed URL.
    page_url: String,
    /// Serves the host page; dropping it stops the server.
    _page_server: Option<LocalPage>,
    focus_handle: FocusHandle,
    #[cfg(any(test, feature = "test-support"))]
    last_release: Option<Point<Pixels>>,
    #[cfg(any(test, feature = "test-support"))]
    last_move: Option<(Point<Pixels>, bool)>,
    #[cfg(any(test, feature = "test-support"))]
    sent_pointer: Vec<(&'static str, i32, i32)>,
    view: Rc<RefCell<Option<BrowserView>>>,
    /// Optional Annotator surface identity `(id, label)` published while this surface is visible.
    annotator_surface: Option<(String, String)>,
    /// Cached CDP hit-tester for the live `BrowserView`.
    hit_tester: Rc<RefCell<Option<Arc<dyn SurfaceHitTester>>>>,
    rendered_frame: Option<(u64, Arc<RenderImage>)>,
    /// Sub-pixel trackpad scroll carried between wheel events.
    wheel: conn_web::WheelAccumulator,
    pinch_wheel: Option<conn_web::WheelAccumulator>,
    last_bounds: Rc<Cell<Option<WebRect>>>,
    last_scale: Rc<Cell<f32>>,
    applied_size: Rc<Cell<Option<(i32, i32, u32)>>>,
    applied_hidden: Rc<Cell<Option<bool>>>,
    creating_view: Rc<Cell<bool>>,
    visible: Rc<Cell<bool>>,
    /// Make the page even while hidden, so an agent can drive it.
    view_while_hidden: Rc<Cell<bool>>,
    /// The only origin the page's main frame may load (a web panel's); `None` leaves it open.
    navigation_origin: Rc<RefCell<Option<String>>>,
    /// Optional document-start script hook (used by web panels for the WebMCP bootstrap).
    document_start_script: Rc<RefCell<Option<DocumentStartHook>>>,
    phase: SurfacePhase,
    polling_runtime: bool,
    wake_task: Option<Task<()>>,
    event_task: Option<Task<()>>,
}

impl fmt::Debug for IsolatedSurface {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IsolatedSurface")
            .field("ax_id", &self.ax_id)
            .field("phase", &self.phase)
            .finish_non_exhaustive()
    }
}

impl Drop for IsolatedSurface {
    fn drop(&mut self) {
        self.hit_tester.borrow_mut().take();
        if let Some((surface_id, _)) = &self.annotator_surface {
            annotator_surfaces::remove(surface_id);
        }
    }
}

impl EventEmitter<SurfaceEvent> for IsolatedSurface {}

fn runtime_phase(state: &WebRuntimeState) -> SurfacePhase {
    match state {
        WebRuntimeState::Running => SurfacePhase::Running,
        WebRuntimeState::Downloading { progress_percent } => {
            SurfacePhase::Downloading(*progress_percent)
        }
        WebRuntimeState::Failed(why) => SurfacePhase::Failed(why.clone()),
        WebRuntimeState::Starting | WebRuntimeState::NotInstalled => SurfacePhase::Starting,
    }
}

fn initial_phase() -> SurfacePhase {
    match WebRuntime::global().state() {
        WebRuntimeState::Running => SurfacePhase::Running,
        WebRuntimeState::Starting => SurfacePhase::Starting,
        WebRuntimeState::Downloading { progress_percent } => {
            SurfacePhase::Downloading(progress_percent)
        }
        WebRuntimeState::Failed(why) => SurfacePhase::Failed(why),
        WebRuntimeState::NotInstalled => SurfacePhase::Idle,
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

impl IsolatedSurface {
    /// Deliver macOS magnification to a canvas page as precise Ctrl-wheel input.
    pub fn with_pinch_zoom(mut self) -> Self {
        self.pinch_wheel = Some(conn_web::WheelAccumulator::default());
        self
    }

    /// `page` builds the host page's HTML from the surface prefix, which the page's script must
    /// put in front of every line it writes to the console for the owner.
    pub fn new(
        page: impl FnOnce(&str) -> String,
        ax_id: impl Into<SharedString>,
        ax_label: impl Into<SharedString>,
        tokens: Tokens,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        // The console prefix and the page's path are capabilities from the OS random source. If
        // it fails the surface stays unavailable; nothing weaker takes its place.
        let served = random_hex().and_then(|secret| {
            let prefix = format!("__CONN_DOC_{secret}__:");
            LocalPage::serve(page(&prefix)).map(|server| (prefix, server))
        });
        let (prefix, page_server, page_url, phase) = match served {
            Ok((prefix, server)) => {
                let url = server.url();
                (prefix, Some(server), url, initial_phase())
            }
            Err(_) => (
                String::new(),
                None,
                String::new(),
                SurfacePhase::PageUnavailable,
            ),
        };
        let mut surface = Self {
            tokens,
            ax_id: ax_id.into(),
            ax_label: ax_label.into(),
            panel_clip: None,
            prefix: Rc::new(RefCell::new(prefix)),
            page_url,
            _page_server: page_server,
            focus_handle: cx.focus_handle(),
            #[cfg(any(test, feature = "test-support"))]
            last_release: None,
            #[cfg(any(test, feature = "test-support"))]
            last_move: None,
            #[cfg(any(test, feature = "test-support"))]
            sent_pointer: Vec::new(),
            view: Rc::new(RefCell::new(None)),
            annotator_surface: None,
            hit_tester: Rc::new(RefCell::new(None)),
            rendered_frame: None,
            wheel: conn_web::WheelAccumulator::default(),
            pinch_wheel: None,
            last_bounds: Rc::new(Cell::new(None)),
            last_scale: Rc::new(Cell::new(window.scale_factor().max(1.0))),
            applied_size: Rc::new(Cell::new(None)),
            applied_hidden: Rc::new(Cell::new(None)),
            creating_view: Rc::new(Cell::new(false)),
            visible: Rc::new(Cell::new(true)),
            view_while_hidden: Rc::new(Cell::new(false)),
            navigation_origin: Rc::new(RefCell::new(None)),
            document_start_script: Rc::new(RefCell::new(None)),
            phase,
            polling_runtime: false,
            wake_task: None,
            event_task: None,
        };
        // Only a newer frame frees the one before, so a surface that goes (its row scrolled out
        // or its card unmounted) frees its last frame from the window atlas here.
        cx.on_release(|this: &mut Self, cx| {
            this.hit_tester.borrow_mut().take();
            if let Some((surface_id, _)) = &this.annotator_surface {
                annotator_surfaces::remove(surface_id);
            }
            if let Some((_, image)) = this.rendered_frame.take() {
                cx.defer(move |cx| cx.drop_image(image, None));
            }
        })
        .detach();
        surface.start_runtime(cx);
        surface
    }

    /// Loads a web panel’s URL directly and clips its frames to the enclosing shell card.
    pub fn new_url(
        page_url: String,
        ax_id: impl Into<SharedString>,
        ax_label: impl Into<SharedString>,
        card_clip: conn_ui::chrome::CardClip,
        tokens: Tokens,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let phase = if page_url.is_empty() {
            SurfacePhase::PageUnavailable
        } else {
            initial_phase()
        };
        let mut surface = Self {
            tokens,
            ax_id: ax_id.into(),
            ax_label: ax_label.into(),
            panel_clip: Some(card_clip),
            prefix: Rc::new(RefCell::new(String::new())),
            page_url,
            _page_server: None,
            focus_handle: cx.focus_handle(),
            #[cfg(any(test, feature = "test-support"))]
            last_release: None,
            #[cfg(any(test, feature = "test-support"))]
            last_move: None,
            #[cfg(any(test, feature = "test-support"))]
            sent_pointer: Vec::new(),
            view: Rc::new(RefCell::new(None)),
            annotator_surface: None,
            hit_tester: Rc::new(RefCell::new(None)),
            rendered_frame: None,
            wheel: conn_web::WheelAccumulator::default(),
            pinch_wheel: None,
            last_bounds: Rc::new(Cell::new(None)),
            last_scale: Rc::new(Cell::new(window.scale_factor().max(1.0))),
            applied_size: Rc::new(Cell::new(None)),
            applied_hidden: Rc::new(Cell::new(None)),
            creating_view: Rc::new(Cell::new(false)),
            visible: Rc::new(Cell::new(true)),
            view_while_hidden: Rc::new(Cell::new(false)),
            navigation_origin: Rc::new(RefCell::new(None)),
            document_start_script: Rc::new(RefCell::new(None)),
            phase,
            polling_runtime: false,
            wake_task: None,
            event_task: None,
        };
        cx.on_release(|this: &mut Self, cx| {
            this.hit_tester.borrow_mut().take();
            if let Some((surface_id, _)) = &this.annotator_surface {
                annotator_surfaces::remove(surface_id);
            }
            if let Some((_, image)) = this.rendered_frame.take() {
                cx.defer(move |cx| cx.drop_image(image, None));
            }
        })
        .detach();
        surface.start_runtime(cx);
        surface
    }

    /// Publishes this surface's live CEF viewport to Annotator under `(id, label)` while visible.
    pub fn set_annotator_surface(&mut self, id: impl Into<String>, label: impl Into<String>) {
        let next_id = id.into();
        if let Some((prev_id, _)) = &self.annotator_surface
            && *prev_id != next_id
        {
            annotator_surfaces::remove(prev_id);
        }
        self.annotator_surface = Some((next_id, label.into()));
    }

    /// Returns a clone of the live CEF CDP handle once the offscreen view has been created.
    #[must_use]
    pub fn cdp(&self) -> Option<conn_web::CdpHandle> {
        self.view.borrow().as_ref().and_then(BrowserView::cdp)
    }

    /// The page's automation channel once the offscreen view exists, for the preview host.
    #[must_use]
    pub fn control(&self) -> Option<conn_web::PageControl> {
        self.view.borrow().as_ref().and_then(BrowserView::control)
    }

    /// Sets the per-surface random console prefix used to receive JSON messages via
    /// [`SurfaceEvent::Message`]. Call before the CEF view is created.
    pub fn set_console_prefix(&mut self, prefix: String) {
        *self.prefix.borrow_mut() = prefix;
    }

    /// Registers a document-start script hook invoked on each main-frame document boot.
    pub fn set_document_start_script(
        &mut self,
        hook: impl Fn(&str) -> Option<String> + Send + Sync + 'static,
    ) {
        let hook: DocumentStartHook = Arc::new(hook);
        if let Some(view) = self.view.borrow().as_ref() {
            let hook_clone = hook.clone();
            view.on_document_start(move |url| hook_clone(url));
        }
        *self.document_start_script.borrow_mut() = Some(hook);
    }

    /// Holds the page's main frame to `origin`: Chromium cancels every navigation and redirect
    /// off it before it commits, and a user's click there becomes [`SurfaceEvent::OpenTab`].
    pub fn set_navigation_origin(&mut self, origin: Option<String>) {
        if let Some(view) = self.view.borrow().as_ref() {
            view.set_navigation_origin(origin.clone());
        }
        *self.navigation_origin.borrow_mut() = origin;
    }

    /// Makes the page while the surface is hidden, at `bounds` until it is laid out, so an
    /// agent can drive it. Chromium starts first if it is not running yet.
    pub fn make_view_while_hidden(&mut self, bounds: WebRect, cx: &mut Context<'_, Self>) {
        self.view_while_hidden.set(true);
        if self.last_bounds.get().is_none() {
            self.last_bounds.set(Some(bounds));
        }
        if self.view.borrow().is_some() {
            return;
        }
        // Hidden surfaces never started Chromium; this is the same start a shown one makes.
        if self.page_url.is_empty() || runtime_warmup::disabled() {
            self.start_runtime(cx);
            return;
        }
        if WebRuntime::global().state() == WebRuntimeState::Running {
            self.phase = SurfacePhase::Running;
            self.maybe_create_view_deferred(cx);
        } else {
            runtime_warmup::begin(cx);
            self.phase = runtime_phase(&WebRuntime::global().state());
            self.poll_runtime_ready(cx);
        }
    }

    /// Returns an error message when this surface cannot load its page (for example, Chromium
    /// failed to start or is disabled in tests).
    #[must_use]
    pub fn unavailable_reason(&self) -> Option<String> {
        match &self.phase {
            SurfacePhase::Failed(why) => Some(why.clone()),
            SurfacePhase::PageUnavailable => Some("Web panel page is unavailable.".to_owned()),
            SurfacePhase::Idle
            | SurfacePhase::Downloading(_)
            | SurfacePhase::Starting
            | SurfacePhase::Running => None,
        }
    }

    pub fn set_tokens(&mut self, tokens: Tokens, cx: &mut Context<'_, Self>) {
        self.tokens = tokens;
        cx.notify();
    }

    /// Hidden surfaces stop painting and mute; showing one starts the runtime if it had not.
    pub fn set_visible(&mut self, visible: bool, cx: &mut Context<'_, Self>) {
        if self.visible.get() == visible {
            return;
        }
        self.visible.set(visible);
        if visible {
            self.start_runtime(cx);
        } else {
            apply_hidden(&self.view, &self.applied_hidden, true);
            if let Some((surface_id, _)) = &self.annotator_surface {
                annotator_surfaces::remove(surface_id);
            }
        }
        cx.notify();
    }

    pub fn has_view(&self) -> bool {
        self.view.borrow().is_some()
    }

    /// Gives the page keyboard focus, as a click in it does. An owner's control that acts on
    /// the page calls it, so the page's own shortcuts work next.
    pub fn focus(&self, window: &mut Window, cx: &mut gpui_kit::App) {
        window.focus(&self.focus_handle, cx);
        if let Some(view) = self.view.borrow().as_ref() {
            view.set_focus(true);
        }
    }

    /// Runs `code` in the host page. The owner builds it from trusted text and JSON only.
    pub fn run_js(&self, code: &str) {
        if let Some(view) = self.view.borrow().as_ref() {
            view.execute_javascript(code);
        }
    }

    /// Loads the host page again, which replaces everything the previous one held.
    pub fn reload_page(&self) {
        if let Some(view) = self.view.borrow().as_ref() {
            view.load_url(&self.page_url);
        }
    }

    fn start_runtime(&mut self, cx: &mut Context<'_, Self>) {
        // Without a page URL there is nothing to load, so Chromium has nothing to start for.
        if self.page_url.is_empty() {
            return;
        }
        if self.view.borrow().is_some() {
            apply_hidden(&self.view, &self.applied_hidden, !self.visible.get());
            return;
        }
        if runtime_warmup::disabled() {
            self.phase = SurfacePhase::Failed("Chromium is turned off in this run".into());
            cx.notify();
            return;
        }
        if WebRuntime::global().state() == WebRuntimeState::Running {
            self.phase = SurfacePhase::Running;
            self.maybe_create_view_deferred(cx);
        } else {
            // The launch warm-up is normally under way; this joins it, or retries after a failure.
            runtime_warmup::begin(cx);
            self.phase = runtime_phase(&WebRuntime::global().state());
            self.poll_runtime_ready(cx);
        }
        cx.notify();
    }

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
                    (WebRuntimeState::Running, _) => Some(SurfacePhase::Running),
                    (_, Some(why)) => Some(SurfacePhase::Failed(why)),
                    (WebRuntimeState::Failed(why), None) if !runtime_warmup::active() => {
                        Some(SurfacePhase::Failed(why.clone()))
                    }
                    (WebRuntimeState::Starting, None)
                        if starting_since
                            .get_or_insert_with(std::time::Instant::now)
                            .elapsed()
                            > Duration::from_secs(60) =>
                    {
                        Some(SurfacePhase::Failed(
                            "timed out waiting for Chromium to start".into(),
                        ))
                    }
                    _ => None,
                };
                let alive = this.update(cx, |surface, cx| {
                    let phase = finished.clone().unwrap_or_else(|| runtime_phase(&state));
                    let ready = matches!(phase, SurfacePhase::Running);
                    if surface.phase != phase {
                        surface.phase = phase;
                        cx.notify();
                    }
                    if finished.is_some() {
                        surface.polling_runtime = false;
                        if ready {
                            surface.maybe_create_view_deferred(cx);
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
        let page_url = self.page_url.clone();
        let prefix = self.prefix.clone();
        let view_slot = self.view.clone();
        let hit_tester_slot = self.hit_tester.clone();
        let creating_flag = self.creating_view.clone();
        let last_bounds = self.last_bounds.clone();
        let last_scale = self.last_scale.clone();
        let visible = self.visible.clone();
        let view_while_hidden = self.view_while_hidden.clone();
        let applied_hidden = self.applied_hidden.clone();
        let navigation_origin = self.navigation_origin.clone();
        let document_start_script = self.document_start_script.clone();
        let entity = cx.entity().downgrade();

        // Defer BrowserView creation until after GPUI finishes the current frame.
        cx.defer(move |cx| {
            creating_flag.set(false);
            if view_slot.borrow().is_some()
                || entity.upgrade().is_none()
                || !(visible.get() || view_while_hidden.get())
            {
                return;
            }
            let rect = last_bounds.get().unwrap_or(bounds);
            let scale = last_scale.get().max(1.0);
            match BrowserView::create(rect, scale, &page_url) {
                Ok(browser_view) => {
                    // Capacity 1 coalesces frame bursts into one repaint without a busy loop.
                    let (wake_tx, mut wake_rx) = tokio::sync::mpsc::channel::<()>(1);
                    browser_view.on_frame(move || {
                        let _ = wake_tx.try_send(());
                    });

                    let (event_tx, mut event_rx) =
                        tokio::sync::mpsc::channel::<SurfaceEvent>(EVENT_QUEUE);
                    let console_prefix = prefix.borrow().clone();
                    let console_tx = event_tx.clone();
                    browser_view.on_console_message(move |message| {
                        if console_prefix.is_empty() {
                            return false;
                        }
                        let Some(rest) = message.strip_prefix(console_prefix.as_str()) else {
                            return false;
                        };
                        if rest.len() <= MAX_CONSOLE_BYTES
                            && let Ok(value) = serde_json::from_str::<Value>(rest)
                        {
                            let _ = console_tx.try_send(SurfaceEvent::Message(value));
                        }
                        true
                    });
                    // Read now, not when the view was asked for: the owner may set it after.
                    let navigation_origin = navigation_origin.borrow().clone();
                    if navigation_origin.is_some() {
                        let tab_tx = event_tx.clone();
                        browser_view.on_open_tab(move |request| {
                            let _ = tab_tx.try_send(SurfaceEvent::OpenTab(request));
                        });
                        browser_view.set_navigation_origin(navigation_origin);
                        let address_tx = event_tx.clone();
                        browser_view.on_address_change(move |url| {
                            let _ = address_tx.try_send(SurfaceEvent::AddressChanged {
                                url: url.to_owned(),
                            });
                        });
                    }
                    if let Some(hook) = document_start_script.borrow().clone() {
                        browser_view.on_document_start(move |url| hook(url));
                    }
                    browser_view.on_load_end(move |url, _status| {
                        let _ = event_tx.try_send(SurfaceEvent::PageLoaded {
                            url: url.to_owned(),
                        });
                    });

                    let hidden = !visible.get();
                    browser_view.set_hidden(hidden);
                    applied_hidden.set(Some(hidden));
                    *hit_tester_slot.borrow_mut() =
                        browser_view.cdp().map(annotator_surfaces::cdp_hit_tester);
                    *view_slot.borrow_mut() = Some(browser_view);

                    if let Some(surface) = entity.upgrade() {
                        surface.update(cx, |surface, cx| {
                            surface.phase = SurfacePhase::Running;
                            surface.wake_task = Some(cx.spawn(async move |this, cx| {
                                while wake_rx.recv().await.is_some() {
                                    if this.update(cx, |_surface, cx| cx.notify()).is_err() {
                                        break;
                                    }
                                }
                            }));
                            surface.event_task = Some(cx.spawn(async move |this, cx| {
                                while let Some(event) = event_rx.recv().await {
                                    if this.update(cx, |_surface, cx| cx.emit(event)).is_err() {
                                        break;
                                    }
                                }
                            }));
                            cx.notify();
                        });
                    }
                }
                Err(err) => {
                    if let Some(surface) = entity.upgrade() {
                        surface.update(cx, |surface, cx| {
                            surface.phase = SurfacePhase::Failed(err.to_string());
                            cx.notify();
                        });
                    }
                }
            }
        });
    }

    #[cfg(all(
        any(test, feature = "test-support"),
        target_os = "macos",
        feature = "panel-api"
    ))]
    pub fn set_frame_for_test(
        &mut self,
        frame: Option<Arc<RenderImage>>,
        cx: &mut Context<'_, Self>,
    ) {
        self.rendered_frame = frame.map(|image| (1, image));
        cx.notify();
    }

    /// Pulls a new BGRA frame from CEF only when its generation advances.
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
            view.frame_if_newer(last_gen)
        };
        let Some(snapshot) = snapshot else {
            return;
        };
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

fn wheel_phase(phase: TouchPhase) -> conn_web::WheelPhase {
    match phase {
        TouchPhase::Started => conn_web::WheelPhase::Began,
        TouchPhase::Moved => conn_web::WheelPhase::Changed,
        TouchPhase::Ended | TouchPhase::Cancelled => conn_web::WheelPhase::Ended,
    }
}

impl crate::web_pointer::WebPointer for IsolatedSurface {
    fn handle_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        window.focus(&self.focus_handle, cx);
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
        cx.emit(SurfaceEvent::UserInput);
    }

    fn handle_mouse_up(&mut self, event: &MouseUpEvent) {
        let Some((x, y)) = self.local_coords(event.position) else {
            return;
        };
        let Some(button) = map_mouse_button(event.button) else {
            return;
        };
        self.note_sent("up", x, y);
        #[cfg(any(test, feature = "test-support"))]
        {
            self.last_release = Some(event.position);
        }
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
        #[cfg(any(test, feature = "test-support"))]
        {
            self.last_move = Some((event.position, leave));
        }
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
        // A trackpad's fractions carry to the next event instead of rounding away.
        let (dx, dy, precise) = match event.delta {
            ScrollDelta::Pixels(p) => {
                let phase = wheel_phase(event.touch_phase);
                let now = std::time::Instant::now();
                let (dx, dy) = self
                    .wheel
                    .accumulate(f32::from(p.x), f32::from(p.y), phase, now);
                (dx, dy, true)
            }
            ScrollDelta::Lines(l) => {
                self.wheel.reset();
                (
                    (l.x * SCROLL_LINE_PX).round() as i32,
                    (l.y * SCROLL_LINE_PX).round() as i32,
                    false,
                )
            }
        };
        if dx == 0 && dy == 0 {
            return;
        }
        if let Some(view) = self.view.borrow().as_ref() {
            let modifiers = map_modifiers(event.modifiers, None, false);
            if precise {
                view.send_precise_mouse_wheel(x, y, dx, dy, modifiers);
            } else {
                view.send_mouse_wheel(x, y, dx, dy, modifiers);
            }
        }
    }
}

impl IsolatedSurface {
    fn handle_pinch(&mut self, event: &gpui_kit::PinchEvent) {
        let Some((x, y)) = self.local_coords(event.position) else {
            return;
        };
        let Some(wheel) = &mut self.pinch_wheel else {
            return;
        };
        // CEF wheel Y points up. The canvas maps DOM deltaY back to scale with exp(-dy / 100).
        let pixels = 100.0 * event.delta.ln_1p();
        let (_, dy) = wheel.accumulate(
            0.0,
            pixels,
            wheel_phase(event.phase),
            std::time::Instant::now(),
        );
        if dy != 0
            && let Some(view) = self.view.borrow().as_ref()
        {
            let mut modifiers = map_modifiers(event.modifiers, None, false);
            modifiers.control = true;
            view.send_precise_mouse_wheel(x, y, 0, dy, modifiers);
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
        cx.emit(SurfaceEvent::UserInput);
        let guard = self.view.borrow();
        let Some(view) = guard.as_ref() else {
            return;
        };
        let ks = &event.keystroke;

        // Standard macOS Cmd+edit shortcuts go straight to the focused frame.
        if let Some(command) = crate::web_keyboard::standard_edit_command(ks) {
            view.execute_edit_command(command);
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
}

impl Render for IsolatedSurface {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        self.last_scale.set(window.scale_factor().max(1.0));
        if self.visible.get() {
            self.refresh_frame(cx);
        }

        let has_view = self.view.borrow().is_some();
        let cursor_style = self
            .view
            .borrow()
            .as_ref()
            .map_or(CursorStyle::Arrow, |view| map_cursor_style(view.cursor()));
        let current_image = self.rendered_frame.as_ref().map(|(_, image)| image.clone());
        let status_message = match &self.phase {
            SurfacePhase::Downloading(percent) => Some(format!("Downloading Chromium… {percent}%")),
            SurfacePhase::Starting | SurfacePhase::Idle => Some("Starting Chromium…".to_owned()),
            SurfacePhase::Failed(why) => Some(format!("Chromium failed: {why}")),
            SurfacePhase::PageUnavailable => Some("Couldn't start the local page.".to_owned()),
            SurfacePhase::Running => None,
        }
        .filter(|_| !has_view);

        let view_for_prepaint = self.view.clone();
        let hit_tester_for_prepaint = self.hit_tester.clone();
        let annotator_surface = self.annotator_surface.clone();
        let last_bounds = self.last_bounds.clone();
        let last_scale = self.last_scale.clone();
        let should_create = matches!(self.phase, SurfacePhase::Running) && !has_view;
        let entity = cx.entity().downgrade();
        let visible = self.visible.clone();
        let applied_size = self.applied_size.clone();
        let applied_hidden = self.applied_hidden.clone();
        let panel_clip = self.panel_clip.clone();

        let pointer_target = cx.entity().downgrade();
        let pinch_target = self.pinch_wheel.is_some().then(|| pointer_target.clone());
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
                    }
                    apply_hidden(
                        &view_for_prepaint,
                        &applied_hidden,
                        !(usable && visible.get()),
                    );
                } else if should_create && let Some(surface) = entity.upgrade() {
                    surface.update(cx, |surface, cx| surface.maybe_create_view_deferred(cx));
                }

                if let Some((surface_id, surface_label)) = annotator_surface.as_ref() {
                    if usable && visible.get() {
                        if let Some(tester) = hit_tester_for_prepaint.borrow().as_ref()
                            && let Some((window_id, global_frame)) =
                                annotator_surfaces::window_surface_frame(window, bounds)
                        {
                            annotator_surfaces::upsert(
                                surface_id,
                                Some(surface_label.as_str()),
                                window_id,
                                global_frame,
                                tester,
                            );
                        }
                    } else {
                        annotator_surfaces::remove(surface_id);
                    }
                }
                window.insert_hitbox(bounds, gpui_kit::HitboxBehavior::Normal)
            },
            move |bounds, hitbox, window, cx| {
                let corners = panel_clip.as_ref().map_or_else(
                    || Corners::all(px(conn_ui::chrome::CARD_BODY_RADIUS_PX)),
                    |clip| clip.frame_corners(bounds),
                );
                if let Some(target) = pinch_target {
                    let id = hitbox.id;
                    // GPUI's on_pinch tests hover, which is suppressed after a key press.
                    // Hit-test like wheel input so a pinch immediately after Cmd+0 still arrives.
                    window.on_mouse_event(
                        move |event: &gpui_kit::PinchEvent, phase, window, cx| {
                            if phase.bubble()
                                && id.should_handle_scroll(window)
                                && crate::web_pointer::contains(bounds, corners, event.position)
                            {
                                let _ = target.update(cx, |surface, _| surface.handle_pinch(event));
                                cx.stop_propagation();
                            }
                        },
                    );
                }
                crate::web_pointer::listen(
                    pointer_target,
                    hitbox,
                    corners,
                    cursor_style,
                    window,
                    cx,
                );
                if let Some(image) = current_image.as_ref() {
                    let _ = window.paint_image(bounds, bounds, corners, image.clone(), 0, false);
                }
            },
        )
        .size_full();

        let mut container = div()
            .id(self.ax_id.clone())
            .a11y(
                gpui_kit::Role::Document,
                self.ax_id.clone(),
                self.ax_label.clone(),
            )
            .relative()
            .size_full()
            .overflow_hidden()
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                this.handle_key_down(event, window, cx);
            }))
            .on_key_up(cx.listener(|this, event: &KeyUpEvent, window, cx| {
                this.handle_key_up(event, window, cx);
            }))
            .child(page_canvas);

        if let Some(message) = status_message {
            container = container.child(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(px(UI_TEXT_PX))
                    .line_height(px(UI_LINE_HEIGHT_PX))
                    .text_color(hsla(self.tokens.muted_foreground))
                    .child(message),
            );
        }
        container
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use crate::shots;
    use conn_ui::chrome::{CardClip, CardJoin};
    use gpui_kit::test::{TestEventExt as _, TestWindowExt as _};
    use gpui_kit::{Bounds, MouseButton, point};

    #[test]
    fn canvas_pinch_still_reaches_the_surface_after_a_keyboard_shortcut() {
        use gpui_kit::{InputEvent as _, PinchEvent};
        let mut ctx = shots::context();
        let tokens = shots::tokens_for("dark-ocean");
        let (window, _) = shots::open(&mut ctx, &tokens.clone(), (480.0, 320.0), move |w, cx| {
            IsolatedSurface::new_url(
                String::new(),
                "test.page",
                "Page",
                CardClip::default(),
                tokens,
                w,
                cx,
            )
            .with_pinch_zoom()
        });
        ctx.update_window(window, |_, w, cx| {
            let at = point(px(120.0), px(100.0));
            w.pointer_down(at, MouseButton::Left, cx);
            w.pointer_up(at, MouseButton::Left, cx);
            w.press("cmd-0", cx);
            assert!(
                w.last_input_was_keyboard(),
                "shortcut sets keyboard modality"
            );
            let pinch = PinchEvent {
                position: at,
                delta: 0.1,
                ..Default::default()
            };
            assert!(
                !w.dispatch_event(pinch.to_platform_input(), cx).propagate,
                "the canvas must handle pinch without requiring a mouse move"
            );
        })
        .unwrap();
    }

    #[test]
    fn clipped_corner_rejects_input_and_focus_but_finishes_an_inside_drag() {
        let mut ctx = shots::context();
        let tokens = shots::tokens_for("dark-ocean");
        let (window, surface) =
            shots::open(&mut ctx, &tokens.clone(), (480.0, 320.0), move |w, cx| {
                let clip = CardClip::default();
                clip.set(
                    Bounds::new(Point::default(), w.viewport_size()),
                    CardJoin::default().corners(&Default::default()),
                );
                IsolatedSurface::new_url(String::new(), "test.page", "Page", clip, tokens, w, cx)
            });
        let inputs = Rc::new(Cell::new(0));
        let _subscription = ctx.update(|cx| {
            let inputs = inputs.clone();
            cx.subscribe(&surface, move |_, event: &SurfaceEvent, _| {
                if matches!(event, SurfaceEvent::UserInput) {
                    inputs.set(inputs.get() + 1);
                }
            })
        });
        let outside = point(px(8.0), px(2.0));
        let inside = point(px(8.0), px(7.0));
        let button = MouseButton::Left;
        ctx.update_window(window, |_, w, cx| {
            w.render_frame(cx);
            w.pointer_move(outside, None, cx);
            assert_eq!(surface.read(cx).last_move, None);
            w.pointer_down(outside, button, cx);
            w.pointer_up(outside, button, cx);
            assert!(
                !surface.read(cx).focus_handle.is_focused(w),
                "shell click took web focus"
            );
            assert_eq!(
                surface.read(cx).last_release,
                None,
                "shell click reached the page"
            );
        })
        .unwrap();
        assert_eq!(inputs.get(), 0);
        ctx.update_window(window, |_, w, cx| {
            w.pointer_down(inside, button, cx);
            assert!(surface.read(cx).focus_handle.is_focused(w));
            w.pointer_move(outside, Some(button), cx);
            assert_eq!(surface.read(cx).last_move, Some((outside, false)));
            w.pointer_up(outside, button, cx);
            assert_eq!(surface.read(cx).last_release, Some(outside));
            assert_eq!(surface.read(cx).last_move, Some((outside, true)));
        })
        .unwrap();
        assert_eq!(inputs.get(), 1);
    }
}
