//! Lazy offscreen CEF host for web-based right-panel apps (`apps/gpui/panels/*` and add-ons).
//!
//! Composes [`IsolatedSurface`] to share all offscreen CEF painting, resize/DPI, mouse/scroll,
//! keyboard/clipboard, Annotator DOM hit-testing, and `run_js` machinery without duplicating
//! `BrowserView` wiring. Owns an authenticated [`WebBridge`] loopback server (which also serves
//! offline add-on static assets) and pushes theme tokens + active thread/project context live via
//! `window.__connPanel` without reloading the page.

#[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::fmt;
#[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

#[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
use conn_panel_web_toolbar::{WebToolbar, WebToolbarEvent};
use conn_preview_driver::{Cdp, PagePolicy};
use conn_state::BrowserTabId;
use conn_theme::{Appearance, Rgba, Tokens};
#[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
use gpui_kit::component::v_flex;
use gpui_kit::{
    AppContext as _, Context, Entity, EventEmitter, IntoElement, ParentElement, Render, Styled,
    Subscription, Window, div,
};
use serde::Serialize;
use serde_json::{Map, Value, json};
use tokio::sync::oneshot;

use super::addons::{PanelAddon, PanelAddonTool};
#[cfg(feature = "panel-api")]
use super::web_bridge::CAPABILITY_API_SEND;
use super::web_bridge::{CAPABILITY_ORBIT_GATEWAY, StaticAddonRoot, WebBridge, WebBridgeConfig};
use crate::chat::embedded_document::{IsolatedSurface, SurfaceEvent};
use crate::preview_host::{BrowserHandle, PageFacts};

/// Default timeout for a live `window.__connPanel.handleToolCall(tool, args)` evaluation.
pub(crate) const TOOL_CALL_TIMEOUT: Duration = Duration::from_secs(30);

/// Maximum time to wait for a newly mounted web panel's initial `PageLoaded` before failing a
/// queued `invoke_tool` call.
const PAGE_LOAD_WAIT_TIMEOUT: Duration = Duration::from_secs(12);

/// Maximum time `panel_list_tools(panelId)` waits for an unmounted WebMCP panel to boot and
/// register its live tools.
pub(crate) const WEBMCP_LIST_WAIT_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum number of live WebMCP tools accepted from one web panel document.
const MAX_WEBMCP_TOOLS: usize = 64;

/// Maximum serialized UTF-8 byte size of a single WebMCP tool catalog payload emitted over the
/// console channel.
const MAX_WEBMCP_CATALOG_BYTES: usize = 64 * 1024;

/// Maximum character length of a WebMCP tool name (matches `panel_call_tool` schema).
const MAX_WEBMCP_TOOL_NAME_LEN: usize = 128;

/// Known MCP tool annotation keys accepted from untrusted panel pages.
const ALLOWED_WEBMCP_ANNOTATION_KEYS: &[&str] = &[
    "readOnlyHint",
    "destructiveHint",
    "idempotentHint",
    "openWorldHint",
    "title",
];

/// Configuration for launching a [`WebPanelHost`].
#[derive(Clone, Debug)]
pub(crate) struct WebPanelConfig {
    /// Stable panel identifier (e.g. `"api"` or an add-on's `manifest.id`).
    pub(crate) id: String,
    /// Human-readable surface label for accessibility and Annotator surfaces.
    pub(crate) label: String,
    /// Active profile or loopback URL. When `None`,
    /// `static_root` is served via this host's loopback [`WebBridge`].
    pub(crate) external_url: Option<String>,
    /// Optional local static directory served under `/panels/<id>/...` on [`WebBridge`].
    pub(crate) static_root: Option<StaticAddonRoot>,
    /// Bridge capabilities granted to this web panel (e.g. `["api.send"]`).
    pub(crate) capabilities: Vec<String>,
    /// The saved-requests file, for the trusted API Client only (never from a manifest).
    pub(crate) requests_store: Option<std::path::PathBuf>,
}

impl WebPanelConfig {
    /// Configuration for a discovered `conn-panel.json` add-on or dynamic Orbit panel.
    #[must_use]
    pub(crate) fn for_addon(addon: &PanelAddon) -> Self {
        let static_root = match (&addon.root_dir, &addon.entry_rel_path) {
            (Some(root_dir), Some(entry_rel_path)) => Some(StaticAddonRoot {
                root_dir: root_dir.clone(),
                entry_rel_path: entry_rel_path.clone(),
            }),
            _ => None,
        };
        Self {
            id: addon.manifest.id.clone(),
            label: addon.manifest.name.clone(),
            external_url: addon.external_url(),
            static_root,
            capabilities: addon.bridge_capabilities(),
            requests_store: trusted_requests_store(addon),
        }
    }

    /// Returns the subset of declared bridge capabilities permitted for `base_url`.
    ///
    /// - Loopback URLs may use any declared capability (e.g. `api.send`, `orbit.gateway`).
    /// - Orbit-hosted HTTPS URLs (`https://*.orbit`, `https://*.test`) may ONLY use the strictly
    ///   scoped `orbit.gateway` capability (never arbitrary `api.send`).
    /// - Arbitrary public HTTPS URLs receive zero bridge capabilities.
    /// - `mcp.*` grants hold only for the bundled MCP Client panel ([`Self::grant_allowed`]).
    #[must_use]
    pub(crate) fn effective_capabilities(&self, base_url: &str) -> HashSet<String> {
        if super::addons::is_loopback_url(base_url) {
            return self
                .capabilities
                .iter()
                .filter(|cap| self.grant_allowed(cap))
                .cloned()
                .collect();
        }
        if super::addons::is_orbit_hosted_panel_url(base_url)
            && self
                .capabilities
                .iter()
                .any(|cap| cap == CAPABILITY_ORBIT_GATEWAY)
        {
            let mut caps = HashSet::new();
            caps.insert(CAPABILITY_ORBIT_GATEWAY.to_owned());
            return caps;
        }
        HashSet::new()
    }

    /// A declared capability this panel may hold. `mcp.*` and `conn.*` grants reach local MCP
    /// servers, host RPCs, or desktop shell actions, so only the owning bundled panel served from
    /// its own files inside `Contents/Resources/panels` keeps them; a user or profile copy with
    /// the same id, another add-on, or a panel at a loopback, dev, or remote URL does not.
    fn grant_allowed(&self, capability: &str) -> bool {
        if capability.starts_with("conn.") {
            let served_root = self
                .static_root
                .as_ref()
                .filter(|_| self.external_url.is_none())
                .map(|root| root.root_dir.as_path());
            return super::web_host_bridge::bundled_host_capability_eligible(
                &self.id,
                capability,
                served_root,
                super::addons::bundled_panels_dir().as_deref(),
            );
        }
        if !capability.starts_with("mcp.") {
            return true;
        }
        #[cfg(feature = "panel-mcp")]
        {
            let served_root = self
                .static_root
                .as_ref()
                .filter(|_| self.external_url.is_none())
                .map(|root| root.root_dir.as_path());
            conn_mcp_client::bridge::mcp_capability_eligible(
                &self.id,
                served_root,
                super::addons::bundled_panels_dir().as_deref(),
            )
        }
        #[cfg(not(feature = "panel-mcp"))]
        {
            false
        }
    }

    /// True when this panel needs a local loopback [`WebBridge`] started (either to serve local
    /// static `entry` files, expose declared capabilities to a loopback URL, or expose the
    /// scoped `orbit.gateway` capability to an Orbit-hosted `https://*.orbit` / `https://*.test`
    /// panel).
    #[must_use]
    pub(crate) fn needs_bridge(&self) -> bool {
        match &self.external_url {
            None => self.static_root.is_some() || !self.capabilities.is_empty(),
            Some(external) => !self.effective_capabilities(external).is_empty(),
        }
    }

    /// The exact origin of a remote (non-loopback) panel that may hold bridge credentials.
    /// Credentials reach only documents of this origin; `None` for bundled and loopback panels.
    #[must_use]
    pub(crate) fn remote_bridge_origin(&self) -> Option<String> {
        let external = self.external_url.as_deref()?;
        if super::addons::is_loopback_url(external)
            || self.effective_capabilities(external).is_empty()
        {
            return None;
        }
        super::addons::origin_of_url(external)
    }

    /// The one origin whose documents may receive the bridge credentials: the remote origin, the
    /// configured loopback dev origin (scheme, host and port), or the bridge's own origin for
    /// bundled files. A navigation or redirect anywhere else gets nothing.
    #[must_use]
    pub(crate) fn credential_origin(&self, bridge_url: Option<&str>) -> Option<String> {
        match self.external_url.as_deref() {
            Some(external) if super::addons::is_loopback_url(external) => {
                super::addons::origin_of_url(external)
            }
            Some(_) => self.remote_bridge_origin(),
            None => bridge_url.and_then(super::addons::origin_of_url),
        }
    }

    /// The bridge setup for this panel. A remote panel gets no static root, so its origin
    /// cannot read the add-on directory through the bridge.
    #[must_use]
    pub(crate) fn bridge_config(&self) -> WebBridgeConfig {
        let mut static_roots = HashMap::new();
        let remote = self
            .external_url
            .as_deref()
            .is_some_and(|url| !super::addons::is_loopback_url(url));
        if !remote && let Some(root) = self.static_root.clone() {
            static_roots.insert(self.id.clone(), root);
        }
        let capabilities = match &self.external_url {
            None => self
                .capabilities
                .iter()
                .filter(|cap| self.grant_allowed(cap))
                .cloned()
                .collect(),
            Some(external) => self.effective_capabilities(external),
        };
        // Saved requests never reach a remote origin.
        let requests_store = if remote {
            None
        } else {
            self.requests_store.clone()
        };
        let allowed_origins = self
            .credential_origin(None)
            .filter(|_| !capabilities.is_empty())
            .into_iter()
            .collect();
        WebBridgeConfig {
            orbit_panel: self.id == "orbit",
            static_roots,
            capabilities,
            allowed_origins,
            requests_store,
            requests_origin: self.credential_origin(None),
            #[cfg(feature = "panel-api")]
            api_response_tx: None,
            host_runtime: None,
        }
    }

    /// True when the local [`WebBridge`] URL + bearer token may be exposed to `base_url`.
    #[must_use]
    pub(crate) fn should_attach_bridge_credentials(&self, base_url: &str) -> bool {
        !self.effective_capabilities(base_url).is_empty()
    }

    fn resolved_base_url(&self, bridge_url: Option<&str>) -> String {
        if let Some(external) = &self.external_url {
            return external.clone();
        }
        let (Some(bridge_url), Some(static_root)) = (bridge_url, self.static_root.as_ref()) else {
            return String::new();
        };
        format!(
            "{bridge_url}/panels/{}/{}",
            self.id, static_root.entry_rel_path
        )
    }

    /// Resolves the final navigation URL and whether bridge credentials are authorized for it.
    ///
    /// Loopback URLs receive `?bridge=...&token=...` in the initial URL as well as
    /// `window.__connPanel.setBridge(...)`. Remote Orbit HTTPS URLs keep a clean navigation URL
    /// (so bearer tokens never hit HTTP logs or Service Worker cache keys) and receive credentials
    /// strictly in-memory via `window.__connPanel.setBridge(...)` on `PageLoaded`.
    #[must_use]
    pub(crate) fn resolve_target_url(&self, bridge: Option<(&str, &str)>) -> (String, bool) {
        let base_url = self.resolved_base_url(bridge.map(|(url, _)| url));
        let attach_credentials =
            bridge.is_some() && self.should_attach_bridge_credentials(&base_url);
        let target_url = if attach_credentials && super::addons::is_loopback_url(&base_url) {
            build_panel_url_with_bridge(&base_url, bridge)
        } else {
            base_url
        };
        (target_url, attach_credentials)
    }
}

/// Only the API Client that ships in the app bundle, at its configured origin, reads and writes
/// the saved requests; user, profile and Orbit panels with the same id do not.
fn trusted_requests_store(addon: &PanelAddon) -> Option<std::path::PathBuf> {
    #[cfg(feature = "panel-api")]
    if addon.bundled
        && !addon.synced
        && addon.manifest.id == super::addons::API_CLIENT_ADDON_ID
        && addon
            .bridge_capabilities()
            .iter()
            .any(|cap| cap == CAPABILITY_API_SEND)
    {
        return conn_api_client::store::default_store_path();
    }
    #[cfg(not(feature = "panel-api"))]
    let _ = addon;
    None
}

/// Active thread/project context pushed to `window.__connPanel.setContext(...)`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct WebPanelContext {
    #[cfg(feature = "panel-api")]
    #[serde(skip)]
    pub(crate) requests_scope: Option<conn_api_client::store::ApiProjectScope>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) settings: Option<Map<String, Value>>,
    pub(crate) owner_key: String,
    pub(crate) thread_id: Option<String>,
    pub(crate) project_id: Option<String>,
    pub(crate) workspace_root: Option<String>,
}

fn rgba_to_css(color: Rgba) -> String {
    let r = (color.r.clamp(0.0, 1.0) * 255.0).round() as u8;
    let g = (color.g.clamp(0.0, 1.0) * 255.0).round() as u8;
    let b = (color.b.clamp(0.0, 1.0) * 255.0).round() as u8;
    let a = color.a.clamp(0.0, 1.0);
    if (a * 255.0).round() as u8 == 255 {
        format!("#{r:02x}{g:02x}{b:02x}")
    } else {
        format!("rgba({r}, {g}, {b}, {a:.3})")
    }
}

/// Serializes Conn's [`Tokens`] into the `window.__connPanel.setTheme({ appearance, vars })` payload.
#[must_use]
pub(crate) fn theme_payload(tokens: &Tokens) -> Value {
    let appearance = match tokens.appearance {
        Appearance::Dark => "dark",
        Appearance::Light => "light",
    };

    let mut vars = Map::new();
    let entries: [(&str, String); 30] = [
        // The right-panel surface sits on Conn's shell card fill.
        ("--background", rgba_to_css(tokens.shell_card)),
        ("--foreground", rgba_to_css(tokens.foreground)),
        ("--muted", rgba_to_css(tokens.muted)),
        ("--muted-foreground", rgba_to_css(tokens.muted_foreground)),
        ("--card", rgba_to_css(tokens.card)),
        ("--card-foreground", rgba_to_css(tokens.card_foreground)),
        ("--popover", rgba_to_css(tokens.popover)),
        (
            "--popover-foreground",
            rgba_to_css(tokens.popover_foreground),
        ),
        ("--secondary", rgba_to_css(tokens.secondary)),
        (
            "--secondary-foreground",
            rgba_to_css(tokens.secondary_foreground),
        ),
        ("--border", rgba_to_css(tokens.border)),
        ("--ring", rgba_to_css(tokens.ring)),
        ("--primary", rgba_to_css(tokens.primary)),
        (
            "--primary-foreground",
            rgba_to_css(tokens.primary_foreground),
        ),
        ("--accent", rgba_to_css(tokens.accent)),
        ("--accent-foreground", rgba_to_css(tokens.accent_foreground)),
        ("--destructive", rgba_to_css(tokens.destructive)),
        (
            "--destructive-foreground",
            rgba_to_css(tokens.destructive_foreground),
        ),
        ("--success", rgba_to_css(tokens.success)),
        (
            "--success-foreground",
            rgba_to_css(tokens.success_foreground),
        ),
        ("--warning", rgba_to_css(tokens.warning)),
        (
            "--warning-foreground",
            rgba_to_css(tokens.warning_foreground),
        ),
        ("--info", rgba_to_css(tokens.info)),
        ("--info-foreground", rgba_to_css(tokens.info_foreground)),
        ("--code-background", rgba_to_css(tokens.code_background)),
        ("--shell-field", rgba_to_css(tokens.shell_field)),
        ("--shell-control", rgba_to_css(tokens.shell_control)),
        ("--shell-divider", rgba_to_css(tokens.shell_divider)),
        ("--radius", "0.5rem".to_owned()),
        ("--control-radius", "0.5rem".to_owned()),
    ];
    for (key, value) in entries {
        vars.insert(key.to_owned(), Value::String(value));
    }

    json!({
        "appearance": appearance,
        "vars": vars,
    })
}

/// Appends `?bridge=<url>&token=<token>` onto `base_url` when bridge credentials are provided.
#[must_use]
fn build_panel_url_with_bridge(base_url: &str, bridge: Option<(&str, &str)>) -> String {
    if base_url.is_empty() {
        return String::new();
    }
    let Some((bridge_url, token)) = bridge else {
        return base_url.to_owned();
    };
    let Ok(mut parsed) = url::Url::parse(base_url) else {
        return base_url.to_owned();
    };
    {
        let mut pairs = parsed.query_pairs_mut();
        pairs.append_pair("bridge", bridge_url);
        pairs.append_pair("token", token);
    }
    parsed.into()
}

fn escape_js_json(raw: String) -> String {
    raw.replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

/// Builds a race-safe JS call to `window.__connPanel.<method>(payload)`, queueing onto
/// `window.__connPanelPending` if the page's module script has not registered the global yet.
fn build_panel_call_js(kind: &str, method: &str, payload: &Value) -> Option<String> {
    let escaped = escape_js_json(serde_json::to_string(payload).ok()?);
    Some(format!(
        "(function(p){{\
            if(window.__connPanel&&typeof window.__connPanel.{method}===\"function\"){{\
                window.__connPanel.{method}(p);\
            }}else{{\
                (window.__connPanelPending=window.__connPanelPending||[]).push({{type:\"{kind}\",payload:p}});\
            }}\
        }})({escaped});"
    ))
}

/// Builds the `setBridge` call for a loaded document, or `None` when it must get nothing.
///
/// With an `authorized_origin` (remote panels), the loaded URL must have exactly that origin,
/// and the script re-checks `location.origin` so a navigation after the load event cannot
/// receive the token either.
fn build_bridge_delivery_js(
    authorized_origin: Option<&str>,
    loaded_url: &str,
    payload: &Value,
) -> Option<String> {
    let call = build_panel_call_js("bridge", "setBridge", payload)?;
    let Some(origin) = authorized_origin else {
        return Some(call);
    };
    if super::addons::origin_of_url(loaded_url).as_deref() != Some(origin) {
        return None;
    }
    let origin_json = serde_json::to_string(origin).ok()?;
    Some(format!("if(location.origin==={origin_json}){{{call}}}"))
}

/// The most one-way notices a cold page keeps until it loads.
const MAX_PENDING_NOTICES: usize = 4;

/// Builds a one-way `reportToolError({tool, message})` for a page served by this Mac's bridge,
/// or `None` unless the loaded document is at `local_origin`. The script re-checks
/// `location.origin`, so a navigation after the load event receives nothing.
fn build_local_tool_error_js(
    credential_origin: Option<&str>,
    local_origin: Option<&str>,
    loaded_url: &str,
    tool: &str,
    message: &str,
) -> Option<String> {
    let origin = local_origin?;
    if credential_origin != Some(origin)
        || super::addons::origin_of_url(loaded_url).as_deref() != Some(origin)
    {
        return None;
    }
    let call = build_panel_call_js(
        "toolError",
        "reportToolError",
        &json!({ "tool": tool, "message": message }),
    )?;
    let origin_json = serde_json::to_string(origin).ok()?;
    Some(format!("if(location.origin==={origin_json}){{{call}}}"))
}

/// Builds the document-start WebMCP (`navigator.modelContext`) adapter script injected into a
/// web panel's main frame before page scripts run.
///
/// Security invariants:
/// - Pinned to `expected_origin` when present (cross-origin documents never install the bridge).
/// - Keeps registered tool handlers inside a closure-private `Map`, reachable from CDP
///   `Runtime.evaluate` only via the per-host random `invoke_key`.
/// - Reports tool catalog updates and `requestUserInteraction` focus hints exclusively through
///   the per-host random `console_prefix`, capped at [`MAX_WEBMCP_TOOLS`] tools and
///   [`MAX_WEBMCP_CATALOG_BYTES`] bytes.
fn build_webmcp_bootstrap_js(
    expected_origin: &str,
    console_prefix: &str,
    invoke_key: &str,
) -> String {
    let origin_json = serde_json::to_string(expected_origin).unwrap_or_else(|_| "\"\"".to_owned());
    let prefix_json = serde_json::to_string(console_prefix).unwrap_or_else(|_| "\"\"".to_owned());
    let invoke_key_json = serde_json::to_string(invoke_key).unwrap_or_else(|_| "\"\"".to_owned());
    format!(
        "(function(expectedOrigin, prefix, invokeKey, maxTools, maxBytes, maxNameLen) {{\
            if (!expectedOrigin || window !== window.top || location.origin !== expectedOrigin) return;\
            if (typeof window[invokeKey] === \"function\") return;\
            const debug = console.debug.bind(console);\
            const stringify = JSON.stringify;\
            const parseJson = JSON.parse;\
            const defineProp = Object.defineProperty;\
            const hasOwn = Object.hasOwn;\
            const createObj = Object.create;\
            const isArray = Array.isArray;\
            const MapCtor = Map;\
            const mapGet = Map.prototype.get;\
            const mapSet = Map.prototype.set;\
            const mapHas = Map.prototype.has;\
            const mapDelete = Map.prototype.delete;\
            const mapClear = Map.prototype.clear;\
            const mapValues = Map.prototype.values;\
            const mapSizeDesc = Object.getOwnPropertyDescriptor(Map.prototype, \"size\");\
            const mapSize = mapSizeDesc && mapSizeDesc.get;\
            const scheduleMicrotask = typeof queueMicrotask === \"function\"\
                ? queueMicrotask.bind(globalThis)\
                : (fn) => Promise.resolve().then(fn);\
            const allowedAnnotationKeys = [\"readOnlyHint\", \"destructiveHint\", \"idempotentHint\", \"openWorldHint\", \"title\"];\
            const nullDesc = (value, configurable, enumerable, writable) => {{\
                const d = createObj(null);\
                d.value = value;\
                d.configurable = configurable;\
                d.enumerable = enumerable;\
                d.writable = writable;\
                return d;\
            }};\
            const utf8ByteLength = (str) => {{\
                let bytes = 0;\
                for (let i = 0; i < str.length; i++) {{\
                    const code = str.charCodeAt(i);\
                    if (code < 0x80) bytes += 1;\
                    else if (code < 0x800) bytes += 2;\
                    else if (code >= 0xd800 && code <= 0xdbff && i + 1 < str.length) {{\
                        const next = str.charCodeAt(i + 1);\
                        if (next >= 0xdc00 && next <= 0xdfff) {{ bytes += 4; i++; }}\
                        else bytes += 3;\
                    }} else bytes += 3;\
                }}\
                return bytes;\
            }};\
            const registry = new MapCtor();\
            const abortCleanups = new MapCtor();\
            const detachAbort = (name) => {{\
                const cleanup = mapGet.call(abortCleanups, name);\
                if (typeof cleanup === \"function\") {{\
                    mapDelete.call(abortCleanups, name);\
                    try {{ cleanup(); }} catch (_) {{}}\
                }}\
            }};\
            const detachAllAborts = () => {{\
                for (const cleanup of mapValues.call(abortCleanups)) {{\
                    if (typeof cleanup === \"function\") {{ try {{ cleanup(); }} catch (_) {{}} }}\
                }}\
                mapClear.call(abortCleanups);\
            }};\
            const emit = (payload) => {{\
                try {{\
                    const encoded = stringify(payload);\
                    if (typeof encoded === \"string\" && utf8ByteLength(encoded) <= maxBytes) {{\
                        debug(prefix + encoded);\
                    }}\
                }} catch (_) {{}}\
            }};\
            const snapshotFrom = (sourceMap) => {{\
                const list = [];\
                for (const entry of mapValues.call(sourceMap)) {{\
                    const out = {{\
                        name: entry.name,\
                        description: entry.description,\
                        inputSchema: entry.inputSchema,\
                    }};\
                    if (entry.annotations !== undefined) out.annotations = entry.annotations;\
                    list.push(out);\
                }}\
                return list;\
            }};\
            const measureCatalogBytes = (sourceMap) => {{\
                const encoded = stringify({{ type: \"webmcp:tools_changed\", tools: snapshotFrom(sourceMap) }});\
                if (typeof encoded !== \"string\") throw new TypeError(\"WebMCP tool catalog is not JSON-serializable\");\
                return utf8ByteLength(encoded);\
            }};\
            let notifyScheduled = false;\
            const scheduleNotifyTools = () => {{\
                if (notifyScheduled) return;\
                notifyScheduled = true;\
                scheduleMicrotask(() => {{\
                    notifyScheduled = false;\
                    emit({{ type: \"webmcp:tools_changed\", tools: snapshotFrom(registry) }});\
                }});\
            }};\
            const normalizeTool = (tool) => {{\
                if (!tool || typeof tool !== \"object\" || isArray(tool)) throw new TypeError(\"WebMCP tool must be an object\");\
                const rawName = hasOwn(tool, \"name\") ? tool.name : \"\";\
                const name = typeof rawName === \"string\" ? rawName.trim() : \"\";\
                if (!name || name.length > maxNameLen) throw new TypeError(\"WebMCP tool name must be a non-empty string up to \" + maxNameLen + \" chars\");\
                const execute = hasOwn(tool, \"execute\") ? tool.execute : undefined;\
                if (typeof execute !== \"function\") throw new TypeError(\"WebMCP tool execute must be a function\");\
                const rawDescription = hasOwn(tool, \"description\") ? tool.description : \"\";\
                const description = typeof rawDescription === \"string\" ? rawDescription : \"\";\
                const rawSchema = hasOwn(tool, \"inputSchema\") ? tool.inputSchema : undefined;\
                let inputSchema = {{ type: \"object\", properties: {{}} }};\
                if (rawSchema && typeof rawSchema === \"object\" && !isArray(rawSchema)) {{\
                    const clonedSchema = parseJson(stringify(rawSchema));\
                    if (!clonedSchema || typeof clonedSchema !== \"object\" || isArray(clonedSchema)) {{\
                        throw new TypeError(\"WebMCP tool inputSchema must be a JSON object\");\
                    }}\
                    inputSchema = clonedSchema;\
                }}\
                let annotations = undefined;\
                const rawAnnotations = hasOwn(tool, \"annotations\") ? tool.annotations : undefined;\
                if (rawAnnotations && typeof rawAnnotations === \"object\" && !isArray(rawAnnotations)) {{\
                    const filtered = {{}};\
                    let kept = 0;\
                    for (const key of allowedAnnotationKeys) {{\
                        if (hasOwn(rawAnnotations, key) && rawAnnotations[key] !== undefined) {{\
                            filtered[key] = rawAnnotations[key];\
                            kept++;\
                        }}\
                    }}\
                    if (kept > 0) annotations = parseJson(stringify(filtered));\
                }}\
                return {{ name, description, inputSchema, annotations, execute }};\
            }};\
            const nativeMc = navigator.modelContext;\
            const adapter = {{\
                registerTool(tool, options) {{\
                    const entry = normalizeTool(tool);\
                    const signal = options && typeof options === \"object\" && hasOwn(options, \"signal\") ? options.signal : undefined;\
                    if (signal && signal.aborted) return;\
                    const existed = mapHas.call(registry, entry.name);\
                    if (!existed && mapSize.call(registry) >= maxTools) {{\
                        throw new RangeError(\"WebMCP tool limit exceeded\");\
                    }}\
                    const previous = existed ? mapGet.call(registry, entry.name) : undefined;\
                    mapSet.call(registry, entry.name, entry);\
                    let catalogBytes = 0;\
                    try {{\
                        catalogBytes = measureCatalogBytes(registry);\
                    }} catch (err) {{\
                        if (existed) mapSet.call(registry, entry.name, previous);\
                        else mapDelete.call(registry, entry.name);\
                        throw err;\
                    }}\
                    if (catalogBytes > maxBytes) {{\
                        if (existed) mapSet.call(registry, entry.name, previous);\
                        else mapDelete.call(registry, entry.name);\
                        throw new RangeError(\"WebMCP tool catalog size limit exceeded\");\
                    }}\
                    detachAbort(entry.name);\
                    if (signal && typeof signal.addEventListener === \"function\") {{\
                        const onAbort = () => {{\
                            if (mapGet.call(registry, entry.name) === entry) {{\
                                mapDelete.call(registry, entry.name);\
                                mapDelete.call(abortCleanups, entry.name);\
                                scheduleNotifyTools();\
                            }}\
                        }};\
                        signal.addEventListener(\"abort\", onAbort, {{ once: true }});\
                        mapSet.call(abortCleanups, entry.name, () => {{\
                            if (typeof signal.removeEventListener === \"function\") {{\
                                signal.removeEventListener(\"abort\", onAbort);\
                            }}\
                        }});\
                    }}\
                    if (nativeMc && typeof nativeMc.registerTool === \"function\") {{\
                        try {{ nativeMc.registerTool(tool, options); }} catch (_) {{}}\
                    }}\
                    scheduleNotifyTools();\
                }},\
                unregisterTool(name) {{\
                    const trimmed = typeof name === \"string\" ? name.trim() : \"\";\
                    const removed = trimmed ? mapDelete.call(registry, trimmed) : false;\
                    if (removed) detachAbort(trimmed);\
                    if (nativeMc && typeof nativeMc.unregisterTool === \"function\") {{\
                        try {{ nativeMc.unregisterTool(name); }} catch (_) {{}}\
                    }}\
                    if (removed) scheduleNotifyTools();\
                }},\
                provideContext(options) {{\
                    const list = options && typeof options === \"object\" && hasOwn(options, \"tools\") && isArray(options.tools)\
                        ? options.tools\
                        : [];\
                    const nextRegistry = new MapCtor();\
                    for (const item of list) {{\
                        const entry = normalizeTool(item);\
                        if (!mapHas.call(nextRegistry, entry.name) && mapSize.call(nextRegistry) >= maxTools) {{\
                            throw new RangeError(\"WebMCP tool limit exceeded\");\
                        }}\
                        mapSet.call(nextRegistry, entry.name, entry);\
                    }}\
                    if (measureCatalogBytes(nextRegistry) > maxBytes) {{\
                        throw new RangeError(\"WebMCP tool catalog size limit exceeded\");\
                    }}\
                    detachAllAborts();\
                    mapClear.call(registry);\
                    for (const entry of mapValues.call(nextRegistry)) {{\
                        mapSet.call(registry, entry.name, entry);\
                    }}\
                    if (nativeMc && typeof nativeMc.provideContext === \"function\") {{\
                        try {{ nativeMc.provideContext(options); }} catch (_) {{}}\
                    }}\
                    scheduleNotifyTools();\
                }},\
                clearContext() {{\
                    detachAllAborts();\
                    mapClear.call(registry);\
                    if (nativeMc && typeof nativeMc.clearContext === \"function\") {{\
                        try {{ nativeMc.clearContext(); }} catch (_) {{}}\
                    }}\
                    scheduleNotifyTools();\
                }},\
            }};\
            try {{\
                defineProp(navigator, \"modelContext\", nullDesc(adapter, true, true, false));\
            }} catch (_) {{}}\
            defineProp(window, invokeKey, nullDesc(async function(toolName, args) {{\
                if (location.origin !== expectedOrigin) return {{ handled: false, hasTools: false }};\
                const entry = mapGet.call(registry, toolName);\
                if (!entry) return {{ handled: false, hasTools: mapSize.call(registry) > 0 }};\
                let active = true;\
                const client = {{\
                    async requestUserInteraction(callback) {{\
                        if (!active) throw new Error(\"WebMCP tool invocation has already finished\");\
                        emit({{ type: \"webmcp:focus_requested\" }});\
                        if (typeof callback === \"function\") return await callback();\
                        return undefined;\
                    }},\
                }};\
                try {{\
                    const value = await entry.execute(args, client);\
                    return {{ handled: true, value }};\
                }} finally {{\
                    active = false;\
                }}\
            }}, false, false, false));\
            emit({{ type: \"webmcp:reset\" }});\
        }})({origin_json}, {prefix_json}, {invoke_key_json}, {MAX_WEBMCP_TOOLS}, {MAX_WEBMCP_CATALOG_BYTES}, {MAX_WEBMCP_TOOL_NAME_LEN});"
    )
}

/// Validates and parses a `webmcp:tools_changed` console message payload from a panel surface.
fn parse_webmcp_tools_message(value: &Value) -> Option<Vec<PanelAddonTool>> {
    let serialized_len = serde_json::to_vec(value).ok()?.len();
    if serialized_len > MAX_WEBMCP_CATALOG_BYTES {
        return None;
    }
    let raw_tools = value.get("tools")?.as_array()?;
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(raw_tools.len().min(MAX_WEBMCP_TOOLS));
    for item in raw_tools.iter().take(MAX_WEBMCP_TOOLS) {
        let Some(name) = item
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.chars().count() <= MAX_WEBMCP_TOOL_NAME_LEN)
        else {
            continue;
        };
        if !seen.insert(name.to_owned()) {
            continue;
        }
        let description = item
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or_default()
            .to_owned();
        let input_schema = item
            .get("inputSchema")
            .filter(|v| v.is_object())
            .cloned()
            .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
        let annotations = item
            .get("annotations")
            .and_then(Value::as_object)
            .and_then(|map| {
                let mut filtered = serde_json::Map::new();
                for &key in ALLOWED_WEBMCP_ANNOTATION_KEYS {
                    if let Some(val) = map.get(key)
                        && !val.is_null()
                    {
                        filtered.insert(key.to_owned(), val.clone());
                    }
                }
                (!filtered.is_empty()).then_some(Value::Object(filtered))
            });
        out.push(PanelAddonTool {
            name: name.to_owned(),
            description,
            input_schema,
            annotations,
        });
    }
    Some(out)
}

/// Builds an async JS expression invoking a panel tool via WebMCP (`navigator.modelContext`) first,
/// falling back seamlessly to `window.__connPanel.handleToolCall(tool, args)`. Briefly waits on
/// cold boot for either registration path to appear.
fn build_tool_call_js(
    tool: &str,
    args: &Value,
    webmcp_invoke_key: Option<&str>,
    expected_origin: Option<&str>,
) -> Result<String, String> {
    let tool_json = escape_js_json(
        serde_json::to_string(tool)
            .map_err(|err| format!("failed to serialize tool name: {err}"))?,
    );
    let args_json = escape_js_json(
        serde_json::to_string(args)
            .map_err(|err| format!("failed to serialize tool args: {err}"))?,
    );
    let invoke_key_json = match webmcp_invoke_key {
        Some(key) => escape_js_json(
            serde_json::to_string(key)
                .map_err(|err| format!("failed to serialize invoke key: {err}"))?,
        ),
        None => "null".to_owned(),
    };
    let origin_json = match expected_origin {
        Some(origin) => escape_js_json(
            serde_json::to_string(origin)
                .map_err(|err| format!("failed to serialize expected origin: {err}"))?,
        ),
        None => "null".to_owned(),
    };
    Ok(format!(
        "(async function(tool, args, invokeKey, expectedOrigin) {{\
            if (expectedOrigin && location.origin !== expectedOrigin) {{\
                throw new Error(\"Panel origin mismatch\");\
            }}\
            const deadline = Date.now() + 5000;\
            while (true) {{\
                let webmcp = null;\
                if (invokeKey && typeof window[invokeKey] === \"function\") {{\
                    webmcp = await window[invokeKey](tool, args);\
                    if (webmcp && webmcp.handled) return webmcp.value;\
                }}\
                if (window.__connPanel && typeof window.__connPanel.handleToolCall === \"function\") {{\
                    return await window.__connPanel.handleToolCall(tool, args);\
                }}\
                if (webmcp && webmcp.hasTools) {{\
                    throw new Error(\"Unknown WebMCP tool: \" + tool);\
                }}\
                if (Date.now() >= deadline) {{\
                    throw new Error(\"Panel does not implement navigator.modelContext or window.__connPanel.handleToolCall\");\
                }}\
                await new Promise((resolve) => setTimeout(resolve, 50));\
            }}\
        }})({tool_json}, {args_json}, {invoke_key_json}, {origin_json})"
    ))
}

/// Extracts a return value or error message from a CDP `Runtime.evaluate` reply payload.
fn parse_cdp_eval_reply(reply: &Value) -> Result<Value, String> {
    if let Some(details) = reply.get("exceptionDetails") {
        let message = details
            .pointer("/exception/description")
            .and_then(Value::as_str)
            .or_else(|| details.pointer("/exception/value").and_then(Value::as_str))
            .or_else(|| details.get("text").and_then(Value::as_str))
            .unwrap_or("Uncaught exception in panel tool handler");
        return Err(message.to_owned());
    }
    Ok(reply
        .pointer("/result/value")
        .cloned()
        .unwrap_or(Value::Null))
}

fn evaluate_tool_call_on_cdp(
    cdp: Arc<dyn Cdp>,
    tool: &str,
    args: &Value,
    webmcp_invoke_key: Option<&str>,
    expected_origin: Option<&str>,
    timeout: Duration,
) -> oneshot::Receiver<Result<Value, String>> {
    let (result_tx, result_rx) = oneshot::channel();
    let expression = match build_tool_call_js(tool, args, webmcp_invoke_key, expected_origin) {
        Ok(expr) => expr,
        Err(err) => {
            let _ = result_tx.send(Err(err));
            return result_rx;
        }
    };
    let tool_name = tool.to_owned();
    crate::live::RT.spawn(async move {
        let reply = cdp.send(
            "Runtime.evaluate",
            json!({
                "expression": expression, "awaitPromise": true, "returnByValue": true,
            }),
        );
        let outcome = match tokio::time::timeout(timeout, reply).await {
            Ok(Ok(reply)) => parse_cdp_eval_reply(&reply),
            Ok(Err(err)) => Err(format!(
                "CDP evaluation failed for tool '{tool_name}': {err}"
            )),
            Err(_) => Err(format!(
                "Tool call '{tool_name}' timed out after {}s",
                timeout.as_secs()
            )),
        };
        let _ = result_tx.send(outcome);
    });
    result_rx
}

/// The size a hidden panel's page gets until the panel is laid out.
const HIDDEN_PAGE_BOUNDS: conn_web::Rect = conn_web::Rect {
    x: 0.0,
    y: 0.0,
    width: 900.0,
    height: 700.0,
};

/// The query parameters that carry a loopback panel's bridge credentials in its address.
pub(crate) const BRIDGE_URL_PARAMS: [&str; 2] = ["bridge", "token"];

/// [`BRIDGE_URL_PARAMS`] as the preview policy's private parameters, which the preview host
/// cuts from every answer a panel tab gives.
pub(crate) fn bridge_url_params() -> Vec<String> {
    BRIDGE_URL_PARAMS
        .iter()
        .map(|&key| key.to_owned())
        .collect()
}

/// `raw` without the bridge credentials a loopback panel's address carries, so they never reach
/// the server or an agent through the tab's reported address. The same cut as every answer's.
fn public_panel_url(raw: &str) -> String {
    conn_preview_driver::strip_query_params(raw, &bridge_url_params())
}

/// What a web panel tells its owner.
#[derive(Debug)]
pub(crate) enum WebPanelEvent {
    CallsFinished,
    /// The panel loaded a page; the preview host reports its address.
    PageChanged,
    /// A WebMCP tool called `client.requestUserInteraction(...)` asking Conn to surface the tab.
    FocusRequested,
    /// The docked debug toolbar on `api-addon` asked to run a SQL query in the Database panel.
    #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
    OpenQuery(String),
    /// The user clicked a link off the panel's origin, or a new-tab link: it opens in a browser
    /// tab, and the panel stays where it is.
    OpenTab {
        url: String,
        background: bool,
    },
    /// A trusted bundled web panel dispatched an allowlisted host shell intent (`POST /conn/host-action`).
    HostAction(super::web_host_bridge::HostPanelAction),
}

struct PendingToolCall {
    id: u64,
    tool: String,
    args: Value,
    timeout: Duration,
    /// The context the call was made in, when it must not run in another one.
    context: Option<WebPanelContext>,
    reply: oneshot::Sender<Result<Value, String>>,
}

/// A queued call bound to a context runs only while the panel still shows that context.
fn queued_call_context_holds(
    expected: Option<&WebPanelContext>,
    current: &WebPanelContext,
) -> Result<(), String> {
    match expected {
        Some(expected) if expected != current => Err(
            "The thread or project changed before the panel loaded, so Conn did not run this."
                .to_owned(),
        ),
        _ => Ok(()),
    }
}

/// A one-way notice for a page that has not loaded yet, bound to the context it was raised in.
struct PendingNotice {
    tool: String,
    message: String,
    context: WebPanelContext,
}

/// Supplies a separate scripted CDP page for each host in headless routing tests.
#[cfg(test)]
pub(crate) struct TestPanelPages {
    pub make_page: fn(&WebPanelContext) -> Arc<dyn Cdp>,
    pub loaded: bool,
}
#[cfg(test)]
impl gpui_kit::Global for TestPanelPages {}

/// GPUI entity hosting a mini web-app panel inside an offscreen CEF surface with live theme,
/// context, authenticated loopback bridge, static asset serving, and Annotator surface sync.
pub(crate) struct WebPanelHost {
    surface: Entity<IsolatedSurface>,
    #[cfg(test)]
    test_page: Option<Arc<dyn Cdp>>,
    #[cfg(test)]
    invoked_tools_for_test: Vec<String>,
    _surface_sub: Subscription,
    bridge: Option<WebBridge>,
    attach_bridge_credentials: bool,
    /// Set for remote panels: credentials go only to documents of this exact origin.
    bridge_origin: Option<String>,
    tokens: Tokens,
    context: WebPanelContext,
    page_loaded: bool,
    calls: usize,
    pub(super) last_used: std::time::Instant,
    next_tool_call_id: u64,
    pending_tool_calls: Vec<PendingToolCall>,
    pending_notices: Vec<PendingNotice>,
    /// The address the panel was made with, credentials included.
    target_url: String,
    /// The main frame's address: the last load, or a same-document change such as the
    /// `pushState` of a single-page panel.
    address: Option<String>,
    /// The name agents see for this panel's desktop tabs, such as "Orbit (panel)".
    preview_title: String,
    /// The desktop tabs agents drive this panel through: one per thread that holds it.
    preview_handles: Vec<(BrowserTabId, Arc<BrowserHandle>)>,
    /// Whether the page's control went to the handles since the page was made.
    control_attached: bool,
    /// The desktop tab whose thread the shared page shows now. Agents of other threads holding
    /// this panel are refused while it shows someone else's.
    serving: tokio::sync::watch::Sender<Option<BrowserTabId>>,
    /// Per-host secret window property name used by CDP `Runtime.evaluate` to dispatch WebMCP
    /// tools stored in the bootstrap script's private closure registry.
    webmcp_invoke_key: String,
    /// Live WebMCP tools reported by this panel via `navigator.modelContext`, when any mutation
    /// has occurred in the active document.
    live_tools: Option<Vec<PanelAddonTool>>,
    /// Waiters awaiting initial WebMCP tool discovery for a cold-booted panel.
    next_tools_waiter_id: u64,
    pending_tools_waiters: Vec<(u64, oneshot::Sender<Option<Vec<PanelAddonTool>>>)>,
    /// Live `Connection` handle forwarded to this panel's bundled host bridge (for primary or
    /// linked environments).
    connection_tx: tokio::sync::watch::Sender<Option<conn_client::Connection>>,
    /// Task draining validated `HostPanelAction` intents from the bundled host bridge.
    _host_action_task: Option<gpui_kit::Task<()>>,
    /// Docked native debug toolbar for the trusted bundled API Client (`api-addon`).
    #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
    laravel_toolbar: Option<Entity<WebToolbar>>,
    #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
    toolbar_visible: bool,
    #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
    toolbar_area: Option<Rc<Cell<Option<conn_web::Rect>>>>,
    #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
    _toolbar_subs: Vec<Subscription>,
    #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
    _toolbar_task: Option<gpui_kit::Task<()>>,
}

impl EventEmitter<WebPanelEvent> for WebPanelHost {}

impl Drop for WebPanelHost {
    fn drop(&mut self) {
        self.detach_preview();
    }
}

impl fmt::Debug for WebPanelHost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebPanelHost")
            .field("bridge", &self.bridge)
            .field("context", &self.context)
            .field("page_loaded", &self.page_loaded)
            .finish_non_exhaustive()
    }
}

/// Whether a tool call queued for a cold page requires the thread/project context to match on load.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ToolCallContextScope {
    Any,
    Bound,
}

impl WebPanelHost {
    /// Lazily starts the loopback [`WebBridge`] and mounts the offscreen CEF surface for `config`.
    #[cfg(test)]
    pub(crate) fn new(
        config: WebPanelConfig,
        tokens: Tokens,
        context: WebPanelContext,
        card_clip: crate::shell::CardClip,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        Self::new_with_host_runtime(config, tokens, context, None, None, card_clip, window, cx)
    }

    /// Lazily starts the loopback [`WebBridge`] with optional live `Connection` and app-level
    /// [`crate::orbit_tasks::OrbitTasksRuntime`] handles for trusted bundled panels.
    #[expect(
        clippy::too_many_arguments,
        reason = "mounts web panel with host config, theme, context, live connection, and Orbit runtime"
    )]
    pub(crate) fn new_with_host_runtime(
        config: WebPanelConfig,
        tokens: Tokens,
        context: WebPanelContext,
        connection: Option<conn_client::Connection>,
        orbit_tasks: Option<Arc<crate::orbit_tasks::OrbitTasksRuntime>>,
        card_clip: crate::shell::CardClip,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let (connection_tx, connection_rx) = tokio::sync::watch::channel(connection);
        let mut host_action_rx = None;
        #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
        let mut api_response_rx = None;
        let bridge = if config.needs_bridge() {
            let mut bridge_config = config.bridge_config();
            #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
            if bridge_config.requests_store.is_some() {
                let (tx, rx) = tokio::sync::mpsc::channel(32);
                bridge_config.api_response_tx = Some(tx);
                api_response_rx = Some(rx);
            }
            if bridge_config
                .capabilities
                .iter()
                .any(|cap| cap.starts_with("conn."))
            {
                let needs_connection = bridge_config.capabilities.iter().any(|cap| {
                    matches!(
                        cap.as_str(),
                        super::web_host_bridge::CAPABILITY_CONN_RPC_LINKED_ITEMS
                            | super::web_host_bridge::CAPABILITY_CONN_RPC_PULL_REQUESTS
                            | super::web_host_bridge::CAPABILITY_CONN_EVENTS_LINKED_ITEMS
                            | super::web_host_bridge::CAPABILITY_CONN_EVENTS_PULL_REQUESTS
                    )
                });
                let needs_orbit_tasks = bridge_config
                    .capabilities
                    .contains(super::web_host_bridge::CAPABILITY_CONN_EVENTS_ORBIT_TASKS);
                let needs_host_actions = bridge_config
                    .capabilities
                    .contains(super::web_host_bridge::CAPABILITY_CONN_HOST_ACTIONS);
                let host_action_tx = if needs_host_actions {
                    let (action_tx, action_rx) = tokio::sync::mpsc::channel(32);
                    host_action_rx = Some(action_rx);
                    Some(action_tx)
                } else {
                    None
                };
                bridge_config.host_runtime = Some(super::web_host_bridge::HostBridgeRuntime {
                    connection: needs_connection.then_some(connection_rx),
                    orbit_tasks: if needs_orbit_tasks { orbit_tasks } else { None },
                    host_action_tx,
                });
            }
            match WebBridge::start_with_config(bridge_config) {
                Ok(bridge) => Some(bridge),
                Err(err) => {
                    log::warn!("could not start web panel loopback bridge: {err}");
                    None
                }
            }
        } else {
            None
        };
        let _host_action_task = if bridge.is_some() {
            host_action_rx.map(|mut rx| {
                cx.spawn(async move |this, cx| {
                    while let Some(action) = rx.recv().await {
                        if this
                            .update(cx, |_, cx| cx.emit(WebPanelEvent::HostAction(action)))
                            .is_err()
                        {
                            break;
                        }
                    }
                })
            })
        } else {
            None
        };
        #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
        let (laravel_toolbar, toolbar_visible, toolbar_area, _toolbar_subs, _toolbar_task) =
            if bridge.is_some()
                && let Some(mut rx) = api_response_rx
            {
                let area = Rc::new(Cell::new(None));
                let tab_key = api_toolbar_tab_key(&context);
                let root = context.workspace_root.clone().map(std::path::PathBuf::from);
                let toolbar_clip = card_clip.clone();
                let toolbar = cx.new(|cx| {
                    let mut bar = WebToolbar::new(
                        tokens.clone(),
                        Rc::new(RefCell::new(None)),
                        area.clone(),
                        cx,
                    )
                    .with_frame_corners(move |bounds| toolbar_clip.frame_corners(bounds));
                    bar.set_tab_key(&tab_key, cx);
                    bar.set_project_root(root, cx);
                    bar
                });
                let initial_visible = toolbar.read(cx).is_visible();
                let event_sub =
                    cx.subscribe(&toolbar, |_, _, event: &WebToolbarEvent, cx| match event {
                        WebToolbarEvent::OpenQuery(sql) => {
                            cx.emit(WebPanelEvent::OpenQuery(sql.clone()));
                        }
                    });
                let observe_sub = cx.observe(&toolbar, |host, toolbar, cx| {
                    let visible = toolbar.read(cx).is_visible();
                    if host.toolbar_visible != visible {
                        host.toolbar_visible = visible;
                        cx.notify();
                    }
                });
                let task = cx.spawn(async move |this, cx| {
                    while let Some((method, url, response)) = rx.recv().await {
                        let Ok(()) = this.update(cx, |host, cx| {
                            if let Some(toolbar) = &host.laravel_toolbar {
                                toolbar.update(cx, |bar, cx| {
                                    bar.receive_http_response(&method, &url, &response, cx);
                                });
                                let visible = toolbar.read(cx).is_visible();
                                if host.toolbar_visible != visible {
                                    host.toolbar_visible = visible;
                                    cx.notify();
                                }
                            }
                        }) else {
                            break;
                        };
                    }
                });
                (
                    Some(toolbar),
                    initial_visible,
                    Some(area),
                    vec![event_sub, observe_sub],
                    Some(task),
                )
            } else {
                (None, false, None, Vec::new(), None)
            };
        #[cfg(feature = "panel-api")]
        if let Some(bridge) = &bridge {
            bridge.set_requests_scope(context.requests_scope.as_ref());
        }
        let bridge_url_owned = bridge.as_ref().map(WebBridge::url);
        let bridge_parts = bridge
            .as_ref()
            .zip(bridge_url_owned.as_deref())
            .map(|(bridge, url)| (url, bridge.token()));
        let (target_url, attach_bridge_credentials) = config.resolve_target_url(bridge_parts);
        let config_bridge_origin = config.credential_origin(bridge_url_owned.as_deref());
        let ax_id = format!("web-panel-{}", config.id);
        let annotator_id = format!("web-panel.{}.{}", config.id, cx.entity_id().as_u64());
        let label = config.label;
        let preview_title = format!("{label} (panel)");
        let surface_url = target_url.clone();
        let surface_url_origin = target_url.clone();
        let webmcp_console_prefix = format!("__conn_webmcp_{}:", uuid::Uuid::new_v4().simple());
        let webmcp_invoke_key = format!("__connWebMcpInvoke_{}", uuid::Uuid::new_v4().simple());
        let expected_origin = super::addons::origin_of_url(&surface_url_origin);
        let bootstrap_origin = expected_origin.clone();
        let bootstrap_prefix = webmcp_console_prefix.clone();
        let bootstrap_invoke_key = webmcp_invoke_key.clone();
        let surface = cx.new(|cx| {
            let mut surface = IsolatedSurface::new_url(
                surface_url,
                ax_id,
                label.clone(),
                card_clip,
                tokens.clone(),
                window,
                cx,
            );
            surface.set_annotator_surface(annotator_id, label);
            // The panel never leaves the origin it was made with, whatever it clicks or follows.
            surface.set_navigation_origin(expected_origin);
            surface.set_console_prefix(webmcp_console_prefix);
            surface.set_document_start_script(move |url| {
                let origin = bootstrap_origin.as_deref()?;
                if super::addons::origin_of_url(url).as_deref() != Some(origin) {
                    return None;
                }
                Some(build_webmcp_bootstrap_js(
                    origin,
                    &bootstrap_prefix,
                    &bootstrap_invoke_key,
                ))
            });
            surface
        });
        let surface_sub = cx.subscribe(&surface, |this, _, event: &SurfaceEvent, cx| {
            #[cfg(feature = "panel-api")]
            if let Some(nodes) = this.bridge.as_ref().and_then(|b| b.nodes.as_ref()) {
                match event {
                    SurfaceEvent::UserInput => nodes.user_input(),
                    SurfaceEvent::PageLoaded { .. } => nodes.revoke("Panel navigated"),
                    _ => {}
                }
            }
            match event {
                SurfaceEvent::PageLoaded { url } => {
                    this.page_loaded = true;
                    this.address = Some(url.clone());
                    let expected = super::addons::origin_of_url(&this.target_url);
                    if expected.is_some() && super::addons::origin_of_url(url) != expected {
                        this.live_tools = None;
                    }
                    this.push_bridge(url, cx);
                    this.push_theme(cx);
                    this.push_context(cx);
                    this.flush_pending_tool_calls(cx);
                    this.flush_pending_notices(cx);
                    this.sync_preview_handles(cx);
                    this.schedule_tools_waiter_flush(cx);
                    cx.emit(WebPanelEvent::PageChanged);
                }
                SurfaceEvent::AddressChanged { url } => this.address_changed(url, cx),
                SurfaceEvent::OpenTab(request) => cx.emit(WebPanelEvent::OpenTab {
                    url: request.url.clone(),
                    background: request.background,
                }),
                SurfaceEvent::Message(value) => this.handle_surface_message(value, cx),
                SurfaceEvent::UserInput => {}
            }
        });

        #[cfg(test)]
        let test_page = cx
            .try_global::<TestPanelPages>()
            .map(|pages| (pages.make_page)(&context));
        Self {
            #[cfg(test)]
            page_loaded: cx
                .try_global::<TestPanelPages>()
                .is_some_and(|pages| pages.loaded),
            #[cfg(test)]
            test_page,
            #[cfg(test)]
            invoked_tools_for_test: Vec::new(),
            surface,
            _surface_sub: surface_sub,
            bridge,
            attach_bridge_credentials,
            bridge_origin: config_bridge_origin,
            tokens,
            context,
            #[cfg(not(test))]
            page_loaded: false,
            next_tool_call_id: 1,
            calls: 0,
            last_used: std::time::Instant::now(),
            pending_tool_calls: Vec::new(),
            pending_notices: Vec::new(),
            target_url,
            address: None,
            preview_title,
            preview_handles: Vec::new(),
            control_attached: false,
            serving: tokio::sync::watch::Sender::new(None),
            webmcp_invoke_key,
            live_tools: None,
            next_tools_waiter_id: 1,
            pending_tools_waiters: Vec::new(),
            connection_tx,
            _host_action_task,
            #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
            laravel_toolbar,
            #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
            toolbar_visible,
            #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
            toolbar_area,
            #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
            _toolbar_subs,
            #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
            _toolbar_task,
        }
    }

    /// Updates the live `Connection` routed by this panel's bundled host bridge, avoiding
    /// redundant notifications (and SSE stream churn) when the handle points to the same server
    /// connection.
    pub(crate) fn set_connection(&mut self, connection: Option<conn_client::Connection>) {
        self.connection_tx.send_if_modified(|current| {
            let unchanged = match (current.as_ref(), connection.as_ref()) {
                (Some(a), Some(b)) => a.same_connection(b),
                (None, None) => true,
                _ => false,
            };
            if unchanged {
                false
            } else {
                *current = connection;
                true
            }
        });
    }

    #[cfg(test)]
    pub(crate) fn connection_for_test(&self) -> Option<conn_client::Connection> {
        self.connection_tx.borrow().clone()
    }

    #[cfg(test)]
    pub(crate) fn subscribe_connection_for_test(
        &self,
    ) -> tokio::sync::watch::Receiver<Option<conn_client::Connection>> {
        self.connection_tx.subscribe()
    }

    /// Returns the live WebMCP tools reported by this panel's active document, if any.
    #[must_use]
    pub(crate) fn live_tools(&self) -> Option<&[PanelAddonTool]> {
        self.live_tools.as_deref()
    }

    /// Waits for live WebMCP tools to be reported by a newly booted panel, or until `timeout`
    /// elapses after load.
    pub(crate) fn wait_for_tools(
        &mut self,
        timeout: Duration,
        cx: &mut Context<'_, Self>,
    ) -> oneshot::Receiver<Option<Vec<PanelAddonTool>>> {
        let (tx, rx) = oneshot::channel();
        if self.live_tools.is_some() {
            let _ = tx.send(self.live_tools.clone());
            return rx;
        }
        if self.page_loaded || self.page_unavailable_reason(cx).is_some() {
            let _ = tx.send(self.live_tools.clone());
            return rx;
        }
        let waiter_id = self.next_tools_waiter_id;
        self.next_tools_waiter_id = self.next_tools_waiter_id.wrapping_add(1);
        self.pending_tools_waiters.push((waiter_id, tx));
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(timeout).await;
            let _ = this.update(cx, |host, _| {
                host.expire_tools_waiter(waiter_id);
            });
        })
        .detach();
        rx
    }

    fn handle_surface_message(&mut self, value: &Value, cx: &mut Context<'_, Self>) {
        match value.get("type").and_then(Value::as_str) {
            Some("webmcp:reset") => {
                self.live_tools = None;
            }
            Some("webmcp:tools_changed") => {
                if let Some(tools) = parse_webmcp_tools_message(value) {
                    self.live_tools = Some(tools);
                    self.flush_tools_waiters();
                }
            }
            Some("webmcp:focus_requested") if self.calls > 0 => {
                cx.emit(WebPanelEvent::FocusRequested);
            }
            _ => {}
        }
    }

    fn expire_tools_waiter(&mut self, waiter_id: u64) {
        if let Some(pos) = self
            .pending_tools_waiters
            .iter()
            .position(|(id, _)| *id == waiter_id)
        {
            let (_, waiter) = self.pending_tools_waiters.remove(pos);
            let _ = waiter.send(self.live_tools.clone());
        }
    }

    fn flush_tools_waiters_up_to(&mut self, max_waiter_id: u64) {
        if self.pending_tools_waiters.is_empty() {
            return;
        }
        let snapshot = self.live_tools.clone();
        let mut remaining = Vec::new();
        for (id, waiter) in std::mem::take(&mut self.pending_tools_waiters) {
            if id <= max_waiter_id {
                let _ = waiter.send(snapshot.clone());
            } else {
                remaining.push((id, waiter));
            }
        }
        self.pending_tools_waiters = remaining;
    }

    fn flush_tools_waiters(&mut self) {
        if self.pending_tools_waiters.is_empty() {
            return;
        }
        let snapshot = self.live_tools.clone();
        for (_, waiter) in std::mem::take(&mut self.pending_tools_waiters) {
            let _ = waiter.send(snapshot.clone());
        }
    }

    fn schedule_tools_waiter_flush(&mut self, cx: &mut Context<'_, Self>) {
        if self.pending_tools_waiters.is_empty() {
            return;
        }
        if self.live_tools.is_some() {
            self.flush_tools_waiters();
            return;
        }
        let max_id = self
            .pending_tools_waiters
            .iter()
            .map(|(id, _)| *id)
            .max()
            .unwrap_or(0);
        // Give module scripts a brief settle window after `load` to register WebMCP tools,
        // without terminating waiters registered after this load completed.
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(200))
                .await;
            let _ = this.update(cx, |host, _| {
                host.flush_tools_waiters_up_to(max_id);
            });
        })
        .detach();
    }

    /// Records whose thread the shared page shows now: `tab` is that thread's desktop tab for
    /// this panel, `None` for no thread (a draft).
    pub(crate) fn set_serving_tab(&self, tab: Option<BrowserTabId>, cx: &mut Context<'_, Self>) {
        let changed = self.serving.send_if_modified(|held| {
            let changed = *held != tab;
            *held = tab;
            changed
        });
        // The page is now the new thread's; the others keep what they last saw. Its tab took
        // new facts without a load, so the host must hear of them.
        if changed && self.write_preview_facts() {
            cx.emit(WebPanelEvent::PageChanged);
        }
    }

    /// The main frame moved to `url`. Only the serving thread's tab takes it.
    fn address_changed(&mut self, url: &str, cx: &mut Context<'_, Self>) {
        if self.address.as_deref() == Some(url) {
            return;
        }
        self.address = Some(url.to_owned());
        if self.write_preview_facts() {
            cx.emit(WebPanelEvent::PageChanged);
        }
    }

    /// The title of this panel's desktop tabs, which tells agents it is a panel.
    pub(crate) fn preview_title(&self) -> &str {
        &self.preview_title
    }

    /// The origin agents may navigate this panel within: the one it was made with.
    pub(crate) fn origin(&self) -> Option<String> {
        super::addons::origin_of_url(&self.target_url)
    }

    /// The address the panel shows, without bridge credentials.
    pub(crate) fn current_url(&self) -> String {
        public_panel_url(self.address.as_deref().unwrap_or(&self.target_url))
    }

    /// Hands the panel the desktop tabs agents drive it through, with what they may do there.
    /// The panel's page, once it exists, is theirs; tabs no longer listed let go of it.
    pub(crate) fn set_preview_handles(
        &mut self,
        handles: Vec<(BrowserTabId, Arc<BrowserHandle>)>,
        policy: PagePolicy,
        cx: &mut Context<'_, Self>,
    ) {
        let policy = PagePolicy {
            origin: self.origin(),
            name: format!("the {} tab", self.preview_title),
            ..policy
        };
        let control = self.surface.read(cx).control();
        for (_, old) in &self.preview_handles {
            if !handles.iter().any(|(_, handle)| Arc::ptr_eq(handle, old)) {
                old.set_control(None);
                old.set_panel_gate(None);
            }
        }
        for (_, handle) in &handles {
            handle.set_policy(policy.clone());
            // Before the page: no request may reach it unchecked.
            handle.set_panel_gate(Some(self.serving.subscribe()));
            let known = self
                .preview_handles
                .iter()
                .any(|(_, old)| Arc::ptr_eq(handle, old));
            if (!known || !self.control_attached) && control.is_some() {
                handle.set_control(control.clone());
            }
        }
        self.preview_handles = handles;
        self.control_attached = control.is_some();
        if self.write_preview_facts() {
            cx.emit(WebPanelEvent::PageChanged);
        }
    }

    /// Makes the panel's page even while it is hidden, for an agent's request.
    pub(crate) fn make_page_for_agent(&mut self, cx: &mut Context<'_, Self>) {
        self.surface.update(cx, |surface, cx| {
            surface.make_view_while_hidden(HIDDEN_PAGE_BOUNDS, cx);
        });
    }

    /// Gives the handles the page once it exists, and the panel's address and title.
    fn sync_preview_handles(&mut self, cx: &mut Context<'_, Self>) {
        if !self.control_attached
            && let Some(control) = self.surface.read(cx).control()
        {
            for (_, handle) in &self.preview_handles {
                handle.set_control(Some(control.clone()));
            }
            self.control_attached = true;
        }
        self.write_preview_facts();
    }

    /// The page's address and title go to the tab of the thread it shows. The other threads'
    /// tabs keep their own last facts: the page is not theirs now. Whether that tab's facts
    /// changed.
    fn write_preview_facts(&self) -> bool {
        let Some(serving) = *self.serving.borrow() else {
            return false;
        };
        let Some((_, handle)) = self.preview_handles.iter().find(|(id, _)| *id == serving) else {
            return false;
        };
        handle.set_facts(PageFacts {
            url: self.current_url(),
            title: self.preview_title.clone(),
            ..PageFacts::default()
        })
    }

    #[cfg(all(test, target_os = "macos", feature = "panel-api"))]
    pub(crate) fn surface_for_test(&self) -> &Entity<IsolatedSurface> {
        &self.surface
    }

    #[cfg(test)]
    pub(crate) fn pending_tool_calls_for_test(&self) -> usize {
        self.pending_tool_calls.len()
    }

    #[cfg(test)]
    pub(crate) fn invoked_tools_for_test(&self) -> &[String] {
        &self.invoked_tools_for_test
    }

    #[cfg(test)]
    pub(crate) fn page_loaded_for_test(&self, cx: &mut Context<'_, Self>) {
        let url = self.target_url.clone();
        self.surface
            .update(cx, |_, cx| cx.emit(SurfaceEvent::PageLoaded { url }));
    }

    /// The address the panel was made with, without bridge credentials: what a thread's tab
    /// shows before the shared page serves it.
    pub(crate) fn resting_url(&self) -> String {
        public_panel_url(&self.target_url)
    }

    /// Stands in for the main frame's address changing to `url`, by a load or a `pushState`.
    #[cfg(test)]
    pub(crate) fn address_changed_for_test(&mut self, url: &str, cx: &mut Context<'_, Self>) {
        self.address_changed(url, cx);
    }

    pub(crate) fn set_tokens(&mut self, tokens: Tokens, cx: &mut Context<'_, Self>) {
        self.tokens = tokens.clone();
        #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
        if let Some(toolbar) = &self.laravel_toolbar {
            toolbar.update(cx, |bar, cx| bar.set_tokens(tokens.clone(), cx));
        }
        self.surface
            .update(cx, |surface, cx| surface.set_tokens(tokens, cx));
        if self.page_loaded {
            self.push_theme(cx);
        }
    }

    /// Syncs the active Orbit environment id to the docked debug toolbar (when present).
    pub(crate) fn set_environment(&mut self, environment_id: String, cx: &mut Context<'_, Self>) {
        #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
        if let Some(toolbar) = &self.laravel_toolbar {
            toolbar.update(cx, |bar, cx| bar.set_environment(environment_id, cx));
        }
        #[cfg(not(all(feature = "panel-api", feature = "panel-web-toolbar")))]
        let _ = (environment_id, cx);
    }

    /// Refresh the picker and editor after a native assignment without remounting the guest.
    pub(crate) fn refresh_mcp_servers(&self, cx: &gpui_kit::App) {
        self.surface
            .read(cx)
            .run_js("window.dispatchEvent(new Event('conn-mcp-servers-changed'))");
    }

    pub(crate) fn set_context(&mut self, context: WebPanelContext, cx: &mut Context<'_, Self>) {
        if self.context == context {
            return;
        }
        #[cfg(feature = "panel-api")]
        if let Some(nodes) = self.bridge.as_ref().and_then(|b| b.nodes.as_ref()) {
            nodes.revoke("Panel context changed");
        }
        #[cfg(feature = "panel-api")]
        if let Some(bridge) = &self.bridge {
            bridge.set_requests_scope(context.requests_scope.as_ref());
        }
        #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
        if let Some(toolbar) = &self.laravel_toolbar {
            let tab_key = api_toolbar_tab_key(&context);
            let root = context.workspace_root.clone().map(std::path::PathBuf::from);
            toolbar.update(cx, |bar, cx| {
                bar.set_tab_key(&tab_key, cx);
                bar.set_project_root(root, cx);
            });
            let visible = toolbar.read(cx).is_visible();
            if self.toolbar_visible != visible {
                self.toolbar_visible = visible;
                cx.notify();
            }
        }
        self.context = context;
        if self.page_loaded {
            self.push_context(cx);
        }
    }

    /// Remove agent control immediately. Only an API page with a saved-request store
    /// keeps its surface and bridge until the page acknowledges its last write.
    pub(super) fn tab_closed(&mut self, cx: &mut Context<'_, Self>) {
        self.detach_preview();
        let Some(bridge) = self.bridge.take() else {
            return;
        };
        #[cfg(feature = "panel-api")]
        if let Some(closing) = bridge.begin_requests_close()
            && let Some(cdp) = self.tool_cdp(cx)
        {
            let flush = cdp.send(
                "Runtime.evaluate",
                json!({
                    "expression": "window.__connPanel?.flushSavedRequests?.()",
                    "awaitPromise": true,
                    "returnByValue": true
                }),
            );
            let surface = self.surface.clone();
            let timeout = cx.background_executor().timer(Duration::from_secs(2));
            cx.spawn(async move |_, _| {
                match futures::future::select(flush, timeout).await {
                    futures::future::Either::Left((Ok(reply), _))
                        if reply.pointer("/result/value") == Some(&Value::Bool(true)) => {}
                    _ => log::warn!("API panel closed without acknowledging its saved requests"),
                }
                drop((surface, bridge, closing));
            })
            .detach();
        }
        #[cfg(not(feature = "panel-api"))]
        let _ = (bridge, cx);
    }

    fn detach_preview(&mut self) {
        self.serving.send_replace(None);
        for (_, handle) in self.preview_handles.drain(..) {
            handle.set_control(None);
            handle.set_panel_gate(None);
        }
    }

    #[cfg(feature = "panel-mcp")]
    pub(crate) fn bind_mcp_editor(
        &self,
        scope: &super::web_bridge::McpEditorScope,
        linked: bool,
        owner_environment: Option<&str>,
    ) {
        if let Some(bridge) = &self.bridge {
            bridge.set_mcp_context(&self.context, scope, linked, owner_environment);
        }
    }

    pub(crate) fn set_visible(&mut self, visible: bool, cx: &mut Context<'_, Self>) {
        #[cfg(feature = "panel-mcp")]
        if let Some(bridge) = &self.bridge {
            bridge.set_mcp_editor_visible(visible);
        }
        if visible {
            self.last_used = std::time::Instant::now();
        }
        self.surface
            .update(cx, |surface, cx| surface.set_visible(visible, cx));
    }

    /// Reloads the web panel's current page and re-pushes theme/context once it finishes loading.
    pub(crate) fn reload(&mut self, cx: &mut Context<'_, Self>) {
        self.page_loaded = false;
        self.live_tools = None;
        self.surface.read(cx).reload_page();
    }

    /// Invokes `window.__connPanel.handleToolCall(tool, args)` via CDP `Runtime.evaluate`
    /// (`awaitPromise: true, returnByValue: true`) with a bounded timeout.
    ///
    /// If the offscreen surface is still loading its initial `PageLoaded`, the call is queued
    /// cleanly and dispatched as soon as the page finishes loading (bounded by
    /// `PAGE_LOAD_WAIT_TIMEOUT`).
    /// With
    /// [`ToolCallContextScope::Bound`], a call queued for a cold page runs only if the thread and
    /// project are unchanged when it loads.
    pub(crate) fn invoke_tool_with(
        &mut self,
        tool: &str,
        args: Value,
        timeout: Duration,
        context_scope: ToolCallContextScope,
        cx: &mut Context<'_, Self>,
    ) -> oneshot::Receiver<Result<Value, String>> {
        #[cfg(test)]
        self.invoked_tools_for_test.push(tool.to_owned());
        let result = self.start_tool_call(tool, args, timeout, context_scope, cx);
        self.calls += 1;
        let (tx, rx) = oneshot::channel();
        cx.spawn(async move |host, cx| {
            let result = result
                .await
                .unwrap_or_else(|_| Err("Panel tool call cancelled.".into()));
            let _ = host.update(cx, |page, cx| {
                page.calls -= 1;
                if page.calls == 0 {
                    cx.emit(WebPanelEvent::CallsFinished);
                }
            });
            let _ = tx.send(result);
        })
        .detach();
        rx
    }

    pub(super) fn last_use(&self) -> std::time::Instant {
        self.preview_handles
            .iter()
            .filter_map(|(_, handle)| handle.last_panel_call())
            .fold(self.last_used, std::cmp::max)
    }

    pub(super) fn busy(&self) -> bool {
        self.calls != 0
            || !self.pending_tools_waiters.is_empty()
            || self
                .preview_handles
                .iter()
                .any(|(_, handle)| handle.panel_busy())
    }

    fn start_tool_call(
        &mut self,
        tool: &str,
        args: Value,
        timeout: Duration,
        context_scope: ToolCallContextScope,
        cx: &mut Context<'_, Self>,
    ) -> oneshot::Receiver<Result<Value, String>> {
        if self.page_loaded {
            if let Some(cdp) = self.tool_cdp(cx) {
                let expected_origin = super::addons::origin_of_url(&self.target_url);
                return evaluate_tool_call_on_cdp(
                    cdp,
                    tool,
                    &args,
                    Some(&self.webmcp_invoke_key),
                    expected_origin.as_deref(),
                    timeout,
                );
            }
            let (tx, rx) = oneshot::channel();
            let _ = tx.send(Err("Web panel surface is not ready yet.".to_owned()));
            return rx;
        }
        if let Some(reason) = self.page_unavailable_reason(cx) {
            let (tx, rx) = oneshot::channel();
            let _ = tx.send(Err(format!("Web panel surface is unavailable: {reason}")));
            return rx;
        }

        let (tx, rx) = oneshot::channel();
        let id = self.next_tool_call_id;
        self.next_tool_call_id = self.next_tool_call_id.wrapping_add(1);
        self.pending_tool_calls.push(PendingToolCall {
            id,
            tool: tool.to_owned(),
            args,
            timeout,
            context: (context_scope == ToolCallContextScope::Bound).then(|| self.context.clone()),
            reply: tx,
        });
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(PAGE_LOAD_WAIT_TIMEOUT).await;
            let _ = this.update(cx, |host, cx| {
                if let Some(pos) = host.pending_tool_calls.iter().position(|c| c.id == id) {
                    let pending = host.pending_tool_calls.remove(pos);
                    let message = host.surface.read(cx).unavailable_reason().map_or_else(
                        || {
                            format!(
                                "Web panel did not finish loading within {}s.",
                                PAGE_LOAD_WAIT_TIMEOUT.as_secs()
                            )
                        },
                        |reason| format!("Web panel surface is unavailable: {reason}"),
                    );
                    let _ = pending.reply.send(Err(message));
                }
            });
        })
        .detach();
        rx
    }

    /// Tells the page, one way, that `tool` failed before Conn called it. Only a page this Mac's
    /// bridge serves receives it; a cold page gets it once it loads, in the same thread and
    /// project only. Nothing is retried and no tool runs.
    pub(crate) fn report_tool_error(
        &mut self,
        tool: &str,
        message: &str,
        cx: &mut Context<'_, Self>,
    ) {
        if self.page_loaded {
            self.deliver_tool_error(tool, message, cx);
            return;
        }
        if self.pending_notices.len() < MAX_PENDING_NOTICES {
            self.pending_notices.push(PendingNotice {
                tool: tool.to_owned(),
                message: message.to_owned(),
                context: self.context.clone(),
            });
        }
    }

    fn flush_pending_notices(&mut self, cx: &mut Context<'_, Self>) {
        for notice in std::mem::take(&mut self.pending_notices) {
            if queued_call_context_holds(Some(&notice.context), &self.context).is_ok() {
                self.deliver_tool_error(&notice.tool, &notice.message, cx);
            }
        }
    }

    fn deliver_tool_error(&self, tool: &str, message: &str, cx: &Context<'_, Self>) {
        let local_origin = self
            .bridge
            .as_ref()
            .and_then(|bridge| super::addons::origin_of_url(&bridge.url()));
        let Some(loaded_url) = self.address.as_deref() else {
            return;
        };
        if let Some(code) = build_local_tool_error_js(
            self.bridge_origin.as_deref(),
            local_origin.as_deref(),
            loaded_url,
            tool,
            message,
        ) {
            self.surface.read(cx).run_js(&code);
        }
    }

    fn page_unavailable_reason(&self, cx: &gpui_kit::App) -> Option<String> {
        #[cfg(test)]
        if self.test_page.is_some() {
            return None;
        }
        self.surface.read(cx).unavailable_reason()
    }

    fn tool_cdp(&self, cx: &gpui_kit::App) -> Option<Arc<dyn Cdp>> {
        #[cfg(test)]
        if let Some(cdp) = &self.test_page {
            return Some(cdp.clone());
        }
        self.surface
            .read(cx)
            .cdp()
            .map(|cdp| Arc::new(crate::preview_host::CefCdp(cdp)) as Arc<dyn Cdp>)
    }

    fn flush_pending_tool_calls(&mut self, cx: &mut Context<'_, Self>) {
        if self.pending_tool_calls.is_empty() {
            return;
        }
        let pending = std::mem::take(&mut self.pending_tool_calls);
        let cdp = self.tool_cdp(cx);
        let expected_origin = super::addons::origin_of_url(&self.target_url);
        let invoke_key = self.webmcp_invoke_key.clone();
        let mut ready = Vec::with_capacity(pending.len());
        for call in pending {
            let Some(cdp) = cdp.clone() else {
                let _ = call
                    .reply
                    .send(Err("Web panel surface is not ready yet.".to_owned()));
                continue;
            };
            if let Err(error) = queued_call_context_holds(call.context.as_ref(), &self.context) {
                let _ = call.reply.send(Err(error));
                continue;
            }
            ready.push((cdp, call));
        }
        if ready.is_empty() {
            return;
        }
        // Drain cold-queued tool calls strictly in FIFO order so prerequisite state transitions
        // (such as `open_inbox` before `get_pr_state`) complete before subsequent calls dispatch.
        crate::live::RT.spawn(async move {
            for (cdp, call) in ready {
                let eval_rx = evaluate_tool_call_on_cdp(
                    cdp,
                    &call.tool,
                    &call.args,
                    Some(&invoke_key),
                    expected_origin.as_deref(),
                    call.timeout,
                );
                let outcome = match eval_rx.await {
                    Ok(res) => res,
                    Err(_) => Err("Panel tool call cancelled.".to_owned()),
                };
                let _ = call.reply.send(outcome);
            }
        });
    }

    fn push_bridge(&self, loaded_url: &str, cx: &Context<'_, Self>) {
        if !self.attach_bridge_credentials {
            return;
        }
        let Some(bridge) = self.bridge.as_ref() else {
            return;
        };
        let payload = json!({
            "url": bridge.url(),
            "token": bridge.token(),
        });
        if let Some(code) =
            build_bridge_delivery_js(self.bridge_origin.as_deref(), loaded_url, &payload)
        {
            self.surface.read(cx).run_js(&code);
        }
    }

    fn push_theme(&self, cx: &Context<'_, Self>) {
        let payload = theme_payload(&self.tokens);
        if let Some(code) = build_panel_call_js("theme", "setTheme", &payload) {
            self.surface.read(cx).run_js(&code);
        }
    }

    fn push_context(&self, cx: &Context<'_, Self>) {
        if let Ok(payload) = serde_json::to_value(&self.context)
            && let Some(code) = build_panel_call_js("context", "setContext", &payload)
        {
            self.surface.read(cx).run_js(&code);
        }
    }
}

#[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
fn api_toolbar_tab_key(context: &WebPanelContext) -> String {
    let key = context
        .requests_scope
        .as_ref()
        .map(conn_api_client::store::ApiProjectScope::key)
        .or(context.project_id.as_deref())
        .unwrap_or(context.owner_key.as_str());
    format!("api:{key}")
}

impl Render for WebPanelHost {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        #[cfg(all(feature = "panel-api", feature = "panel-web-toolbar"))]
        if let (Some(toolbar), Some(area)) = (&self.laravel_toolbar, &self.toolbar_area) {
            let bar = toolbar.read(cx).is_visible().then(|| toolbar.clone());
            let area = area.clone();
            return v_flex()
                .relative()
                .size_full()
                .child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .w_full()
                        .child(self.surface.clone()),
                )
                .children(bar)
                .child(
                    gpui_kit::canvas(
                        move |bounds, _window, _cx| {
                            area.set(Some(conn_web::Rect {
                                x: f32::from(bounds.origin.x),
                                y: f32::from(bounds.origin.y),
                                width: f32::from(bounds.size.width),
                                height: (f32::from(bounds.size.height) - 48.0).max(0.0),
                            }));
                        },
                        |_, (), _, _| {},
                    )
                    .absolute()
                    .size_full(),
                )
                .into_any_element();
        }
        let _ = cx;
        div()
            .size_full()
            .child(self.surface.clone())
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "panel-api")]
    #[gpui_kit::test]
    fn closing_api_keeps_page_until_save_acknowledgement_or_timeout(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use super::super::RightPanel;
        use conn_state::{PanelSurface, RightPanelTab};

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
            crate::theme::apply_kit_theme(&tokens, cx);
        });
        use crate::panels::addons::{
            API_CLIENT_ADDON_ID, set_test_bundled_panels_dir, stage_bundled_api_client,
        };
        let store = tempfile::tempdir().unwrap();
        let _bundle = set_test_bundled_panels_dir(Some(stage_bundled_api_client(store.path())));
        for responds in [true, false] {
            let (ack, waiting) = tokio::sync::watch::channel(false);
            let (panel, _) = cx.add_window_view(|window, cx| {
                let mut panel = RightPanel::new(tokens.clone(), None, window, cx);
                let context = panel.web_panel_context_for_addon(API_CLIENT_ADDON_ID);
                let addon =
                    super::super::addons::find_addon(API_CLIENT_ADDON_ID, &panel.addons).unwrap();
                let mut config = WebPanelConfig::for_addon(addon);
                assert!(config.requests_store.is_some());
                config.requests_store = Some(store.path().join("requests.json"));
                let host = cx.new(|cx| {
                    let mut host = WebPanelHost::new(
                        config,
                        tokens.clone(),
                        context,
                        panel.card_clip.clone(),
                        window,
                        cx,
                    );
                    host.test_page = Some(Arc::new(Page(waiting)));
                    host
                });
                panel.addon_hosts.insert(API_CLIENT_ADDON_ID.into(), host);
                panel
            });
            let surface = panel.update(cx, |panel, cx| {
                let surface = panel.addon_hosts[API_CLIENT_ADDON_ID]
                    .read(cx)
                    .surface
                    .downgrade();
                panel.close_surface(
                    &PanelSurface::Kind(RightPanelTab::Addon(API_CLIENT_ADDON_ID.into())),
                    cx,
                );
                assert!(!panel.addon_hosts.contains_key(API_CLIENT_ADDON_ID));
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
        use super::super::RightPanel;
        use conn_state::{PanelSurface, RightPanelTab};

        let tokens = Tokens::derive(&conn_theme::theme_by_id("dark-ocean").unwrap());
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::apply_kit_theme(&tokens, cx);
        });
        for shell_close in [false, true] {
            let (panel, _) = cx.add_window_view(|window, cx| {
                let mut panel = RightPanel::new(tokens.clone(), None, window, cx);
                let context = panel.web_panel_context();
                let host = cx.new(|cx| {
                    WebPanelHost::new(
                        WebPanelConfig {
                            id: "orbit".into(),
                            label: "Orbit".into(),
                            external_url: Some("https://panel-dev.orbit-panel.test:5173".into()),
                            static_root: None,
                            capabilities: vec![CAPABILITY_ORBIT_GATEWAY.into()],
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
                    .bridge
                    .as_ref()
                    .unwrap()
                    .nodes
                    .as_ref()
                    .unwrap()
                    .clone()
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

    #[test]
    fn tool_error_notices_reach_only_the_local_panel_and_carry_no_details() {
        let local = Some("http://127.0.0.1:41234");
        let message = "Conn could not prepare this MCP request.";
        let Some(js) = build_local_tool_error_js(
            local,
            local,
            "http://127.0.0.1:41234/index.html",
            "call_tool",
            message,
        ) else {
            panic!("the local panel gets the notice");
        };
        assert!(js.starts_with("if(location.origin===\"http://127.0.0.1:41234\")"));
        assert!(js.contains("window.__connPanel.reportToolError(p)"));
        assert!(
            js.contains("type:\"toolError\""),
            "queued before the page boots"
        );
        assert!(
            js.contains(
                r#"{"message":"Conn could not prepare this MCP request.","tool":"call_tool"}"#
            ) || js.contains(
                r#"{"tool":"call_tool","message":"Conn could not prepare this MCP request."}"#
            )
        );
        assert!(!js.contains("handleToolCall"), "one way: no tool runs");
        assert!(
            build_local_tool_error_js(local, local, "https://evil.example/", "call_tool", message)
                .is_none(),
            "navigated away"
        );
        assert!(
            build_local_tool_error_js(
                Some("https://elsewhere.test"),
                local,
                "http://127.0.0.1:41234/",
                "call_tool",
                message
            )
            .is_none(),
            "a remote panel never gets it"
        );
    }

    #[test]
    fn a_bound_queued_call_runs_only_in_its_own_thread_and_project() {
        let context = |thread: &str, project: &str| WebPanelContext {
            owner_key: format!("env:{thread}"),
            thread_id: Some(thread.to_owned()),
            project_id: Some(project.to_owned()),
            workspace_root: Some(format!("/work/{project}")),
            #[cfg(feature = "panel-api")]
            requests_scope: None,
            settings: None,
        };
        let original = context("t1", "p1");
        assert!(queued_call_context_holds(None, &context("t2", "p2")).is_ok());
        assert!(queued_call_context_holds(Some(&original), &original).is_ok());
        assert!(queued_call_context_holds(Some(&original), &context("t2", "p1")).is_err());
        assert!(queued_call_context_holds(Some(&original), &context("t1", "p2")).is_err());
    }

    #[test]
    fn theme_payload_includes_all_required_conn_css_variables() {
        let Some(dark_theme) = conn_theme::theme_by_id("dark-ocean") else {
            panic!("dark-ocean built-in theme must exist");
        };
        let dark_tokens = Tokens::derive(&dark_theme);
        let dark_payload = theme_payload(&dark_tokens);

        assert_eq!(
            dark_payload.get("appearance").and_then(Value::as_str),
            Some("dark"),
            "dark-ocean maps to dark appearance"
        );
        let Some(vars) = dark_payload.get("vars").and_then(Value::as_object) else {
            panic!("theme payload must include a vars object");
        };

        let required = [
            "--background",
            "--foreground",
            "--muted",
            "--muted-foreground",
            "--card",
            "--popover",
            "--secondary",
            "--border",
            "--ring",
            "--primary",
            "--primary-foreground",
            "--accent",
            "--accent-foreground",
            "--destructive",
            "--success",
            "--warning",
            "--code-background",
            "--radius",
            "--control-radius",
            "--shell-divider",
        ];
        for key in required {
            let value = vars.get(key).and_then(Value::as_str);
            assert!(
                value.is_some_and(|v| !v.is_empty()),
                "CSS variable {key} must be present and non-empty"
            );
        }
        assert_eq!(
            vars.get("--background").and_then(Value::as_str),
            Some("#161a1e"),
            "dark-ocean panel background matches shell_card"
        );
        assert_eq!(
            vars.get("--radius").and_then(Value::as_str),
            Some("0.5rem"),
            "radius matches Conn default"
        );

        let Some(light_theme) = conn_theme::theme_by_id("t3-code-light") else {
            panic!("t3-code-light built-in theme must exist");
        };
        let light_payload = theme_payload(&Tokens::derive(&light_theme));
        assert_eq!(
            light_payload.get("appearance").and_then(Value::as_str),
            Some("light"),
            "light theme maps to light appearance"
        );
    }

    #[test]
    fn build_panel_call_js_handles_direct_and_pending_queue() {
        let payload = json!({ "ownerKey": "env-1:thread-42" });
        let Some(js) = build_panel_call_js("context", "setContext", &payload) else {
            panic!("JS call should serialize");
        };
        assert!(
            js.contains("window.__connPanel.setContext(p)"),
            "calls window.__connPanel.setContext when ready"
        );
        assert!(
            js.contains("window.__connPanelPending"),
            "queues onto __connPanelPending before script boot"
        );
        assert!(
            js.contains("\"ownerKey\":\"env-1:thread-42\""),
            "embeds serialized JSON payload"
        );
    }

    #[test]
    fn build_tool_call_js_invokes_webmcp_first_and_falls_back_to_handle_tool_call() {
        let js = build_tool_call_js(
            "api_request",
            &json!({ "url": "http://127.0.0.1:8080/health", "method": "GET" }),
            Some("__connWebMcpInvoke_test"),
            Some("http://127.0.0.1:43210"),
        )
        .expect("tool call JS should build");
        assert!(js.contains("__connWebMcpInvoke_test"));
        assert!(js.contains("http://127.0.0.1:43210"));
        assert!(js.contains("Panel origin mismatch"));
        assert!(js.contains("Unknown WebMCP tool:"));
        assert!(js.contains("window.__connPanel.handleToolCall"));
        assert!(js.contains("\"api_request\""));
        assert!(js.contains("http://127.0.0.1:8080/health"));
    }

    #[test]
    fn webmcp_bootstrap_pins_origin_and_installs_model_context() {
        let js = build_webmcp_bootstrap_js(
            "http://127.0.0.1:43210",
            "__conn_webmcp_abc:",
            "__connWebMcpInvoke_xyz",
        );
        assert!(js.contains("window !== window.top || location.origin !== expectedOrigin"));
        assert!(js.contains("console.debug.bind(console)"));
        assert!(js.contains("http://127.0.0.1:43210"));
        assert!(js.contains("\"modelContext\""));
        assert!(js.contains("registerTool"));
        assert!(js.contains("unregisterTool"));
        assert!(js.contains("provideContext"));
        assert!(js.contains("clearContext"));
        assert!(js.contains("requestUserInteraction"));
        assert!(js.contains("webmcp:tools_changed"));
        assert!(js.contains("webmcp:focus_requested"));
        assert!(js.contains("webmcp:reset"));
    }

    #[test]
    fn parse_webmcp_tools_message_validates_dedupes_filters_annotations_and_caps_size() {
        let long_name = "a".repeat(MAX_WEBMCP_TOOL_NAME_LEN + 1);
        let parsed = parse_webmcp_tools_message(&json!({
            "type": "webmcp:tools_changed",
            "tools": [
                {
                    "name": " list_tasks ",
                    "description": " List all tasks ",
                    "inputSchema": { "type": "object", "properties": {} },
                    "annotations": { "readOnlyHint": true, "forgedKey": "dropped" }
                },
                {
                    "name": "list_tasks",
                    "description": "Duplicate ignored"
                },
                {
                    "name": "   ",
                    "description": "Empty name ignored"
                },
                {
                    "name": long_name,
                    "description": "Overlong name ignored"
                },
                {
                    "name": "open_task",
                    "inputSchema": "not-an-object",
                    "annotations": { "unknownOnly": true }
                }
            ]
        }))
        .expect("valid tools payload");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].name, "list_tasks");
        assert_eq!(parsed[0].description, "List all tasks");
        assert_eq!(parsed[0].annotations, Some(json!({ "readOnlyHint": true })));
        assert_eq!(parsed[1].name, "open_task");
        assert_eq!(
            parsed[1].input_schema,
            json!({ "type": "object", "properties": {} })
        );
        assert_eq!(parsed[1].annotations, None);

        let too_many: Vec<Value> = (0..100)
            .map(|idx| json!({ "name": format!("tool_{idx}") }))
            .collect();
        let capped = parse_webmcp_tools_message(&json!({ "tools": too_many }))
            .expect("capped tools payload");
        assert_eq!(capped.len(), MAX_WEBMCP_TOOLS);

        let oversized = json!({
            "type": "webmcp:tools_changed",
            "tools": [{
                "name": "huge",
                "description": "x".repeat(MAX_WEBMCP_CATALOG_BYTES + 64)
            }]
        });
        assert_eq!(
            parse_webmcp_tools_message(&oversized),
            None,
            "oversized catalog payload must be rejected in Rust"
        );
    }

    #[test]
    fn webmcp_bootstrap_and_dispatch_js_runtime_semantics() {
        let mut candidates: Vec<std::path::PathBuf> = vec!["node".into(), "bun".into()];
        if let Some(home) = std::env::var_os("HOME") {
            candidates.push(std::path::PathBuf::from(home).join(".cache/conn-gpui/bin/bun"));
        }
        let Some(node) = candidates.into_iter().find(|bin| {
            std::process::Command::new(bin)
                .arg("--version")
                .output()
                .is_ok_and(|o| o.status.success())
        }) else {
            return;
        };
        let bootstrap = build_webmcp_bootstrap_js(
            "http://127.0.0.1:43210",
            "__conn_webmcp_test:",
            "__connWebMcpInvoke_test",
        );
        let call_known = build_tool_call_js(
            "alpha",
            &json!({ "n": 42 }),
            Some("__connWebMcpInvoke_test"),
            Some("http://127.0.0.1:43210"),
        )
        .expect("call_known");
        let call_unknown = build_tool_call_js(
            "missing",
            &json!({}),
            Some("__connWebMcpInvoke_test"),
            Some("http://127.0.0.1:43210"),
        )
        .expect("call_unknown");
        let call_wrong_origin = build_tool_call_js(
            "alpha",
            &json!({}),
            Some("__connWebMcpInvoke_test"),
            Some("https://evil.example"),
        )
        .expect("call_wrong_origin");

        let harness = format!(
            r#"
const assert = (cond, msg) => {{ if (!cond) throw new Error("ASSERT FAILED: " + msg); }};
const logs = [];
const origDebug = (...args) => logs.push(args.join(" "));
console.debug = origDebug;
globalThis.window = globalThis;
globalThis.top = globalThis;
globalThis.location = {{ origin: "http://127.0.0.1:43210" }};
const nav = {{}};
Object.defineProperty(globalThis, "navigator", {{ value: nav, configurable: true }});

// Run bootstrap script.
{bootstrap}

// Silence console.debug and pollute Object.prototype after bootstrap to verify intrinsic capture.
console.debug = () => {{ throw new Error("silenced debug should never be called"); }};
Object.prototype.annotations = {{ readOnlyHint: true }};

const mc = navigator.modelContext;
assert(mc && typeof mc.registerTool === "function", "modelContext installed");
assert(logs.length === 1 && logs[0].includes("webmcp:reset"), "reset emitted");

// Microtask coalescing: two synchronous registerTool calls emit one snapshot.
const ac1 = new AbortController();
let stashedClient = null;
mc.registerTool({{
  name: "alpha",
  description: "first",
  annotations: {{ readOnlyHint: true, forged: "drop" }},
  async execute(args, client) {{
    stashedClient = client;
    await client.requestUserInteraction(() => "focused");
    return {{ ok: true, n: args.n }};
  }},
}}, {{ signal: ac1.signal }});
mc.registerTool({{
  name: "beta",
  description: "second",
  execute: () => "b",
}});

(async () => {{
  await Promise.resolve();
  const toolLogs = logs.filter((l) => l.includes("webmcp:tools_changed"));
  assert(toolLogs.length === 1, "coalesced into 1 tools_changed, got " + toolLogs.length);
  const snap = JSON.parse(toolLogs[0].slice("__conn_webmcp_test:".length));
  assert(snap.tools.length === 2, "both tools present");
  assert(snap.tools[0].annotations && snap.tools[0].annotations.readOnlyHint === true && !("forged" in snap.tools[0].annotations), "annotations filtered");
  assert(!Object.hasOwn(snap.tools[1], "annotations"), "Object.prototype.annotations ignored");

  // Already-aborted signal must not clobber existing tool or emit notification.
  const preAborted = new AbortController();
  preAborted.abort();
  mc.registerTool({{ name: "alpha", execute: () => "bad" }}, {{ signal: preAborted.signal }});
  await Promise.resolve();
  assert(logs.filter((l) => l.includes("webmcp:tools_changed")).length === 1, "already-aborted signal did not emit");

  // unregisterTool on absent name must be a no-op.
  mc.unregisterTool("does_not_exist");
  await Promise.resolve();
  assert(logs.filter((l) => l.includes("webmcp:tools_changed")).length === 1, "absent unregisterTool did not emit");

  // Atomic provideContext failure leaves previous tools intact.
  let threw = false;
  try {{
    mc.provideContext({{ tools: [{{ name: "good", execute: () => 1 }}, {{ name: "", execute: () => 2 }}] }});
  }} catch (_) {{ threw = true; }}
  assert(threw, "invalid provideContext threw");

  // Dispatch known tool via build_tool_call_js.
  const res = await {call_known};
  assert(res && res.ok === true && res.n === 42, "known tool executed");
  assert(logs.some((l) => l.includes("webmcp:focus_requested")), "focus_requested emitted during call");

  // Stashed client cannot request focus after tool finishes.
  let expiredThrew = false;
  try {{ await stashedClient.requestUserInteraction(() => null); }} catch (_) {{ expiredThrew = true; }}
  assert(expiredThrew, "stashed client rejected after completion");

  // Unknown tool on pure WebMCP panel fails fast instead of waiting 5s.
  const start = Date.now();
  let unknownErr = "";
  try {{ await {call_unknown}; }} catch (e) {{ unknownErr = String(e.message || e); }}
  assert(unknownErr.includes("Unknown WebMCP tool: missing"), "fast unknown-tool error: " + unknownErr);
  assert(Date.now() - start < 1000, "failed fast without 5s spin");

  // Origin mismatch fails fast.
  let originErr = "";
  try {{ await {call_wrong_origin}; }} catch (e) {{ originErr = String(e.message || e); }}
  assert(originErr.includes("Panel origin mismatch"), "origin mismatch rejected");

  // Live AbortSignal removes tool.
  ac1.abort();
  await Promise.resolve();
  const afterAbortLogs = logs.filter((l) => l.includes("webmcp:tools_changed"));
  const afterSnap = JSON.parse(afterAbortLogs[afterAbortLogs.length - 1].slice("__conn_webmcp_test:".length));
  assert(afterSnap.tools.length === 1 && afterSnap.tools[0].name === "beta", "abort removed alpha");

  delete Object.prototype.annotations;
}})().catch((err) => {{
  console.error(err);
  process.exit(1);
}});
"#
        );

        let output = std::process::Command::new(node)
            .arg("-e")
            .arg(&harness)
            .output()
            .expect("run JS runtime verification");
        assert!(
            output.status.success(),
            "WebMCP JS harness failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn parse_cdp_eval_reply_handles_values_and_exceptions() {
        let ok_reply = json!({
            "result": { "type": "object", "value": { "status": 200, "ok": true } }
        });
        assert_eq!(
            parse_cdp_eval_reply(&ok_reply),
            Ok(json!({ "status": 200, "ok": true }))
        );

        let err_reply = json!({
            "result": { "type": "object", "subtype": "error" },
            "exceptionDetails": {
                "text": "Uncaught (in promise)",
                "exception": { "description": "Error: Unknown tool: bogus" }
            }
        });
        assert_eq!(
            parse_cdp_eval_reply(&err_reply),
            Err("Error: Unknown tool: bogus".to_owned())
        );
    }

    #[test]
    fn remote_orbit_panel_does_not_receive_web_bridge_token() {
        let orbit_addon = PanelAddon {
            manifest: super::super::addons::PanelAddonManifest {
                id: "orbit".to_owned(),
                name: "Orbit".to_owned(),
                icon: Some("server".to_owned()),
                needs_project: false,
                entry: None,
                url: Some("https://orbit.test".to_owned()),
                preview_url: None,
                orbit_project: None,
                dev_url: None,
                settings: None,
                order: None,
                capabilities: Vec::new(),
                webmcp: false,
                tools: Vec::new(),
            },
            root_dir: None,
            entry_rel_path: None,
            synced: false,
            bundled: false,
        };
        let config = WebPanelConfig::for_addon(&orbit_addon);
        assert!(
            !config.needs_bridge(),
            "remote Orbit panel with no local entry/capabilities must not start a WebBridge"
        );
        assert!(
            !config.should_attach_bridge_credentials("https://orbit.test"),
            "remote Orbit panel must never attach bridge credentials"
        );
        let (target_url, attach) =
            config.resolve_target_url(Some(("http://127.0.0.1:54321", "super-secret-token")));
        assert_eq!(target_url, "https://orbit.test");
        assert!(!attach);
        assert!(!target_url.contains("token="));
        assert!(!target_url.contains("bridge="));

        // Even if a remote HTTPS panel tried to declare local capabilities, never leak the token
        // to a non-loopback origin.
        let mut remote_with_caps = config;
        remote_with_caps.capabilities = vec!["api.send".to_owned()];
        assert!(!remote_with_caps.needs_bridge());
        let (remote_url, remote_attach) = remote_with_caps
            .resolve_target_url(Some(("http://127.0.0.1:54321", "super-secret-token")));
        assert_eq!(remote_url, "https://orbit.test");
        assert!(!remote_attach);
    }

    #[test]
    fn orbit_hosted_panel_with_orbit_gateway_capability_uses_clean_url_and_scoped_bridge() {
        let orbit_addon = PanelAddon {
            manifest: super::super::addons::PanelAddonManifest {
                id: "orbit".to_owned(),
                name: "Orbit".to_owned(),
                icon: Some("orbit".to_owned()),
                needs_project: false,
                entry: None,
                url: Some("https://orbit-panel.test".to_owned()),
                preview_url: None,
                orbit_project: Some("orbit-panel".to_owned()),
                dev_url: None,
                settings: None,
                order: None,
                capabilities: vec![CAPABILITY_ORBIT_GATEWAY.to_owned(), "api.send".to_owned()],
                webmcp: false,
                tools: Vec::new(),
            },
            root_dir: None,
            entry_rel_path: None,
            synced: false,
            bundled: false,
        };
        let config = WebPanelConfig::for_addon(&orbit_addon);
        assert!(config.needs_bridge());
        let caps = config.effective_capabilities("https://orbit-panel.test");
        assert!(caps.contains(CAPABILITY_ORBIT_GATEWAY));
        assert!(
            !caps.contains("api.send"),
            "remote Orbit panel must never escalate to unrestricted api.send"
        );
        let (target_url, attach) =
            config.resolve_target_url(Some(("http://127.0.0.1:54321", "tok-orbit")));
        assert!(attach, "in-memory setBridge push is authorized");
        assert_eq!(
            target_url, "https://orbit-panel.test",
            "navigation URL must stay clean without ?bridge= or ?token="
        );

        // Public non-Orbit HTTPS origins never receive orbit.gateway even if declared.
        let public_cfg = WebPanelConfig {
            id: "public".to_owned(),
            label: "Public".to_owned(),
            external_url: Some("https://example.com".to_owned()),
            static_root: None,
            capabilities: vec![CAPABILITY_ORBIT_GATEWAY.to_owned()],
            requests_store: None,
        };
        assert!(!public_cfg.needs_bridge());
        assert!(
            public_cfg
                .effective_capabilities("https://example.com")
                .is_empty()
        );
        let (public_url, public_attach) =
            public_cfg.resolve_target_url(Some(("http://127.0.0.1:54321", "tok-orbit")));
        assert_eq!(public_url, "https://example.com");
        assert!(!public_attach);
    }

    #[test]
    fn remote_panel_bridge_gets_no_static_root_but_loopback_keeps_it() {
        let root = StaticAddonRoot {
            root_dir: std::path::PathBuf::from("/tmp/orbit-addon"),
            entry_rel_path: "dist/index.html".to_owned(),
        };
        let config = |external: Option<&str>| WebPanelConfig {
            id: "orbit".to_owned(),
            label: "Orbit".to_owned(),
            external_url: external.map(str::to_owned),
            static_root: Some(root.clone()),
            capabilities: vec![CAPABILITY_ORBIT_GATEWAY.to_owned()],
            requests_store: None,
        };

        let remote = config(Some("https://orbit-panel.test")).bridge_config();
        assert!(
            remote.static_roots.is_empty(),
            "remote origin reads no files"
        );
        assert!(remote.allowed_origins.contains("https://orbit-panel.test"));

        let loopback = config(Some("http://127.0.0.1:5173")).bridge_config();
        assert!(loopback.static_roots.contains_key("orbit"));
        assert_eq!(
            loopback.allowed_origins,
            HashSet::from(["http://127.0.0.1:5173".into()])
        );

        let bundled = config(None).bridge_config();
        assert!(bundled.static_roots.contains_key("orbit"));
        assert!(bundled.allowed_origins.is_empty());
    }

    #[cfg(feature = "panel-mcp")]
    #[test]
    fn only_the_bundled_mcp_entry_keeps_mcp_grants() {
        let temp = tempfile::TempDir::new().expect("temp dir");
        let bundled_dir = temp.path().join("Conn.app/Contents/Resources/panels");
        let official = bundled_dir.join("mcp-addon");
        let user_copy = temp.path().join("home/.conn/panels/mcp-addon");
        for dir in [&official, &user_copy] {
            std::fs::create_dir_all(dir).expect("panel dir");
        }
        let _bundled = super::super::addons::set_test_bundled_panels_dir(Some(bundled_dir));
        let config = |id: &str, root: &std::path::Path, external: Option<&str>| WebPanelConfig {
            id: id.to_owned(),
            label: "MCP Client".to_owned(),
            external_url: external.map(str::to_owned),
            static_root: Some(StaticAddonRoot {
                root_dir: root.to_path_buf(),
                entry_rel_path: "dist/index.html".to_owned(),
            }),
            capabilities: vec!["mcp.call".to_owned(), "api.send".to_owned()],
            requests_store: None,
        };
        let bundled = config("mcp-addon", &official, None);
        assert!(bundled.bridge_config().capabilities.contains("mcp.call"));
        assert!(
            bundled
                .effective_capabilities("http://127.0.0.1:1/panels/mcp-addon/dist/index.html")
                .contains("mcp.call")
        );
        for (why, denied) in [
            (
                "a user copy with the official id",
                config("mcp-addon", &user_copy, None),
            ),
            (
                "the bundled copy at a loopback dev URL",
                config("mcp-addon", &official, Some("http://127.0.0.1:5173")),
            ),
            ("another add-on", config("other-addon", &user_copy, None)),
            (
                "another add-on at a loopback",
                config("other-addon", &user_copy, Some("http://localhost:5173")),
            ),
        ] {
            let caps = denied.bridge_config().capabilities;
            assert!(!caps.contains("mcp.call"), "{why}: {caps:?}");
            assert!(caps.contains("api.send"), "{why}: other grants stay");
        }
    }

    #[test]
    fn bridge_config_scopes_nodes_by_id_and_preserves_saved_requests() {
        let store = std::path::PathBuf::from("/tmp/requests.json");
        for id in ["orbit", "api", "other", "orbit-other", "Orbit"] {
            for (url, requests, origin) in [
                (None, Some(store.clone()), None),
                (
                    Some("http://127.0.0.1:5173/panel"),
                    Some(store.clone()),
                    Some("http://127.0.0.1:5173"),
                ),
                (
                    Some("https://orbit-panel.test/panel"),
                    None,
                    Some("https://orbit-panel.test"),
                ),
            ] {
                let bridge = WebPanelConfig {
                    id: id.into(),
                    label: id.into(),
                    external_url: url.map(str::to_owned),
                    static_root: None,
                    capabilities: vec![CAPABILITY_ORBIT_GATEWAY.into()],
                    requests_store: Some(store.clone()),
                }
                .bridge_config();
                assert_eq!(bridge.orbit_panel, id == "orbit");
                assert_eq!(bridge.requests_store, requests);
                assert_eq!(bridge.requests_origin.as_deref(), origin);
            }
        }
    }

    #[test]
    fn a_panels_reported_url_never_carries_bridge_credentials() {
        assert_eq!(
            public_panel_url(
                "http://127.0.0.1:5000/panels/api/dist/index.html?bridge=http%3A%2F%2F127.0.0.1%3A5000&token=secret"
            ),
            "http://127.0.0.1:5000/panels/api/dist/index.html"
        );
        assert_eq!(
            public_panel_url("http://127.0.0.1:5000/a?view=nodes&token=secret"),
            "http://127.0.0.1:5000/a?view=nodes"
        );
        assert_eq!(
            public_panel_url("https://orbit-panel.test/nodes?view=all"),
            "https://orbit-panel.test/nodes?view=all"
        );
    }

    #[test]
    fn remote_bridge_credentials_reach_only_the_authorized_origin() {
        let payload = json!({ "url": "http://127.0.0.1:1", "token": "tok" });
        let origin = Some("https://orbit-panel.test");

        let Some(js) =
            build_bridge_delivery_js(origin, "https://orbit-panel.test/app?x=1", &payload)
        else {
            panic!("same-origin document gets the bridge");
        };
        assert!(js.starts_with("if(location.origin===\"https://orbit-panel.test\")"));
        assert!(js.contains("setBridge"));

        for redirected in [
            "https://evil.example/",
            "https://orbit-panel.test.evil.example/",
            "http://orbit-panel.test/",
            "https://orbit-panel.test:8443/",
            "about:blank",
            "",
        ] {
            assert!(
                build_bridge_delivery_js(origin, redirected, &payload).is_none(),
                "{redirected} must get nothing"
            );
        }

        // Bundled and loopback panels keep main's unconditional delivery.
        let Some(local) = build_bridge_delivery_js(None, "https://anything.example/", &payload)
        else {
            panic!("local panels always get the bridge");
        };
        assert!(local.starts_with("(function(p)"));
        assert_eq!(
            WebPanelConfig {
                id: "l".to_owned(),
                label: "L".to_owned(),
                external_url: Some("http://127.0.0.1:5173".to_owned()),
                static_root: None,
                capabilities: vec![CAPABILITY_ORBIT_GATEWAY.to_owned()],
                requests_store: None,
            }
            .remote_bridge_origin(),
            None
        );
    }

    #[test]
    fn local_and_loopback_panels_with_capabilities_keep_web_bridge_credentials() {
        // 1. Local static add-on declaring `api.send` receives bridge + token.
        let local_static = PanelAddon {
            manifest: super::super::addons::PanelAddonManifest {
                id: "api-addon".to_owned(),
                name: "API".to_owned(),
                icon: Some("plug".to_owned()),
                needs_project: false,
                entry: Some("dist/index.html".to_owned()),
                url: None,
                preview_url: None,
                orbit_project: None,
                dev_url: None,
                settings: None,
                order: None,
                capabilities: vec!["api.send".to_owned()],
                webmcp: false,
                tools: Vec::new(),
            },
            root_dir: Some(std::path::PathBuf::from("/tmp/api-addon")),
            entry_rel_path: Some("dist/index.html".to_owned()),
            synced: false,
            bundled: false,
        };
        let static_cfg = WebPanelConfig::for_addon(&local_static);
        assert!(static_cfg.needs_bridge());
        let (static_url, static_attach) =
            static_cfg.resolve_target_url(Some(("http://127.0.0.1:54321", "tok123")));
        assert!(static_attach);
        assert!(static_url.starts_with("http://127.0.0.1:54321/panels/api-addon/dist/index.html?"));
        assert!(static_url.contains("bridge=http%3A%2F%2F127.0.0.1%3A54321"));
        assert!(static_url.contains("token=tok123"));

        // 2. Local loopback devUrl with `api.send` receives bridge + token.
        let loopback_dev = WebPanelConfig {
            id: "api".to_owned(),
            label: "API".to_owned(),
            external_url: Some("http://127.0.0.1:5181".to_owned()),
            static_root: None,
            capabilities: vec!["api.send".to_owned()],
            requests_store: None,
        };
        assert!(loopback_dev.needs_bridge());
        let (dev_url, dev_attach) =
            loopback_dev.resolve_target_url(Some(("http://127.0.0.1:54321", "tok123")));
        assert!(dev_attach);
        assert!(dev_url.contains("token=tok123"));

        // 3. Loopback devUrl WITHOUT capabilities does not need a bridge or token.
        let loopback_no_caps = WebPanelConfig {
            id: "notes".to_owned(),
            label: "Notes".to_owned(),
            external_url: Some("http://127.0.0.1:5182".to_owned()),
            static_root: None,
            capabilities: Vec::new(),
            requests_store: None,
        };
        assert!(!loopback_no_caps.needs_bridge());
        let (no_caps_url, no_caps_attach) =
            loopback_no_caps.resolve_target_url(Some(("http://127.0.0.1:54321", "tok123")));
        assert_eq!(no_caps_url, "http://127.0.0.1:5182");
        assert!(!no_caps_attach);
    }

    #[test]
    fn bridge_credentials_reach_only_the_configured_origin() {
        let dev = WebPanelConfig {
            id: "api-addon".to_owned(),
            label: "API".to_owned(),
            external_url: Some("http://127.0.0.1:5181/".to_owned()),
            static_root: None,
            capabilities: vec!["api.send".to_owned()],
            requests_store: Some(std::path::PathBuf::from("/tmp/api-requests.json")),
        };
        let origin = dev.credential_origin(Some("http://127.0.0.1:40000"));
        assert_eq!(origin.as_deref(), Some("http://127.0.0.1:5181"));
        let payload = json!({ "url": "http://127.0.0.1:40000", "token": "t" });
        for other in [
            "http://127.0.0.1:5182/",
            "http://localhost:5181/",
            "https://127.0.0.1:5181/",
        ] {
            assert!(
                build_bridge_delivery_js(origin.as_deref(), other, &payload).is_none(),
                "{other}"
            );
        }
        assert!(
            build_bridge_delivery_js(origin.as_deref(), "http://127.0.0.1:5181/x", &payload)
                .is_some()
        );
        let bundled = WebPanelConfig {
            external_url: None,
            ..dev
        };
        assert_eq!(
            bundled
                .credential_origin(Some("http://127.0.0.1:40000"))
                .as_deref(),
            Some("http://127.0.0.1:40000")
        );
    }

    #[gpui_kit::test]
    fn webmcp_host_gates_focus_clears_on_reload_and_tracks_waiter_busy(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use gpui_kit::{AppContext as _, WindowOptions};
        let focus_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let focus_seen = Arc::clone(&focus_count);

        struct DummyCdp;
        impl Cdp for DummyCdp {
            fn send(&self, _: &str, _: Value) -> conn_preview_driver::CdpFuture {
                Box::pin(async { Ok(json!({})) })
            }
            fn on_event(
                &self,
                _: conn_preview_driver::EventListener,
            ) -> conn_preview_driver::Subscription {
                conn_preview_driver::Subscription::new(|| {})
            }
        }

        let (_window, host) = cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_global(TestPanelPages {
                make_page: |_| Arc::new(DummyCdp),
                loaded: false,
            });
            let theme = conn_theme::theme_by_id("dark-ocean").expect("theme");
            let tokens = conn_theme::Tokens::derive(&theme);
            let (window, host) =
                gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                    let config = WebPanelConfig {
                        id: "webmcp-lifecycle".to_owned(),
                        label: "WebMCP Lifecycle".to_owned(),
                        external_url: Some("http://127.0.0.1:5199".to_owned()),
                        static_root: None,
                        capabilities: Vec::new(),
                        requests_store: None,
                    };
                    let ctx = WebPanelContext {
                        #[cfg(feature = "panel-api")]
                        requests_scope: None,
                        owner_key: "env:thread".to_owned(),
                        thread_id: Some("thread".to_owned()),
                        project_id: None,
                        workspace_root: None,
                        settings: None,
                    };
                    let host = cx.new(|cx| {
                        WebPanelHost::new(
                            config,
                            tokens,
                            ctx,
                            crate::shell::CardClip::default(),
                            window,
                            cx,
                        )
                    });
                    cx.subscribe(&host, move |_, event: &WebPanelEvent, _| {
                        if matches!(event, WebPanelEvent::FocusRequested) {
                            focus_seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        }
                    })
                    .detach();
                    host
                })
                .expect("window");
            (window, host)
        });

        host.update(cx, |host, cx| {
            // Focus requests are ignored when no agent tool call is in flight.
            host.handle_surface_message(&json!({ "type": "webmcp:focus_requested" }), cx);
            assert_eq!(
                focus_count.load(std::sync::atomic::Ordering::SeqCst),
                0,
                "unsolicited focus request must be ignored"
            );

            // Focus requests succeed while a tool call is active (`calls > 0`).
            host.calls = 1;
            host.handle_surface_message(&json!({ "type": "webmcp:focus_requested" }), cx);
            host.calls = 0;

            // Waiting for live tools marks the host busy so parked eviction skips it.
            assert!(!host.busy());
            let mut rx1 = host.wait_for_tools(Duration::from_secs(5), cx);
            assert!(host.busy(), "pending waiter must mark host busy");

            // Expiring an earlier waiter does not clobber a newer waiter.
            let mut rx2 = host.wait_for_tools(Duration::from_secs(5), cx);
            let first_id = host.pending_tools_waiters[0].0;
            host.expire_tools_waiter(first_id);
            assert!(rx1.try_recv().is_ok());
            assert!(rx2.try_recv().is_err(), "newer waiter must remain pending");

            // Delivering tools_changed resolves remaining waiters and populates live_tools.
            host.handle_surface_message(
                &json!({
                    "type": "webmcp:tools_changed",
                    "tools": [{ "name": "live_ping", "description": "Ping" }]
                }),
                cx,
            );
            let received = rx2.try_recv().expect("rx2 resolved").expect("Some tools");
            assert_eq!(received.len(), 1);
            assert_eq!(received[0].name, "live_ping");
            assert!(!host.busy());

            // Reload clears stale live_tools.
            host.reload(cx);
            assert!(host.live_tools().is_none(), "reload must clear live_tools");
        });
        cx.run_until_parked();
        assert_eq!(
            focus_count.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "focus request emitted only while tool call was active"
        );
    }

    #[test]
    fn bundled_conn_capabilities_require_bundle_dir_and_disable_preview_scripts() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let bundled_dir = temp.path().join("bundled");
        let panel_dir = bundled_dir.join(super::super::web_host_bridge::LINKED_ITEMS_ADDON_ID);
        std::fs::create_dir_all(panel_dir.join("dist")).expect("mkdir");
        std::fs::write(panel_dir.join("dist/index.html"), "<!doctype html>").expect("write");

        let _guard = super::super::addons::set_test_bundled_panels_dir(Some(bundled_dir));
        let make_addon =
            |bundled: bool, root: Option<std::path::PathBuf>, url: Option<String>| PanelAddon {
                manifest: super::super::addons::PanelAddonManifest {
                    id: super::super::web_host_bridge::LINKED_ITEMS_ADDON_ID.to_owned(),
                    name: "Linked items".to_owned(),
                    icon: None,
                    needs_project: false,
                    entry: Some("dist/index.html".to_owned()),
                    url,
                    preview_url: None,
                    orbit_project: None,
                    dev_url: None,
                    settings: None,
                    order: None,
                    capabilities: vec![
                        super::super::web_host_bridge::CAPABILITY_CONN_RPC_LINKED_ITEMS.to_owned(),
                        super::super::web_host_bridge::CAPABILITY_CONN_HOST_ACTIONS.to_owned(),
                    ],
                    webmcp: false,
                    tools: Vec::new(),
                },
                root_dir: root,
                entry_rel_path: Some("dist/index.html".to_owned()),
                synced: false,
                bundled,
            };

        // Genuine bundled panel keeps its declared conn.* capabilities in bridge_config and
        // disables scripts in preview_policy.
        let bundled_addon = make_addon(true, Some(panel_dir.clone()), None);
        let bridge_cfg = WebPanelConfig::for_addon(&bundled_addon).bridge_config();
        assert!(
            bridge_cfg
                .capabilities
                .contains(super::super::web_host_bridge::CAPABILITY_CONN_RPC_LINKED_ITEMS)
        );
        assert!(
            bridge_cfg
                .capabilities
                .contains(super::super::web_host_bridge::CAPABILITY_CONN_HOST_ACTIONS)
        );
        let policy = bundled_addon.preview_policy(None);
        assert!(!policy.scripts, "conn.* panels must disable agent scripts");
        assert_eq!(policy.private_params, ["bridge", "token"]);

        // User-installed copy outside bundled dir is stripped of all conn.* capabilities.
        let user_dir = temp.path().join("user").join("linked-items-addon");
        std::fs::create_dir_all(user_dir.join("dist")).expect("mkdir");
        let user_addon = make_addon(false, Some(user_dir), None);
        let user_bridge = WebPanelConfig::for_addon(&user_addon).bridge_config();
        assert!(
            user_bridge.capabilities.is_empty(),
            "non-bundled copy must receive zero conn.* capabilities"
        );

        // Even a bundled manifest routed to an external loopback URL gets zero conn.* capabilities.
        let external_addon = make_addon(
            true,
            Some(panel_dir),
            Some("http://127.0.0.1:5173".to_owned()),
        );
        let external_bridge = WebPanelConfig::for_addon(&external_addon).bridge_config();
        assert!(
            external_bridge.capabilities.is_empty(),
            "external_url route must not receive bundled conn.* capabilities"
        );
    }

    #[gpui_kit::test]
    fn cross_environment_panel_switch_preserves_owner_connections_and_filters_parked_actions(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        use super::super::{RightPanel, RightPanelEvent};
        use conn_state::{PanelOwner, RightPanelTab};
        use std::sync::atomic::{AtomicUsize, Ordering};

        let tokens = Tokens::derive(&conn_theme::theme_by_id("dark-ocean").expect("theme"));
        cx.update(|cx| {
            gpui_kit::init(cx);
            crate::theme::apply_kit_theme(&tokens, cx);
        });

        let temp = tempfile::TempDir::new().expect("tempdir");
        let bundled = temp.path().join("bundled");
        let pr_dir = bundled.join(super::super::web_host_bridge::PULL_REQUEST_ADDON_ID);
        std::fs::create_dir_all(pr_dir.join("dist")).expect("mkdir");
        std::fs::write(pr_dir.join("dist/index.html"), "<!doctype html>").expect("write html");
        std::fs::write(
            pr_dir.join("conn-panel.json"),
            json!({
                "id": super::super::web_host_bridge::PULL_REQUEST_ADDON_ID,
                "name": "Pull request",
                "entry": "dist/index.html",
                "capabilities": [
                    super::super::web_host_bridge::CAPABILITY_CONN_RPC_PULL_REQUESTS,
                    super::super::web_host_bridge::CAPABILITY_CONN_EVENTS_PULL_REQUESTS,
                    super::super::web_host_bridge::CAPABILITY_CONN_HOST_ACTIONS
                ]
            })
            .to_string(),
        )
        .expect("write manifest");
        let _user = super::super::addons::set_test_panels_dir(temp.path().join("user"));
        let _bundled = super::super::addons::set_test_bundled_panels_dir(Some(bundled));

        let (conn_a, _ev_a) = conn_client::Connection::start(
            conn_client::ServerConfig {
                http_base_url: url::Url::parse("http://127.0.0.1:1").expect("url"),
                credential: conn_client::Credential::Bearer("tok-a".to_owned()),
            },
            crate::live::RT.handle(),
        );
        let (conn_b, _ev_b) = conn_client::Connection::start(
            conn_client::ServerConfig {
                http_base_url: url::Url::parse("http://127.0.0.1:2").expect("url"),
                credential: conn_client::Credential::Bearer("tok-b".to_owned()),
            },
            crate::live::RT.handle(),
        );

        let owner_a = PanelOwner::new("env-a", "thread-a");
        let owner_b = PanelOwner::new("env-b", "thread-b");
        let addon_id = super::super::web_host_bridge::PULL_REQUEST_ADDON_ID;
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

        // 1. Foreground Owner A with conn_a and mount its pull-request-addon host.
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

        // 2. Simulate sync_chat switching to disconnected linked Owner B:
        //    set_connection(Some(conn_b)) runs BEFORE set_owner(Some(owner_b)), followed by
        //    set_context(..., None, ...) because Owner B is not connected yet.
        let host_b = window
            .update(cx, |panel, window, cx| {
                panel.set_connection(Some(conn_b.clone()), cx);
                // Host A must NOT be clobbered by set_connection before set_owner!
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
                // Parked host A retains conn_a.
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
                // Mounting host B on disconnected Owner B must get None (never conn_b or conn_a).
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

        // 3. Switch back to Owner A with the same conn_a: watch_a must NOT fire a redundant change.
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

        // 4. Parked host B emitting SendPrompt is filtered out; active host A emitting SendPrompt succeeds.
        cx.update(|cx| {
            host_b.update(cx, |_, cx| {
                cx.emit(WebPanelEvent::HostAction(
                    super::super::web_host_bridge::HostPanelAction::SendPrompt {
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
                    super::super::web_host_bridge::HostPanelAction::SendPrompt {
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
}
