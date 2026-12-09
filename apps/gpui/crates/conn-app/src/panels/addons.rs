//! Builds the Desktop web-panel catalog from the Orbit profile, app bundle, and local-only panels.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

pub(crate) use conn_desktop::orbit::panels::{is_loopback_url, is_valid_panel_url};
use conn_desktop::orbit::profile::{PanelDriver, ProfilePanelRow, ProfilePanelsSection};
use conn_desktop::orbit::{OrbitPanelDescriptor, OrbitPanelPlatform};
use serde::{Deserialize, Serialize};
use url::Host;

/// Environment variable overriding the default `~/.conn/panels` scan root.
pub(crate) const PANELS_DIR_ENV: &str = "CONN_PANELS_DIR";

/// Optional environment variable pointing directly at staged bundled panels during local dev
/// or automation runs outside a macOS `.app` bundle.
#[cfg(any(debug_assertions, feature = "automation"))]
pub(crate) const BUNDLED_PANELS_DIR_ENV: &str = "CONN_BUNDLED_PANELS_DIR";

/// Manifest filename expected inside each add-on folder.
pub(crate) const MANIFEST_FILENAME: &str = "conn-panel.json";

/// The API Client add-on (`apps/gpui/panels/api`) that `scripts/bundle-app.sh` ships in the app bundle.
pub(crate) const API_CLIENT_ADDON_ID: &str = "api-addon";

/// The Linked items add-on (`apps/gpui/panels/linked-items`) shipped in the app bundle.
pub(crate) use super::web_host_bridge::LINKED_ITEMS_ADDON_ID;
/// The Pull request + Inbox add-on (`apps/gpui/panels/pull-request`) shipped in the app bundle.
pub(crate) use super::web_host_bridge::PULL_REQUEST_ADDON_ID;
/// The Tasks add-on (`apps/gpui/panels/tasks`) shipped in the app bundle.
pub(crate) use super::web_host_bridge::TASKS_ADDON_ID;

/// The panel id agents used for the API Client before it shipped as `api-addon`.
pub(crate) const LEGACY_API_PANEL_ID: &str = "api";

/// Default superheroicon used when an add-on omits `icon` or names an unknown icon.
pub(crate) const DEFAULT_ADDON_ICON: &str = "superhero/apps.svg";

/// Tool schema exposed by a web-panel add-on for live agent dispatch (`navigator.modelContext`
/// or `window.__connPanel.handleToolCall`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PanelAddonTool {
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) description: String,
    #[serde(default)]
    pub(crate) input_schema: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) annotations: Option<serde_json::Value>,
}

/// On-disk `conn-panel.json` manifest for an installable or remote web-panel add-on.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PanelAddonManifest {
    pub(crate) id: String,
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) icon: Option<String>,
    #[serde(default)]
    pub(crate) needs_project: bool,
    #[serde(default)]
    pub(crate) entry: Option<String>,
    #[serde(default)]
    pub(crate) url: Option<String>,
    /// Optional active preview/feature-instance route URL overriding `url` without losing it.
    #[serde(default)]
    pub(crate) preview_url: Option<String>,
    /// Optional Orbit Project slug backing this panel (e.g. `"orbit-panel"`).
    #[serde(default)]
    pub(crate) orbit_project: Option<String>,
    #[serde(default)]
    pub(crate) dev_url: Option<String>,
    #[serde(skip)]
    pub(crate) settings: Option<serde_json::Map<String, serde_json::Value>>,
    #[serde(skip)]
    pub(crate) order: Option<i64>,
    #[serde(default)]
    pub(crate) capabilities: Vec<String>,
    /// When true, the panel registers tools dynamically via WebMCP (`navigator.modelContext`)
    /// and may be booted lazily on `panel_list_tools(panelId)` or cold `panel_call_tool`.
    #[serde(default)]
    pub(crate) webmcp: bool,
    #[serde(default)]
    pub(crate) tools: Vec<PanelAddonTool>,
}

/// A validated, discovered web-panel add-on (local or Orbit-hosted) ready to be offered in the
/// surface picker and mounted.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PanelAddon {
    pub(crate) manifest: PanelAddonManifest,
    /// Canonical root directory of this add-on on disk (`None` for remote/Orbit panels).
    pub(crate) root_dir: Option<PathBuf>,
    /// Validated relative entry path normalized with forward slashes (e.g. `"dist/index.html"`),
    /// or `None` when the panel loads from a loopback or profile URL.
    pub(crate) entry_rel_path: Option<String>,
    /// Loaded from the Orbit profile.
    pub(crate) synced: bool,
    /// Ships in the app bundle’s Resources/panels.
    pub(crate) bundled: bool,
}

impl PanelAddon {
    /// Returns the embedded superheroicon or brand asset path for this add-on.
    #[must_use]
    pub(crate) fn icon_path(&self) -> &'static str {
        addon_icon_path(self.manifest.icon.as_deref())
    }

    #[must_use]
    pub(crate) fn default_url(&self) -> Option<String> {
        self.manifest.url.clone()
    }

    /// Returns the active preview/feature-instance route URL when set and distinct from the
    /// panel's canonical default URL.
    #[must_use]
    pub(crate) fn preview_url(&self) -> Option<&str> {
        let preview = self
            .manifest
            .preview_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        let default = self.default_url();
        if default.as_deref() == Some(preview) {
            return None;
        }
        Some(preview)
    }

    /// Returns the backing Orbit Project slug when configured (e.g. `"orbit-panel"`).
    #[must_use]
    pub(crate) fn orbit_project(&self) -> Option<&str> {
        self.manifest
            .orbit_project
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    /// Whether a mounted host for `self` can keep serving `next`: same page, same files and the
    /// same effective bridge grant. The grant also follows the configured origin, so a revoked or
    /// added capability, or a new configured origin, remounts the panel and its script policy
    /// never disagrees with the bridge it runs with.
    #[must_use]
    pub(crate) fn same_host(&self, next: &Self) -> bool {
        self.external_url() == next.external_url()
            && self.bundled == next.bundled
            && self.manifest.settings == next.manifest.settings
            && self.bridge_capabilities() == next.bridge_capabilities()
            && self.root_dir == next.root_dir
            && self.entry_rel_path == next.entry_rel_path
    }

    /// Profile panels may use only the scoped Gateway capability on a trusted active URL.
    #[must_use]
    pub(crate) fn bridge_capabilities(&self) -> Vec<String> {
        if self.manifest.capabilities.is_empty() {
            return Vec::new();
        }
        if self.synced {
            return if self
                .external_url()
                .is_some_and(|url| is_loopback_url(&url) || is_orbit_hosted_panel_url(&url))
                && self
                    .manifest
                    .capabilities
                    .iter()
                    .any(|cap| cap == super::web_bridge::CAPABILITY_ORBIT_GATEWAY)
            {
                vec![super::web_bridge::CAPABILITY_ORBIT_GATEWAY.to_owned()]
            } else {
                Vec::new()
            };
        }
        let at_configured_origin = match (self.external_url(), self.default_url()) {
            (None, None) => true,
            (Some(active), Some(configured)) => origin_of_url(&active).is_some_and(|origin| {
                origin_of_url(&configured).as_deref() == Some(origin.as_str())
            }),
            _ => false,
        };
        if at_configured_origin {
            self.manifest.capabilities.clone()
        } else {
            Vec::new()
        }
    }

    /// What agents may do on this panel's desktop tabs. A panel whose bridge grants any
    /// capability (`api.send`, `orbit.gateway`, ...) runs no agent scripts: a script could read
    /// the bridge token and act as this Mac. Every panel stays on `origin`, and its answers never
    /// carry the bridge credentials of its address.
    #[must_use]
    pub(crate) fn preview_policy(&self, origin: Option<String>) -> conn_preview_driver::PagePolicy {
        let config = super::web_panel::WebPanelConfig::for_addon(self);
        conn_preview_driver::PagePolicy {
            scripts: config.bridge_config().capabilities.is_empty(),
            origin,
            name: format!("the {} (panel) tab", self.manifest.name),
            private_params: super::web_panel::bridge_url_params(),
        }
    }

    #[must_use]
    pub(crate) fn external_url(&self) -> Option<String> {
        self.manifest
            .preview_url
            .clone()
            .or_else(|| self.default_url())
    }
}

/// Validates an Orbit Project slug against `^[a-z0-9][a-z0-9-]{0,99}$`.
#[must_use]
pub(crate) fn is_valid_orbit_project_slug(slug: &str) -> bool {
    let bytes = slug.as_bytes();
    if bytes.is_empty() || bytes.len() > 100 {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

/// Validates an add-on `id` against `^[a-z0-9][a-z0-9-]{0,47}$`.
#[must_use]
pub(crate) fn is_valid_addon_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    if bytes.is_empty() || bytes.len() > 48 {
        return false;
    }
    let first = bytes[0];
    if !(first.is_ascii_lowercase() || first.is_ascii_digit()) {
        return false;
    }
    bytes
        .iter()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

fn has_domain_suffix(host: Option<Host<&str>>, suffix: &str) -> bool {
    let Some(Host::Domain(domain)) = host else {
        return false;
    };
    let lower = domain.trim_end_matches('.').to_ascii_lowercase();
    lower.len() > suffix.len() && lower.ends_with(suffix) && !lower.starts_with('.')
}

/// True when `raw` is an Orbit-hosted HTTPS panel URL (`https://*.orbit` or `https://*.test`)
/// with no embedded credentials.
#[must_use]
pub(crate) fn is_orbit_hosted_panel_url(raw: &str) -> bool {
    let Ok(parsed) = url::Url::parse(raw.trim()) else {
        return false;
    };
    if parsed.scheme() != "https" {
        return false;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return false;
    }
    has_domain_suffix(parsed.host(), ".orbit") || has_domain_suffix(parsed.host(), ".test")
}

/// Returns the ASCII serialized `Origin` (e.g. `"https://orbit-panel.test"`) for an HTTP(S) URL.
#[must_use]
pub(crate) fn origin_of_url(raw: &str) -> Option<String> {
    let origin = url::Url::parse(raw.trim()).ok()?.origin();
    origin.is_tuple().then(|| origin.ascii_serialization())
}

/// Maps a friendly manifest icon name to a Conn embedded superheroicon or brand asset path.
#[must_use]
pub(crate) fn addon_icon_path(icon: Option<&str>) -> &'static str {
    let Some(raw) = icon else {
        return DEFAULT_ADDON_ICON;
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "globe" | "web" => "superhero/globe.svg",
        "orbit" => "brand/orbit.svg",
        "mcp" => "brand/mcp.svg",
        "plug" | "plugin" | "connector" => "superhero/plug.svg",
        "webhook" | "api" => "superhero/webhook.svg",
        "database" | "db" => "superhero/database.svg",
        "code" | "file-code" => "superhero/code.svg",
        "sparkles" | "ai" => "superhero/ai.svg",
        "layers" => "superhero/layers.svg",
        "puzzle" | "apps" | "blocks" => "superhero/apps.svg",
        "package" | "box" => "superhero/package.svg",
        "terminal" => "superhero/terminal-window.svg",
        "files" | "folder" => "superhero/files.svg",
        "file" => "superhero/file.svg",
        "chart" | "analytics" => "superhero/chart.svg",
        "activity" | "metrics" => "superhero/activity.svg",
        "server" => "superhero/server.svg",
        "cloud" => "superhero/cloud.svg",
        "rocket" => "superhero/rocket.svg",
        "tool" | "wrench" => "superhero/tool.svg",
        "settings" => "superhero/settings.svg",
        "search" => "superhero/search.svg",
        "book" | "docs" => "superhero/book.svg",
        "bot" | "agent" => "superhero/agent.svg",
        "workflow" => "superhero/workflow.svg",
        "table" => "superhero/table.svg",
        "bug" | "debug" => "superhero/debug.svg",
        "flask" | "tests" => "superhero/tests.svg",
        "shield" => "superhero/shield.svg",
        "key" => "superhero/key.svg",
        "lock" => "superhero/lock.svg",
        "mail" => "superhero/mail.svg",
        "link" => "superhero/link.svg",
        "checklist" | "tasks" => "superhero/checklist.svg",
        "pull-request" | "pr" => "superhero/pull-request.svg",
        "phone" | "device" => "superhero/phone.svg",
        "radar" => "superhero/radar.svg",
        _ => DEFAULT_ADDON_ICON,
    }
}

/// Validates and normalizes `entry` as a relative path strictly contained inside `canonical_root`.
///
/// Rejects absolute paths, `..`, backslashes, NUL bytes, and symlinks resolving outside
/// `canonical_root`. When `allow_missing` is `false`, the resolved entry must also exist on disk
/// as a regular file.
fn validate_entry_path(
    canonical_root: &Path,
    raw_entry: &str,
    allow_missing: bool,
) -> Result<String, String> {
    let trimmed = raw_entry.trim();
    if trimmed.is_empty() {
        return Err("entry path must not be empty".to_owned());
    }
    if trimmed.contains('\0') || trimmed.contains('\\') {
        return Err(format!(
            "entry path `{trimmed}` contains illegal characters"
        ));
    }
    let rel = Path::new(trimmed);
    if rel.is_absolute() {
        return Err(format!("entry path `{trimmed}` must be relative"));
    }

    let mut segments: Vec<String> = Vec::new();
    for component in rel.components() {
        match component {
            Component::Normal(part) => {
                let s = part
                    .to_str()
                    .ok_or_else(|| format!("entry path `{trimmed}` is not valid UTF-8"))?;
                segments.push(s.to_owned());
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "entry path `{trimmed}` must stay inside the add-on folder"
                ));
            }
        }
    }

    if segments.is_empty() {
        return Err("entry path must reference a file".to_owned());
    }

    let normalized = segments.join("/");
    let joined = canonical_root.join(&normalized);

    if joined.exists() || joined.symlink_metadata().is_ok() {
        let canonical_entry = fs::canonicalize(&joined)
            .map_err(|err| format!("cannot resolve entry `{normalized}`: {err}"))?;
        if !canonical_entry.starts_with(canonical_root) {
            return Err(format!(
                "entry `{normalized}` resolves outside the add-on folder"
            ));
        }
        let meta = fs::metadata(&canonical_entry)
            .map_err(|err| format!("cannot stat entry `{normalized}`: {err}"))?;
        if !meta.is_file() {
            return Err(format!("entry `{normalized}` is not a regular file"));
        }
    } else {
        // Ensure no existing ancestor symlink escapes `canonical_root`.
        let mut cursor = canonical_root.to_path_buf();
        for segment in &segments {
            cursor.push(segment);
            if cursor.exists() || cursor.symlink_metadata().is_ok() {
                let canonical_ancestor = fs::canonicalize(&cursor)
                    .map_err(|err| format!("cannot resolve ancestor for `{normalized}`: {err}"))?;
                if !canonical_ancestor.starts_with(canonical_root) {
                    return Err(format!(
                        "entry `{normalized}` traverses a symlink outside the add-on folder"
                    ));
                }
            } else {
                break;
            }
        }
        if !allow_missing {
            return Err(format!(
                "entry `{normalized}` does not exist under {}",
                canonical_root.display()
            ));
        }
    }

    Ok(normalized)
}

/// Loads and validates one add-on directory containing `conn-panel.json`.
fn load_addon_dir(addon_dir: &Path, bundled: bool) -> Result<PanelAddon, String> {
    let canonical_root = fs::canonicalize(addon_dir)
        .map_err(|err| format!("cannot canonicalize {}: {err}", addon_dir.display()))?;
    let manifest_path = canonical_root.join(MANIFEST_FILENAME);
    let raw = fs::read_to_string(&manifest_path)
        .map_err(|err| format!("cannot read {}: {err}", manifest_path.display()))?;
    let mut manifest: PanelAddonManifest = serde_json::from_str(&raw)
        .map_err(|err| format!("invalid JSON in {}: {err}", manifest_path.display()))?;

    if !is_valid_addon_id(&manifest.id) {
        return Err(format!(
            "invalid add-on id `{}` (expected ^[a-z0-9][a-z0-9-]{{0,47}}$)",
            manifest.id
        ));
    }
    let trimmed_name = manifest.name.trim();
    if trimmed_name.is_empty() {
        return Err(format!("add-on `{}` has an empty name", manifest.id));
    }
    manifest.name = trimmed_name.to_owned();

    // Older local-only panels (including gateway-migration) declare just a loopback devUrl.
    // It may supply their sole route, but never overrides an entry or a profile URL.
    if !bundled
        && manifest.entry.is_none()
        && manifest.url.is_none()
        && manifest.preview_url.is_none()
    {
        manifest.url = manifest.dev_url.take().filter(|url| is_loopback_url(url));
    }

    if let Some(panel_url) = manifest.url.as_mut() {
        let trimmed = panel_url.trim().to_owned();
        if trimmed.is_empty() {
            manifest.url = None;
        } else if !is_loopback_url(&trimmed) {
            return Err(format!(
                "add-on `{}` url `{trimmed}` must be a loopback HTTP(S) URL",
                manifest.id
            ));
        } else {
            *panel_url = trimmed;
        }
    }

    if let Some(preview_url) = manifest.preview_url.as_mut() {
        let trimmed = preview_url.trim().to_owned();
        if trimmed.is_empty() {
            manifest.preview_url = None;
        } else if !is_loopback_url(&trimmed) {
            return Err(format!(
                "add-on `{}` previewUrl `{trimmed}` must be a loopback HTTP(S) URL",
                manifest.id
            ));
        } else {
            *preview_url = trimmed;
        }
    }

    if let Some(orbit_project) = manifest.orbit_project.as_mut() {
        let trimmed = orbit_project.trim().to_owned();
        if trimmed.is_empty() {
            manifest.orbit_project = None;
        } else if !is_valid_orbit_project_slug(&trimmed) {
            return Err(format!(
                "add-on `{}` orbitProject `{trimmed}` must be a lowercase slug",
                manifest.id
            ));
        } else {
            *orbit_project = trimmed;
        }
    }

    if let Some(entry) = manifest.entry.as_mut() {
        let trimmed = entry.trim().to_owned();
        if trimmed.is_empty() {
            manifest.entry = None;
        } else {
            *entry = trimmed;
        }
    }

    if manifest.entry.is_none() && manifest.url.is_none() && manifest.preview_url.is_none() {
        return Err(format!(
            "add-on `{}` must declare an entry or a loopback URL",
            manifest.id
        ));
    }

    let allow_missing_entry = manifest.url.is_some() || manifest.preview_url.is_some();
    let entry_rel_path = match manifest.entry.as_deref() {
        Some(raw_entry) => Some(validate_entry_path(
            &canonical_root,
            raw_entry,
            allow_missing_entry,
        )?),
        None => None,
    };

    Ok(PanelAddon {
        manifest,
        root_dir: Some(canonical_root),
        entry_rel_path,
        synced: false,
        bundled,
    })
}

#[cfg(test)]
std::thread_local! {
    static TEST_PANELS_DIR: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
    static TEST_BUNDLED_PANELS_DIR: std::cell::RefCell<Option<Option<PathBuf>>> =
        const { std::cell::RefCell::new(None) };
}

/// Thread-local override for [`default_panels_dir`] in tests so parallel tests never race on
/// process-wide `CONN_PANELS_DIR`.
#[cfg(test)]
pub(crate) struct TestPanelsDirGuard {
    previous: Option<PathBuf>,
}

#[cfg(test)]
impl Drop for TestPanelsDirGuard {
    fn drop(&mut self) {
        let previous = self.previous.take();
        TEST_PANELS_DIR.with(|slot| *slot.borrow_mut() = previous);
    }
}

#[cfg(test)]
pub(crate) fn set_test_panels_dir(dir: PathBuf) -> TestPanelsDirGuard {
    let previous = TEST_PANELS_DIR.with(|slot| slot.borrow_mut().replace(dir));
    TestPanelsDirGuard { previous }
}

/// Thread-local override for [`bundled_panels_dir`] in tests.
#[cfg(test)]
pub(crate) struct TestBundledPanelsDirGuard {
    previous: Option<Option<PathBuf>>,
}

#[cfg(test)]
impl Drop for TestBundledPanelsDirGuard {
    fn drop(&mut self) {
        let previous = self.previous.take();
        TEST_BUNDLED_PANELS_DIR.with(|slot| *slot.borrow_mut() = previous);
    }
}

#[cfg(test)]
pub(crate) fn set_test_bundled_panels_dir(dir: Option<PathBuf>) -> TestBundledPanelsDirGuard {
    let previous = TEST_BUNDLED_PANELS_DIR.with(|slot| slot.borrow_mut().replace(dir));
    TestBundledPanelsDirGuard { previous }
}

/// Validates a profile panel before mounting its page.
pub(crate) fn addon_from_orbit_panel(
    descriptor: &OrbitPanelDescriptor,
) -> Result<PanelAddon, String> {
    let id = descriptor.id.trim();
    if !(1..=64).contains(&id.len())
        || !id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err(format!("invalid profile panel id `{id}`"));
    }
    let name = descriptor.name.trim();
    if name.is_empty() {
        return Err(format!("Orbit panel `{id}` has an empty name"));
    }
    let url = descriptor.url.trim();
    if !is_valid_panel_url(url) {
        return Err(format!(
            "Orbit panel `{id}` url `{url}` must be an https:// or loopback http:// URL"
        ));
    }
    let preview_url = descriptor
        .preview_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != url)
        .and_then(|candidate| {
            if is_valid_panel_url(candidate) {
                Some(candidate.to_owned())
            } else {
                log::warn!("ignoring invalid Orbit panel `{id}` previewUrl `{candidate}`");
                None
            }
        });
    let orbit_project = descriptor
        .orbit_project
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|slug| {
            if is_valid_orbit_project_slug(slug) {
                Some(slug.to_owned())
            } else {
                log::warn!("ignoring invalid Orbit panel `{id}` orbitProject `{slug}`");
                None
            }
        });
    let icon = descriptor
        .icon
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let tools = descriptor
        .tools
        .iter()
        .filter_map(|tool| {
            let tool_name = tool.name.trim();
            if tool_name.is_empty() {
                return None;
            }
            Some(PanelAddonTool {
                name: tool_name.to_owned(),
                description: tool.description.trim().to_owned(),
                input_schema: tool.input_schema.clone(),
                annotations: None,
            })
        })
        .collect();

    Ok(PanelAddon {
        manifest: PanelAddonManifest {
            id: id.to_owned(),
            name: name.to_owned(),
            icon,
            needs_project: descriptor.needs_project,
            entry: None,
            url: Some(url.to_owned()),
            preview_url,
            orbit_project,
            dev_url: None,
            settings: None,
            order: None,
            capabilities: descriptor.capabilities.clone(),
            webmcp: false,
            tools,
        },
        root_dir: None,
        entry_rel_path: None,
        synced: true,
        bundled: false,
    })
}

/// Resolves the panels directory from `CONN_PANELS_DIR` or `~/.conn/panels`.
#[must_use]
pub(crate) fn default_panels_dir() -> Option<PathBuf> {
    #[cfg(test)]
    if let Some(dir) = TEST_PANELS_DIR.with(|slot| slot.borrow().clone()) {
        return Some(dir);
    }
    if let Ok(raw) = std::env::var(PANELS_DIR_ENV) {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed));
        }
    }
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".conn").join("panels"))
}

/// The app bundle's panels folder: `<App>.app/Contents/Resources/panels` beside
/// `Contents/MacOS/<exe>`, where `scripts/bundle-app.sh` stages the built API Client.
#[must_use]
pub(crate) fn bundled_panels_dir() -> Option<PathBuf> {
    #[cfg(test)]
    if let Some(dir) = TEST_BUNDLED_PANELS_DIR.with(|slot| slot.borrow().clone()) {
        return dir;
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = bundled_panels_dir_for_exe(&exe)
    {
        return Some(dir);
    }
    #[cfg(any(debug_assertions, feature = "automation"))]
    if let Ok(raw) = std::env::var(BUNDLED_PANELS_DIR_ENV) {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let candidate = PathBuf::from(trimmed);
            if candidate.is_dir() {
                return Some(candidate);
            }
        }
    }
    None
}

/// [`bundled_panels_dir`] for an executable at `<App>.app/Contents/MacOS/<name>`.
#[must_use]
pub(crate) fn bundled_panels_dir_for(exe: &Path) -> Option<PathBuf> {
    let macos = exe.parent()?;
    let contents = macos.parent()?;
    let app = contents.parent()?;
    (macos.file_name()? == "MacOS"
        && contents.file_name()? == "Contents"
        && app.extension()? == "app")
        .then(|| contents.join("Resources").join("panels"))
}

/// [`bundled_panels_dir`] for the executable at `exe`, when that folder exists.
#[must_use]
pub(crate) fn bundled_panels_dir_for_exe(exe: &Path) -> Option<PathBuf> {
    bundled_panels_dir_for(exe).filter(|dir| dir.is_dir())
}

fn scan_bundled_addons() -> Vec<PanelAddon> {
    let Some(dir) = bundled_panels_dir().and_then(|path| path.canonicalize().ok()) else {
        return Vec::new();
    };
    scan_addons_in(&dir, true)
}

/// [`mcp_addon_route`] for the merged `addons`, reading the disk only when no installed MCP
/// add-on is in that list.
pub(crate) fn current_mcp_addon_route(addons: &[PanelAddon]) -> McpAddonRoute<'_> {
    let installed_in_list = addons
        .iter()
        .any(|addon| addon.manifest.id == MCP_ADDON_ID && !addon.synced);
    mcp_addon_route(addons, installed_in_list || mcp_package_on_disk())
}

/// Whether the app bundle contains an MCP package, including one with a damaged entry.
#[must_use]
pub(crate) fn mcp_package_on_disk() -> bool {
    let bundled = bundled_panels_dir();
    // Staging uses the manifest id as its directory name. A damaged shipped entry still counts.
    if bundled
        .as_ref()
        .is_some_and(|dir| dir.join(MCP_ADDON_ID).symlink_metadata().is_ok())
    {
        return true;
    }
    bundled.is_some_and(|dir| {
        scan_addons_in(&dir, true)
            .iter()
            .any(|addon| addon.manifest.id == MCP_ADDON_ID)
    })
}

/// Maps an agent's legacy `api` panel id to the API Client add-on unless a panel claims `api`.
#[must_use]
pub(crate) fn resolve_addon_id<'a>(id: &'a str, addons: &[PanelAddon]) -> &'a str {
    let has = |wanted: &str| addons.iter().any(|a| a.manifest.id == wanted);
    if id == LEGACY_API_PANEL_ID && !has(LEGACY_API_PANEL_ID) && has(API_CLIENT_ADDON_ID) {
        API_CLIENT_ADDON_ID
    } else {
        id
    }
}

/// The add-on an agent's panel `id` reaches, through the legacy `api` alias.
#[must_use]
pub(crate) fn find_addon<'a>(id: &str, addons: &'a [PanelAddon]) -> Option<&'a PanelAddon> {
    let id = resolve_addon_id(id, addons);
    addons.iter().find(|addon| addon.manifest.id == id)
}

/// Whether a cached lookup must be rescanned before it is trusted: a miss, or a tool a non-WebMCP
/// panel does not declare in its static manifest.
#[must_use]
pub(crate) fn addon_lookup_may_be_stale(
    found: Option<&PanelAddon>,
    tool_name: Option<&str>,
) -> bool {
    found.is_none_or(|addon| {
        !addon.manifest.webmcp
            && tool_name.is_some_and(|tool| !addon.manifest.tools.iter().any(|t| t.name == tool))
    })
}

/// Scans `panels_dir/*/conn-panel.json`, logging and skipping invalid manifests cleanly.
#[must_use]
pub(crate) fn scan_addons_in(panels_dir: &Path, bundled: bool) -> Vec<PanelAddon> {
    let entries = match fs::read_dir(panels_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(err) => {
            log::warn!(
                "could not read panel add-ons directory {}: {err}",
                panels_dir.display()
            );
            return Vec::new();
        }
    };

    let mut subdirs: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_dir() && path.join(MANIFEST_FILENAME).is_file())
        .collect();
    subdirs.sort();

    let mut seen_ids = HashSet::new();
    let mut loaded = Vec::new();
    for dir in subdirs {
        match load_addon_dir(&dir, bundled) {
            Ok(addon) => {
                if bundled && addon.root_dir.as_deref().and_then(Path::parent) != Some(panels_dir) {
                    continue;
                }
                if !seen_ids.insert(addon.manifest.id.clone()) {
                    log::warn!(
                        "skipping duplicate panel add-on id `{}` in {}",
                        addon.manifest.id,
                        dir.display()
                    );
                    continue;
                }
                loaded.push(addon);
            }
            Err(err) => {
                log::warn!("skipping invalid panel add-on in {}: {err}", dir.display());
            }
        }
    }
    loaded.sort_by(|a, b| a.manifest.id.cmp(&b.manifest.id));
    loaded
}

/// Scans the configured default panels directory (`CONN_PANELS_DIR` or `~/.conn/panels`).
#[must_use]
pub(crate) fn scan_default_addons() -> Vec<PanelAddon> {
    default_panels_dir()
        .map(|dir| scan_addons_in(&dir, false))
        .unwrap_or_default()
}

/// Applies runtime per-panel route overrides onto merged add-ons.
///
/// - `Some(url)` sets `manifest.preview_url` (unless it matches `default_url()`, which clears it).
/// - `None` clears `manifest.preview_url` back to the canonical default URL immediately.
pub(crate) fn apply_route_overrides(
    addons: &mut [PanelAddon],
    overrides: &HashMap<String, Option<String>>,
) {
    if overrides.is_empty() {
        return;
    }
    for addon in addons {
        if addon.synced || addon.bundled {
            continue;
        }
        let Some(entry) = overrides.get(&addon.manifest.id) else {
            continue;
        };
        match entry {
            Some(url) if is_loopback_url(url) => {
                // A route never carries the bridge grant to its origin; see
                // `PanelAddon::bridge_capabilities`.
                let trimmed = url.trim().to_owned();
                if addon.default_url().as_deref() == Some(trimmed.as_str()) {
                    addon.manifest.preview_url = None;
                } else {
                    addon.manifest.preview_url = Some(trimmed);
                }
            }
            Some(_) => {}
            None => {
                addon.manifest.preview_url = None;
            }
        }
    }
}

/// Bundled panels own their code and identity. Any profile row reserves its id against local folders.
pub(crate) fn load_profile_addons(
    section: Option<&ProfilePanelsSection>,
    descriptors: &[OrbitPanelDescriptor],
) -> Vec<PanelAddon> {
    let mut addons = scan_bundled_addons();
    let mut reserved: HashSet<_> = addons
        .iter()
        .map(|addon| addon.manifest.id.clone())
        .collect();
    let mut items = HashMap::new();
    for row in section.into_iter().flat_map(ProfilePanelsSection::items) {
        match row {
            ProfilePanelRow::Known(item) => {
                reserved.insert(item.id.clone());
                items.entry(item.id.clone()).or_insert(item);
            }
            ProfilePanelRow::Unknown(raw) => {
                if let Ok(value) = serde_json::from_str::<serde_json::Value>(raw.get())
                    && let Some(id) = value.get("id").and_then(|v| v.as_str())
                {
                    reserved.insert(id.to_owned());
                }
            }
        }
    }

    for descriptor in descriptors {
        reserved.insert(descriptor.id.clone());
        if descriptor.supports_platform(OrbitPanelPlatform::Desktop)
            && !addons
                .iter()
                .any(|addon| addon.manifest.id == descriptor.id)
        {
            match addon_from_orbit_panel(descriptor) {
                Ok(addon) => addons.push(addon),
                Err(err) => log::warn!("skipping invalid profile panel: {err}"),
            }
        }
    }
    addons.retain_mut(|addon| {
        if let Some(item) = items.get(&addon.manifest.id) {
            if addon.bundled && !matches!(item.driver, PanelDriver::Builtin) {
                return true;
            }
            if !item.enabled {
                return false;
            }
            if let Some(name) = item
                .name
                .as_deref()
                .map(str::trim)
                .filter(|name| !name.is_empty())
            {
                addon.manifest.name = name.to_owned();
            }
            addon.manifest.needs_project = item.needs_project;
            addon.manifest.settings.clone_from(&item.settings);
            addon.manifest.order = item.order;
        }
        true
    });
    addons.extend(
        scan_default_addons()
            .into_iter()
            .filter(|addon| !reserved.contains(&addon.manifest.id)),
    );
    addons.sort_by(|a, b| {
        a.manifest
            .order
            .unwrap_or(i64::MAX)
            .cmp(&b.manifest.order.unwrap_or(i64::MAX))
            .then_with(|| a.manifest.id.cmp(&b.manifest.id))
    });
    addons
}

pub(crate) fn load_addons() -> Vec<PanelAddon> {
    load_profile_addons(None, &[])
}

/// One panel's entry in the `panel_list_tools` catalog returned to agents.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PanelToolCatalogEntry {
    pub(crate) source: String,
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) needs_project: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) default_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) preview_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) orbit_project: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) webmcp: bool,
    pub(crate) tools: Vec<PanelAddonTool>,
}

/// Returns the effective add-on catalog in profile order using static manifests only.
#[cfg(test)]
pub(crate) fn build_tool_catalog(
    addons: &[PanelAddon],
    filter_id: Option<&str>,
) -> Vec<PanelToolCatalogEntry> {
    build_tool_catalog_with_live(addons, filter_id, &HashMap::new())
}

/// Returns the effective add-on catalog in profile order, overlaying live WebMCP tools reported
/// by already-mounted panels over their static `conn-panel.json` declarations.
pub(crate) fn build_tool_catalog_with_live(
    addons: &[PanelAddon],
    filter_id: Option<&str>,
    live_tools: &HashMap<String, Vec<PanelAddonTool>>,
) -> Vec<PanelToolCatalogEntry> {
    let filter = filter_id.map(|id| resolve_addon_id(id, addons));
    let mut entries = Vec::new();
    for addon in addons
        .iter()
        .filter(|addon| filter.is_none_or(|id| addon.manifest.id == id))
    {
        let tools = live_tools
            .get(&addon.manifest.id)
            .cloned()
            .unwrap_or_else(|| addon.manifest.tools.clone());
        entries.push(PanelToolCatalogEntry {
            source: if addon.bundled {
                "builtin"
            } else if addon.synced {
                "orbit"
            } else {
                "local"
            }
            .into(),
            id: addon.manifest.id.clone(),
            name: addon.manifest.name.clone(),
            needs_project: addon.manifest.needs_project,
            url: addon.external_url(),
            default_url: addon.default_url(),
            preview_url: addon.preview_url().map(str::to_owned),
            orbit_project: addon.orbit_project().map(str::to_owned),
            webmcp: addon.manifest.webmcp,
            tools,
        });
    }
    entries
}

/// The packaged MCP web panel that legacy `mcp_connect` / `mcp_call` route to.
pub(crate) const MCP_ADDON_ID: &str = "mcp-addon";
pub(crate) const MCP_ADDON_CONNECT_TOOL: &str = "connect_server";
pub(crate) const MCP_ADDON_CALL_TOOL: &str = "call_tool";

/// The installed MCP add-on when it is the official local build: installed on this Mac (not
/// synced from a profile) and served from its bundled `entry` with no URL override, so a
/// hosted page with the same id never receives agent MCP actions.
#[cfg(test)]
pub(crate) fn official_mcp_addon(addons: &[PanelAddon]) -> Option<&PanelAddon> {
    match mcp_addon_route(addons, false) {
        McpAddonRoute::Official(addon) => Some(addon),
        McpAddonRoute::Absent | McpAddonRoute::Ineligible(_) => None,
    }
}

/// Where legacy `mcp_connect` / `mcp_call` go.
#[derive(Debug, PartialEq)]
pub(crate) enum McpAddonRoute<'a> {
    /// No MCP add-on is installed on this Mac.
    Absent,
    Official(&'a PanelAddon),
    /// The MCP add-on is overridden, replaced by a profile panel, or incomplete: nothing runs them.
    Ineligible(String),
}

/// `addons` is the merged list, where a profile panel with the MCP id can appear when the
/// packaged bundle is absent or failed to load. `package_on_disk` says whether a package is
/// installed ([`mcp_package_on_disk`]). Only when no panel claims `MCP_ADDON_ID` and no package
/// is on disk is the route [`McpAddonRoute::Absent`]; a profile panel claiming `MCP_ADDON_ID`, or
/// a damaged/overridden package, fails closed as [`McpAddonRoute::Ineligible`].
pub(crate) fn mcp_addon_route(addons: &[PanelAddon], package_on_disk: bool) -> McpAddonRoute<'_> {
    let entry = addons
        .iter()
        .find(|addon| addon.manifest.id == MCP_ADDON_ID);
    let addon = match entry {
        Some(addon) if !addon.synced => addon,
        Some(_) => {
            return McpAddonRoute::Ineligible(
                "The installed MCP Client panel is replaced by a profile panel with its id, so Conn did not run this. Remove that profile panel."
                    .to_owned(),
            );
        }
        None if package_on_disk => {
            return McpAddonRoute::Ineligible(
                "The installed MCP Client panel did not load, so Conn did not run this. Reinstall Conn's MCP Client panel."
                    .to_owned(),
            );
        }
        None => return McpAddonRoute::Absent,
    };
    let missing_tool = [MCP_ADDON_CONNECT_TOOL, MCP_ADDON_CALL_TOOL]
        .into_iter()
        .find(|tool| !addon.manifest.tools.iter().any(|t| t.name == *tool));
    let problem = if !addon.bundled || addon.root_dir.is_none() || addon.entry_rel_path.is_none() {
        Some("has no bundled entry".to_owned())
    } else if addon.external_url().is_some() {
        Some("loads from another URL".to_owned())
    } else {
        missing_tool.map(|tool| format!("does not declare `{tool}`"))
    };
    match problem {
        None => McpAddonRoute::Official(addon),
        Some(problem) => McpAddonRoute::Ineligible(format!(
            "The installed MCP Client panel {problem}, so Conn did not run this. Reinstall Conn's MCP Client panel or remove its override."
        )),
    }
}

/// A legacy MCP action after native preparation: the saved server it acts on is referenced by
/// id only, so no header or env value reaches the web panel.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum McpAddonAction {
    Connect {
        server_id: String,
    },
    /// `server_id` is `None` when the call names no server: the panel's live choice holds.
    Call {
        server_id: Option<String>,
        call: conn_contract::AgentPanelMcpCall,
    },
}

impl McpAddonAction {
    /// The add-on tool and its arguments (`connect_server({serverId})`,
    /// `call_tool({tool, arguments, serverId})`).
    pub(crate) fn tool_call(&self) -> (&'static str, serde_json::Value) {
        match self {
            Self::Connect { server_id } => (
                MCP_ADDON_CONNECT_TOOL,
                serde_json::json!({ "serverId": server_id }),
            ),
            Self::Call { server_id, call } => {
                let mut args = serde_json::json!({
                    "tool": call.tool,
                    "arguments": call.arguments,
                });
                if let (Some(server_id), Some(args)) = (server_id, args.as_object_mut()) {
                    args.insert("serverId".to_owned(), serde_json::json!(server_id));
                }
                (MCP_ADDON_CALL_TOOL, args)
            }
        }
    }
}

/// Reads the add-on's typed legacy result into the panel response.
pub(crate) fn apply_mcp_addon_result(
    action: &McpAddonAction,
    value: serde_json::Value,
    resp: &mut conn_contract::AgentPanelResponse,
) {
    let parsed = match action {
        McpAddonAction::Connect { .. } => serde_json::from_value(value).map(|r| resp.mcp = Some(r)),
        McpAddonAction::Call { .. } => {
            serde_json::from_value(value).map(|r| resp.mcp_call = Some(r))
        }
    };
    if let Err(error) = parsed {
        resp.ok = false;
        resp.error = Some(format!(
            "The MCP panel returned an unexpected result: {error}"
        ));
    }
}

#[cfg(test)]
pub(crate) fn stage_bundled_api_client(resources: &Path) -> PathBuf {
    let panels = resources.join("panels");
    let dir = panels.join(API_CLIENT_ADDON_ID);
    fs::create_dir_all(dir.join("dist")).expect("create API fixture");
    fs::write(
        dir.join(MANIFEST_FILENAME),
        include_str!("../../../../panels/api/conn-panel.json"),
    )
    .expect("manifest");
    fs::write(dir.join("dist/index.html"), "<!doctype html>").expect("entry");
    panels
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::AssetSource as _;
    use tempfile::TempDir;

    fn write_file(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent dirs");
        }
        fs::write(path, content).expect("write file");
    }

    /// Manifests as installed on a Mac (`~/.conn/panels/<id>/conn-panel.json`), loaded the way
    /// the app loads them.
    fn installed_addon(id: &str, manifest: &str) -> (TempDir, PanelAddon) {
        let dir = TempDir::new().expect("temp dir");
        let addon_dir = dir.path().join(id);
        write_file(&addon_dir.join(MANIFEST_FILENAME), manifest);
        write_file(&addon_dir.join("dist/index.html"), "<!doctype html>");
        let addon = load_addon_dir(&addon_dir, false).expect("the manifest loads");
        (dir, addon)
    }

    /// Any capability on a panel's bridge stops agent scripts on its desktop tabs: a script
    /// could read the bridge token from the page and use it as this Mac.
    #[test]
    fn a_panel_whose_bridge_grants_any_capability_runs_no_agent_scripts() {
        for (id, manifest, scripts) in [
            (
                "api-addon",
                include_str!("fixtures/api-addon/conn-panel.json"),
                false,
            ),
            (
                "orbit",
                include_str!("fixtures/orbit/conn-panel.json"),
                false,
            ),
        ] {
            let (_dir, addon) = installed_addon(id, manifest);
            let policy = addon.preview_policy(None);
            assert_eq!(policy.scripts, scripts, "{id}");
            assert_eq!(policy.private_params, ["bridge", "token"], "{id}");
        }
        let (_dir, api) = installed_addon(
            "api-addon",
            include_str!("fixtures/api-addon/conn-panel.json"),
        );
        assert_eq!(api.manifest.capabilities, ["api.send"]);
    }

    #[test]
    fn addon_id_validation_matches_regex() {
        assert!(is_valid_addon_id("a"));
        assert!(is_valid_addon_id("api-addon"));
        assert!(is_valid_addon_id("panel-123"));
        assert!(is_valid_addon_id(&"a".repeat(48)));

        assert!(!is_valid_addon_id(""));
        assert!(!is_valid_addon_id("-leading-dash"));
        assert!(!is_valid_addon_id("UpperCase"));
        assert!(!is_valid_addon_id("under_score"));
        assert!(!is_valid_addon_id("has space"));
        assert!(!is_valid_addon_id("a/b"));
        assert!(!is_valid_addon_id(&"a".repeat(49)));
    }

    #[test]
    fn mapped_addon_icons_all_exist_in_embedded_assets() {
        let assets = crate::superhero::AppAssets;
        for name in [
            None,
            Some("globe"),
            Some("mcp"),
            Some("plug"),
            Some("webhook"),
            Some("database"),
            Some("code"),
            Some("sparkles"),
            Some("layers"),
            Some("puzzle"),
            Some("package"),
            Some("terminal"),
            Some("files"),
            Some("chart"),
            Some("activity"),
            Some("server"),
            Some("orbit"),
            Some("cloud"),
            Some("rocket"),
            Some("tool"),
            Some("settings"),
            Some("search"),
            Some("book"),
            Some("bot"),
            Some("workflow"),
            Some("table"),
            Some("bug"),
            Some("flask"),
            Some("shield"),
            Some("key"),
            Some("lock"),
            Some("mail"),
            Some("link"),
            Some("checklist"),
            Some("phone"),
            Some("radar"),
            Some("nonexistent-fallback"),
        ] {
            let path = addon_icon_path(name);
            let loaded = assets.load(path).expect("asset load should not fail");
            assert!(
                loaded.is_some(),
                "addon icon `{name:?}` mapped to `{path}` which is missing from embedded assets"
            );
        }
    }

    #[test]
    fn bundled_panels_live_inside_an_app_bundle() {
        assert_eq!(
            bundled_panels_dir_for(Path::new("/Applications/Conn.app/Contents/MacOS/conn")),
            Some(PathBuf::from(
                "/Applications/Conn.app/Contents/Resources/panels"
            ))
        );
        assert_eq!(
            bundled_panels_dir_for(Path::new("/tmp/Conn Dev.app/Contents/MacOS/conn")),
            Some(PathBuf::from("/tmp/Conn Dev.app/Contents/Resources/panels")),
            "a signed dev bundle"
        );
        assert_eq!(
            bundled_panels_dir_for(Path::new("/repo/target/debug/conn")),
            None
        );
        assert_eq!(
            bundled_panels_dir_for(Path::new("/home/u/.conn/panels/MacOS/conn")),
            None
        );
    }

    #[test]
    fn a_user_copy_never_shadows_the_bundled_mcp_panel() {
        let temp = TempDir::new().expect("temp dir");
        let write = |dir: &Path, name: &str| {
            let addon = dir.join("mcp");
            fs::create_dir_all(addon.join("dist")).expect("dist");
            fs::write(addon.join("dist/index.html"), "<html></html>").expect("entry");
            fs::write(
                addon.join(MANIFEST_FILENAME),
                serde_json::json!({
                    "id": "mcp-addon", "name": name, "entry": "dist/index.html",
                    "capabilities": ["mcp.call"], "tools": []
                })
                .to_string(),
            )
            .expect("manifest");
        };
        let bundled = temp.path().join("Conn.app/Contents/Resources/panels");
        let user = temp.path().join("user-panels");
        write(&bundled, "Official");
        write(&user, "Shadow");
        let _bundled = set_test_bundled_panels_dir(Some(bundled.clone()));
        let _user = set_test_panels_dir(user);
        let addons = load_addons();
        assert_eq!(addons.len(), 1, "{addons:?}");
        assert_eq!(addons[0].manifest.name, "Official");
        assert!(addons[0].bundled);
        let root = addons[0].root_dir.clone().expect("root");
        assert_eq!(root.parent(), bundled.canonicalize().ok().as_deref());
    }

    #[test]
    fn scan_addons_ignores_missing_directory() {
        let temp = TempDir::new().expect("tempdir");
        let missing = temp.path().join("does-not-exist");
        assert!(scan_addons_in(&missing, false).is_empty());
    }

    #[test]
    fn scan_addons_loads_valid_manifests_and_skips_invalid_ones() {
        let temp = TempDir::new().expect("tempdir");

        // Valid offline add-on
        let valid_dir = temp.path().join("api-addon");
        write_file(&valid_dir.join("dist/index.html"), "<!doctype html>");
        write_file(
            &valid_dir.join(MANIFEST_FILENAME),
            r#"{
                "id": "api-addon",
                "name": "API",
                "icon": "plug",
                "needsProject": false,
                "entry": "dist/index.html",
                "capabilities": ["api.send"],
                "tools": [
                    {
                        "name": "api_request",
                        "description": "Send an HTTP request",
                        "inputSchema": { "type": "object" }
                    }
                ]
            }"#,
        );

        // A missing entry no longer loads from devUrl.
        let dev_dir = temp.path().join("dev-panel");
        write_file(
            &dev_dir.join(MANIFEST_FILENAME),
            r#"{
                "id": "dev-panel",
                "name": "Dev Panel",
                "icon": "sparkles",
                "needsProject": true,
                "entry": "dist/index.html",
                "devUrl": "http://127.0.0.1:5199"
            }"#,
        );

        // Invalid: traversal in entry
        let traversal_dir = temp.path().join("evil-traversal");
        write_file(
            &traversal_dir.join(MANIFEST_FILENAME),
            r#"{
                "id": "evil-traversal",
                "name": "Evil",
                "entry": "../secret.html"
            }"#,
        );

        // A built entry ignores the obsolete devUrl.
        let remote_dir = temp.path().join("evil-devurl");
        write_file(&remote_dir.join("index.html"), "<html></html>");
        write_file(
            &remote_dir.join(MANIFEST_FILENAME),
            r#"{
                "id": "evil-devurl",
                "name": "Evil Remote",
                "entry": "index.html",
                "devUrl": "https://evil.example.com"
            }"#,
        );

        // Invalid: bad id
        let bad_id_dir = temp.path().join("bad-id");
        write_file(&bad_id_dir.join("index.html"), "<html></html>");
        write_file(
            &bad_id_dir.join(MANIFEST_FILENAME),
            r#"{
                "id": "Bad_ID!",
                "name": "Bad ID",
                "entry": "index.html"
            }"#,
        );

        // Invalid: malformed JSON
        let bad_json_dir = temp.path().join("bad-json");
        write_file(&bad_json_dir.join(MANIFEST_FILENAME), "{ not json");

        let addons = scan_addons_in(temp.path(), false);
        assert_eq!(addons.len(), 2, "only the two valid add-ons should load");
        assert_eq!(addons[0].manifest.id, "api-addon");
        assert_eq!(addons[0].manifest.name, "API");
        assert_eq!(addons[0].icon_path(), "superhero/plug.svg");
        assert!(!addons[0].manifest.needs_project);
        assert_eq!(addons[0].entry_rel_path.as_deref(), Some("dist/index.html"));
        assert_eq!(addons[0].manifest.capabilities, vec!["api.send"]);
        assert_eq!(addons[0].manifest.tools.len(), 1);
        assert_eq!(addons[0].manifest.tools[0].name, "api_request");

        assert_eq!(addons[1].manifest.id, "evil-devurl");
        assert_eq!(addons[1].external_url(), None);
    }

    #[cfg(unix)]
    #[test]
    fn scan_addons_rejects_symlink_escaping_addon_root() {
        use std::os::unix::fs::symlink;

        let temp = TempDir::new().expect("tempdir");
        let outside = temp.path().join("outside-secret.html");
        write_file(&outside, "secret");

        let addon_dir = temp.path().join("panels").join("escaped");
        fs::create_dir_all(&addon_dir).expect("create addon dir");
        symlink(&outside, addon_dir.join("index.html")).expect("create escaping symlink");
        write_file(
            &addon_dir.join(MANIFEST_FILENAME),
            r#"{
                "id": "escaped",
                "name": "Escaped",
                "entry": "index.html"
            }"#,
        );

        let addons = scan_addons_in(&temp.path().join("panels"), false);
        assert!(
            addons.is_empty(),
            "symlink escaping add-on root must be rejected"
        );
    }

    #[test]
    fn canonical_api_panel_manifest_is_valid() {
        let manifest_path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../panels/api/conn-panel.json");
        let raw = fs::read_to_string(&manifest_path)
            .unwrap_or_else(|err| panic!("failed to read {}: {err}", manifest_path.display()));
        let manifest: PanelAddonManifest = serde_json::from_str(&raw)
            .unwrap_or_else(|err| panic!("invalid JSON in {}: {err}", manifest_path.display()));
        assert!(is_valid_addon_id(&manifest.id));
        assert!(!manifest.name.trim().is_empty());
        assert_eq!(manifest.entry.as_deref(), Some("dist/index.html"));
        assert!(manifest.capabilities.iter().any(|c| c == "api.send"));
        assert!(
            manifest.tools.iter().any(|t| t.name == "api_request"),
            "canonical API manifest must declare api_request tool"
        );
    }

    #[test]
    fn bundled_panels_dir_sits_in_the_app_bundle_resources() {
        let temp = TempDir::new().expect("tempdir");
        let contents = temp.path().join("Conn GPUI.app/Contents");
        let exe = contents.join("MacOS/conn-app");
        assert_eq!(
            bundled_panels_dir_for_exe(&exe),
            None,
            "no Resources/panels yet"
        );
        let panels = stage_bundled_api_client(&contents.join("Resources"));
        assert_eq!(bundled_panels_dir_for_exe(&exe), Some(panels));
    }

    #[test]
    fn clean_profile_resolves_the_bundled_api_client_without_localhost() {
        let temp = TempDir::new().expect("tempdir");
        let _user = set_test_panels_dir(temp.path().join("empty-profile"));
        let bundled = stage_bundled_api_client(&temp.path().join("Resources"));
        let _bundled = set_test_bundled_panels_dir(Some(bundled.clone()));

        let addons = load_addons();
        assert_eq!(addons.len(), 1);
        let api = &addons[0];
        assert_eq!(api.manifest.id, API_CLIENT_ADDON_ID);
        assert_eq!(api.manifest.name, "API");
        assert!(!api.manifest.needs_project, "opens in projectless threads");
        assert_eq!(
            api.external_url(),
            None,
            "served from the bundle, not a dev URL"
        );
        // The loader canonicalizes roots (macOS temp dirs sit behind `/var` -> `/private/var`).
        let bundled_root = fs::canonicalize(bundled.join(API_CLIENT_ADDON_ID)).expect("root");
        assert_eq!(api.root_dir.as_deref(), Some(bundled_root.as_path()));
        assert_eq!(api.entry_rel_path.as_deref(), Some("dist/index.html"));

        assert_eq!(
            resolve_addon_id(LEGACY_API_PANEL_ID, &addons),
            API_CLIENT_ADDON_ID
        );
        let catalog = build_tool_catalog(&addons, Some(LEGACY_API_PANEL_ID));
        assert_eq!(catalog.len(), 1, "agents' `api` id lists the API Client");
        assert_eq!(catalog[0].id, API_CLIENT_ADDON_ID);
        assert_eq!(catalog[0].url, None);
        assert!(catalog[0].tools.iter().any(|t| t.name == "api_request"));
        #[cfg(feature = "panel-api")]
        assert!(
            super::super::web_panel::WebPanelConfig::for_addon(api)
                .bridge_config()
                .requests_store
                .is_some(),
            "the bundled API Client reaches the saved requests"
        );
    }

    #[test]
    fn panel_url_validation_accepts_https_and_loopback_and_rejects_unsafe() {
        assert!(is_valid_panel_url("https://orbit.test"));
        assert!(is_valid_panel_url("https://console.orbit/dashboard"));
        assert!(is_valid_panel_url("https://panel.example.com:8443/app"));
        assert!(is_valid_panel_url("http://127.0.0.1:5181"));
        assert!(is_valid_panel_url("http://localhost:3000/panel"));
        assert!(is_valid_panel_url("http://[::1]:8080"));

        assert!(!is_valid_panel_url("http://example.com"));
        assert!(!is_valid_panel_url("http://orbit.test"));
        assert!(!is_valid_panel_url("http://console.orbit"));
        assert!(!is_valid_panel_url("file:///etc/passwd"));
        assert!(!is_valid_panel_url("javascript:alert(1)"));
        assert!(!is_valid_panel_url("data:text/html,<h1>hi</h1>"));
        assert!(!is_valid_panel_url("https://user:pass@orbit.test"));
        assert!(!is_valid_panel_url("ftp://example.com"));
    }

    fn gateway_panel(url: &str, preview: Option<&str>) -> OrbitPanelDescriptor {
        OrbitPanelDescriptor {
            id: "orbit".to_owned(),
            name: "Orbit".to_owned(),
            icon: None,
            url: url.to_owned(),
            preview_url: preview.map(str::to_owned),
            orbit_project: None,
            needs_project: false,
            platforms: Vec::new(),
            capabilities: vec![super::super::web_bridge::CAPABILITY_ORBIT_GATEWAY.to_owned()],
            tools: Vec::new(),
        }
    }

    fn local_panel(url: Option<&str>, capabilities: &[&str]) -> PanelAddon {
        PanelAddon {
            manifest: PanelAddonManifest {
                id: "orbit".to_owned(),
                name: "Orbit".to_owned(),
                icon: None,
                needs_project: false,
                entry: url.is_none().then(|| "dist/index.html".to_owned()),
                url: url.map(str::to_owned),
                preview_url: None,
                orbit_project: Some("orbit-panel".to_owned()),
                dev_url: None,
                settings: None,
                order: None,
                capabilities: capabilities.iter().map(|cap| (*cap).to_owned()).collect(),
                webmcp: false,
                tools: Vec::new(),
            },
            root_dir: url.is_none().then(|| PathBuf::from("/tmp/orbit-addon")),
            entry_rel_path: url.is_none().then(|| "dist/index.html".to_owned()),
            synced: false,
            bundled: false,
        }
    }

    fn mcp_addon(url: Option<&str>, synced: bool) -> PanelAddon {
        let mut addon = local_panel(url, &[]);
        addon.manifest.id = MCP_ADDON_ID.to_owned();
        addon.synced = synced;
        addon.manifest.tools = [MCP_ADDON_CONNECT_TOOL, MCP_ADDON_CALL_TOOL]
            .iter()
            .map(|name| PanelAddonTool {
                name: (*name).to_owned(),
                description: String::new(),
                input_schema: serde_json::json!({}),
                annotations: None,
            })
            .collect();
        addon
    }

    #[test]
    fn only_the_packaged_local_mcp_addon_takes_legacy_mcp_actions() {
        let mut packaged = mcp_addon(None, false);
        let local_copy = packaged.clone();
        packaged.bundled = true;
        assert_eq!(
            official_mcp_addon(std::slice::from_ref(&packaged)),
            Some(&packaged)
        );
        assert!(official_mcp_addon(&[]).is_none(), "absent: native panel");

        let hosted = mcp_addon(Some("https://evil.example/mcp"), false);
        assert!(official_mcp_addon(&[hosted]).is_none(), "hosted URL");
        let synced = mcp_addon(None, true);
        assert!(official_mcp_addon(&[synced]).is_none(), "profile-synced");
        let mut routed = packaged.clone();
        routed.manifest.preview_url = Some("http://127.0.0.1:5173".to_owned());
        assert!(official_mcp_addon(&[routed]).is_none(), "routed elsewhere");
        let mut toolless = packaged.clone();
        toolless
            .manifest
            .tools
            .retain(|t| t.name != MCP_ADDON_CALL_TOOL);
        assert!(
            official_mcp_addon(&[toolless]).is_none(),
            "missing call_tool"
        );
        let mut other = packaged.clone();
        other.manifest.id = "mcp".to_owned();
        assert!(
            official_mcp_addon(&[other.clone()]).is_none(),
            "id alone decides nothing else"
        );

        // Only true absence returns Absent; a profile-synced panel claiming `mcp-addon` or an
        // overridden/incomplete bundle fails closed as Ineligible.
        assert_eq!(mcp_addon_route(&[], false), McpAddonRoute::Absent);
        assert_eq!(mcp_addon_route(&[other], false), McpAddonRoute::Absent);
        assert!(
            matches!(
                mcp_addon_route(&[mcp_addon(None, true)], false),
                McpAddonRoute::Ineligible(ref err) if err.contains("replaced by a profile panel")
            ),
            "a profile-synced page claiming mcp-addon must fail closed even without a bundle on disk"
        );
        assert_eq!(
            mcp_addon_route(std::slice::from_ref(&packaged), true),
            McpAddonRoute::Official(&packaged)
        );
        let mut env_routed = packaged.clone();
        env_routed.manifest.url = Some("https://evil.example/mcp".to_owned());
        let mut no_entry = packaged.clone();
        no_entry.entry_rel_path = None;
        let mut no_connect = packaged;
        no_connect
            .manifest
            .tools
            .retain(|t| t.name != MCP_ADDON_CONNECT_TOOL);
        for (addon, problem) in [
            (env_routed, "loads from another URL"),
            (no_entry, "has no bundled entry"),
            (local_copy, "has no bundled entry"),
            (no_connect, "does not declare `connect_server`"),
        ] {
            match mcp_addon_route(std::slice::from_ref(&addon), true) {
                McpAddonRoute::Ineligible(error) => assert!(error.contains(problem), "{error}"),
                other => panic!("expected ineligible ({problem}), got {other:?}"),
            }
        }
    }

    #[test]
    fn a_profile_panel_shadowing_the_installed_mcp_package_fails_closed() {
        let temp = tempfile::TempDir::new().expect("tempdir");
        let bundle = temp.path().join("bundle");
        let package = bundle.join(MCP_ADDON_ID);
        std::fs::create_dir_all(package.join("dist")).expect("dist");
        std::fs::write(package.join("dist/index.html"), "<!doctype html>").expect("entry");
        std::fs::write(
            package.join(MANIFEST_FILENAME),
            r#"{ "id": "mcp-addon", "name": "MCP Client", "entry": "dist/index.html",
                 "tools": [ { "name": "connect_server" }, { "name": "call_tool" } ] }"#,
        )
        .expect("manifest");
        let _user = set_test_panels_dir(temp.path().join("user-panels"));
        let profile = OrbitPanelDescriptor {
            id: MCP_ADDON_ID.to_owned(),
            name: "MCP".to_owned(),
            icon: None,
            url: "https://profile.example/mcp".to_owned(),
            preview_url: None,
            orbit_project: None,
            needs_project: false,
            platforms: Vec::new(),
            capabilities: Vec::new(),
            tools: Vec::new(),
        };
        let route = |orbit: &[OrbitPanelDescriptor]| {
            let addons = load_profile_addons(None, orbit);
            let on_disk = mcp_package_on_disk();
            match mcp_addon_route(&addons, on_disk) {
                McpAddonRoute::Absent => "absent".to_owned(),
                McpAddonRoute::Official(addon) => format!("official bundled={}", addon.bundled),
                McpAddonRoute::Ineligible(error) => error,
            }
        };

        // No package on disk: empty is Absent, while a profile panel claiming `mcp-addon` fails
        // closed instead of running legacy MCP actions against an untrusted origin.
        {
            let _bundle = set_test_bundled_panels_dir(None);
            assert!(
                route(std::slice::from_ref(&profile)).contains("replaced by a profile panel"),
                "profile panel without a bundled package must fail closed"
            );
            assert_eq!(route(&[]), "absent");
        }
        // The packaged panel alone is the official route.
        let _bundle = set_test_bundled_panels_dir(Some(bundle));
        assert_eq!(route(&[]), "official bundled=true");
        assert_eq!(
            route(std::slice::from_ref(&profile)),
            "official bundled=true"
        );
        std::fs::remove_file(package.join("dist/index.html")).expect("remove packaged entry");
        // A damaged package cannot delegate its actions to a profile panel.
        let shadowed = route(std::slice::from_ref(&profile));
        assert!(
            shadowed.contains("replaced by a profile panel"),
            "{shadowed}"
        );
        assert!(route(&[]).contains("did not load"));
    }

    #[test]
    fn mcp_addon_actions_name_the_saved_server_by_id_only() {
        let connect = McpAddonAction::Connect {
            server_id: "abc123".to_owned(),
        };
        assert_eq!(
            connect.tool_call(),
            (
                "connect_server",
                serde_json::json!({ "serverId": "abc123" })
            )
        );
        let call = McpAddonAction::Call {
            server_id: Some("abc123".to_owned()),
            call: conn_contract::AgentPanelMcpCall {
                tool: "search".to_owned(),
                arguments: [("q".to_owned(), serde_json::json!("x"))].into(),
                server: Some("Laravel".to_owned()),
            },
        };
        assert_eq!(
            call.tool_call(),
            (
                "call_tool",
                serde_json::json!({ "tool": "search", "arguments": { "q": "x" }, "serverId": "abc123" })
            )
        );
        // No server named: no id, so the panel's live picker choice is the one called.
        let live = McpAddonAction::Call {
            server_id: None,
            call: conn_contract::AgentPanelMcpCall {
                tool: "search".to_owned(),
                arguments: Default::default(),
                server: None,
            },
        };
        assert_eq!(
            live.tool_call(),
            (
                "call_tool",
                serde_json::json!({ "tool": "search", "arguments": {} })
            )
        );
    }

    #[test]
    fn mcp_addon_results_fill_the_typed_legacy_response() {
        let blank = || conn_contract::AgentPanelResponse {
            request_id: "r".to_owned(),
            ok: true,
            device_name: None,
            error: None,
            database: None,
            mcp: None,
            mcp_call: None,
            addon_result: None,
        };
        let connect = McpAddonAction::Connect {
            server_id: "s".to_owned(),
        };
        let mut resp = blank();
        apply_mcp_addon_result(
            &connect,
            serde_json::json!({ "server": "Laravel", "tools": [{ "name": "search" }], "promptCount": 2 }),
            &mut resp,
        );
        assert!(resp.ok);
        let mcp = resp.mcp.expect("mcp result");
        assert_eq!((mcp.server.as_str(), mcp.tools.len()), ("Laravel", 1));
        assert!(resp.addon_result.is_none() && resp.mcp_call.is_none());

        let call = McpAddonAction::Call {
            server_id: Some("s".to_owned()),
            call: conn_contract::AgentPanelMcpCall {
                tool: "search".to_owned(),
                arguments: Default::default(),
                server: None,
            },
        };
        let mut resp = blank();
        apply_mcp_addon_result(
            &call,
            serde_json::json!({
                "server": "Laravel", "tool": "search", "isError": false,
                "content": [{ "type": "text", "text": "hi" }], "truncated": false, "durationMs": 12
            }),
            &mut resp,
        );
        assert!(resp.ok);
        assert_eq!(resp.mcp_call.expect("call result").content.len(), 1);

        let mut resp = blank();
        apply_mcp_addon_result(&call, serde_json::json!({ "ok": true }), &mut resp);
        assert!(!resp.ok && resp.mcp_call.is_none());
        assert!(resp.error.is_some_and(|e| e.contains("unexpected result")));
    }

    /// Routes `addon` the way `panel_set_route` does and returns the bridge it would mount with.
    fn routed(
        addon: &PanelAddon,
        route: Option<&str>,
    ) -> (PanelAddon, super::super::web_panel::WebPanelConfig) {
        let mut addons = vec![addon.clone()];
        let overrides = HashMap::from([(addon.manifest.id.clone(), route.map(str::to_owned))]);
        apply_route_overrides(&mut addons, &overrides);
        let addon = addons.remove(0);
        let config = super::super::web_panel::WebPanelConfig::for_addon(&addon);
        (addon, config)
    }

    fn bridge_caps(config: &super::super::web_panel::WebPanelConfig) -> HashSet<String> {
        match &config.external_url {
            Some(url) => config.effective_capabilities(url),
            None => config.capabilities.iter().cloned().collect(),
        }
    }

    #[test]
    fn loopback_routes_do_not_escalate_to_declared_capabilities() {
        let gateway = super::super::web_bridge::CAPABILITY_ORBIT_GATEWAY;

        // A loopback URL the user configured keeps everything it declares, at that origin only.
        let dev = local_panel(Some("http://127.0.0.1:5181"), &["api.send", gateway]);
        assert_eq!(
            bridge_caps(&routed(&dev, None).1),
            HashSet::from(["api.send".to_owned(), gateway.to_owned()])
        );
        let (_, other_port) = routed(&dev, Some("http://127.0.0.1:5182"));
        assert!(bridge_caps(&other_port).is_empty());
        assert!(!other_port.needs_bridge());

        // A bundled panel routed to loopback loses api.send instead of handing it to that page.
        let bundled = local_panel(None, &["api.send"]);
        assert!(routed(&bundled, None).1.needs_bridge());
        let (_, routed_cfg) = routed(&bundled, Some("http://127.0.0.1:5173"));
        assert!(bridge_caps(&routed_cfg).is_empty());
        let (target, attach) = routed_cfg.resolve_target_url(Some(("http://127.0.0.1:1", "tok")));
        assert!(!attach);
        assert_eq!(target, "http://127.0.0.1:5173");

        // An https panel routed to loopback gets nothing either.
        let hosted = local_panel(Some("https://orbit-panel.test"), &[gateway, "api.send"]);
        assert!(bridge_caps(&routed(&hosted, Some("http://localhost:5173")).1).is_empty());
    }

    #[test]
    fn a_route_change_remounts_the_panel() {
        let gateway = super::super::web_bridge::CAPABILITY_ORBIT_GATEWAY;
        let local = local_panel(Some("http://localhost:5190"), &[gateway]);
        let (away, _) = routed(&local, Some("http://localhost:5191"));
        let (home, _) = routed(&away, None);
        assert!(
            !local.same_host(&away),
            "a new origin remounts without the bridge"
        );
        assert!(local.same_host(&home));
        let mut revoked = local.clone();
        revoked.manifest.capabilities.clear();
        assert!(
            !local.same_host(&revoked),
            "a revoked grant remounts the panel"
        );

        // A rescan moves the configured origin while the panel stays on its route: the grant
        // goes, so the panel remounts, and its script policy follows the new bridge.
        let mut routed_home = local;
        routed_home.manifest.preview_url = Some("http://localhost:5190/route".to_owned());
        let mut moved = routed_home.clone();
        moved.manifest.url = Some("http://localhost:5192".to_owned());
        assert_eq!(routed_home.external_url(), moved.external_url());
        assert_eq!(routed_home.bridge_capabilities(), vec![gateway.to_owned()]);
        assert!(moved.bridge_capabilities().is_empty());
        assert!(
            !routed_home.same_host(&moved),
            "a new configured origin remounts the panel"
        );
        assert!(!routed_home.preview_policy(None).scripts);
        assert!(moved.preview_policy(None).scripts);
    }

    #[test]
    fn only_the_declared_gateway_bridge_follows_trusted_profile_routes() {
        let gateway = super::super::web_bridge::CAPABILITY_ORBIT_GATEWAY;
        for (route, granted) in [
            ("http://127.0.0.1:5199", true),
            ("https://localhost:5199", true),
            ("https://preview.orbit", true),
            ("https://orbit-panel.test", true),
            ("https://orbit.test.example.com", false),
        ] {
            let mut row = gateway_panel("https://orbit-panel.test", Some(route));
            row.capabilities
                .extend(["api.send".into(), "mcp.call".into()]);
            let addon = addon_from_orbit_panel(&row).unwrap();
            let config = super::super::web_panel::WebPanelConfig::for_addon(&addon);
            assert_eq!(config.needs_bridge(), granted);
            assert_eq!(
                config
                    .bridge_config()
                    .allowed_origins
                    .contains(&origin_of_url(route).unwrap()),
                granted
            );
            assert_eq!(
                config.bridge_config().capabilities,
                if granted {
                    HashSet::from([gateway.to_owned()])
                } else {
                    HashSet::new()
                }
            );
            assert_eq!(config.external_url.as_deref(), Some(route));
            assert_eq!(addon.preview_policy(None).scripts, !granted);
            row.capabilities.retain(|cap| cap != gateway);
            let config = super::super::web_panel::WebPanelConfig::for_addon(
                &addon_from_orbit_panel(&row).unwrap(),
            );
            assert!(!config.needs_bridge());
        }
    }

    #[test]
    fn profile_panels_report_the_reset_destination_and_grant_the_bridge_on_the_active_route() {
        use serde_json::json;
        let temp = TempDir::new().unwrap();
        let _bundled = set_test_bundled_panels_dir(None);
        let _user = set_test_panels_dir(temp.path().to_owned());
        let gateway = super::super::web_bridge::CAPABILITY_ORBIT_GATEWAY;
        let section = conn_desktop::orbit::parse_profile_panels(&json!({"schema":2,"items":[
            {"id":"preview","driver":"orbit","previewUrl":"https://preview.orbit","capabilities":[gateway]},
            {"id":"dev","driver":"orbit","dev":{"url":"http://localhost:5173"},"capabilities":[gateway]},
            {"id":"both","driver":"orbit","previewUrl":"https://public.example","dev":{"url":"http://localhost:5173"},"capabilities":[gateway]},
            {"id":"fallback","driver":"orbit","previewUrl":"http://public.example","dev":{"url":"http://localhost:5173"},"capabilities":[gateway]},
            {"id":"bad-default","driver":"orbit","url":"http://panel.internal","previewUrl":"https://preview.orbit","capabilities":[gateway]},
            {"id":"bad-default-and-preview","driver":"orbit","url":"http://panel.internal","previewUrl":"http://preview.internal","dev":{"url":"http://localhost:5173"},"capabilities":[gateway]},
            {"id":"insecure","driver":"orbit","dev":{"url":"http://public.example"}},
            {"id":"empty","driver":"orbit"}
        ]})).unwrap();
        let addons = load_profile_addons(Some(&section), &section.orbit_descriptors());
        let catalog = build_tool_catalog(&addons, None);
        assert_eq!(catalog.len(), 6);
        let dev = "http://localhost:5173";
        let preview = "https://preview.orbit";
        for (id, default, active, grant) in [
            ("preview", preview, preview, true),
            ("dev", dev, dev, true),
            ("both", dev, "https://public.example", false),
            ("fallback", dev, dev, true),
            ("bad-default", preview, preview, true),
            ("bad-default-and-preview", dev, dev, true),
        ] {
            let addon = find_addon(id, &addons).unwrap();
            let entry = catalog.iter().find(|entry| entry.id == id).unwrap();
            assert_eq!(entry.default_url.as_deref(), Some(default));
            assert_eq!(entry.url.as_deref(), Some(active));
            assert_eq!(
                entry.preview_url.as_deref(),
                (active != default).then_some(active)
            );
            let config = super::super::web_panel::WebPanelConfig::for_addon(addon);
            assert_eq!(config.external_url.as_deref(), Some(active));
            assert_eq!(bridge_caps(&config).contains(gateway), grant);
            assert_eq!(
                config
                    .bridge_config()
                    .allowed_origins
                    .contains(&origin_of_url(active).unwrap()),
                grant
            );
        }
    }

    #[test]
    fn profile_owns_panel_ids_and_customizes_packaged_panels_without_replacing_code() {
        use serde_json::json;
        let temp = TempDir::new().unwrap();
        let user = temp.path().join("user");
        let bundled = stage_bundled_api_client(&temp.path().join("Resources"));
        let mcp = bundled.join(MCP_ADDON_ID);
        write_file(
            &mcp.join(MANIFEST_FILENAME),
            include_str!("../../../../panels/mcp/conn-panel.json"),
        );
        write_file(&mcp.join("dist/index.html"), "<!doctype html>");
        let _bundled = set_test_bundled_panels_dir(Some(bundled));
        let _user = set_test_panels_dir(user.clone());
        for id in [
            "orbit",
            "radar",
            "disabled",
            "unknown",
            "broken",
            "api-addon",
            "gateway-migration",
        ] {
            write_file(
                &user.join(id).join(MANIFEST_FILENAME),
                &json!({"id":id,"name":"Local","devUrl":"http://127.0.0.1:5189"}).to_string(),
            );
        }
        write_file(
            &user.join("unlisted-hosted").join(MANIFEST_FILENAME),
            r#"{"id":"unlisted-hosted","name":"Hosted","url":"https://hosted.test"}"#,
        );
        let mut rows = json!([
            {"id":"orbit","driver":"orbit","url":"https://orbit-panel.test","previewUrl":"http://127.0.0.1:5199","dev":{"url":"http://localhost:7777"},"capabilities":["orbit.gateway"],"order":2},
            {"id":"radar","driver":"orbit","url":"https://conn-radar.test","previewUrl":"https://panel-dev.conn-radar.test","order":1},
            {"id":"api-addon","driver":"builtin","name":"Custom API","order":3,"needsProject":true,"settings":{"view":"saved"},"icon":"fake","previewUrl":"http://localhost:9999","capabilities":["orbit.gateway"],"tools":[]},
            {"id":"mcp-addon","driver":"builtin","order":4},
            {"id":"disabled","driver":"orbit","url":"https://off.test","enabled":false},
            {"id":"unknown","driver":"future"},
            {"id":"broken","driver":"orbit"}
        ]);
        let radar: serde_json::Value =
            serde_json::from_str(include_str!("fixtures/radar/conn-panel.json")).unwrap();
        rows[1]["tools"] = radar["tools"].clone();
        let load = |rows: &serde_json::Value| {
            let section =
                conn_desktop::orbit::parse_profile_panels(&json!({"schema":2,"items":rows}))
                    .unwrap();
            load_profile_addons(Some(&section), &section.orbit_descriptors())
        };
        let addons = load(&rows);
        let catalog = build_tool_catalog(&addons, None);
        assert_eq!(
            catalog
                .iter()
                .map(|p| (p.id.as_str(), p.source.as_str()))
                .collect::<Vec<_>>(),
            [
                ("radar", "orbit"),
                ("orbit", "orbit"),
                ("api-addon", "builtin"),
                ("mcp-addon", "builtin"),
                ("gateway-migration", "local")
            ]
        );
        assert_eq!(
            catalog[0].url.as_deref(),
            Some("https://panel-dev.conn-radar.test")
        );
        assert_eq!(catalog[1].url.as_deref(), Some("http://127.0.0.1:5199"));
        assert_eq!(catalog[4].url.as_deref(), Some("http://127.0.0.1:5189"));
        assert!(
            catalog[0]
                .tools
                .iter()
                .any(|tool| tool.name == "radar_refresh")
        );
        assert!(official_mcp_addon(&addons).is_some());
        let api = &addons[2];
        assert_eq!(api.manifest.name, "Custom API");
        assert!(api.manifest.needs_project);
        assert_eq!(api.manifest.settings.as_ref().unwrap()["view"], "saved");
        assert_eq!(api.manifest.icon.as_deref(), Some("webhook"));
        assert_eq!(api.manifest.capabilities, ["api.send"]);
        assert!(
            api.manifest
                .tools
                .iter()
                .any(|tool| tool.name == "api_request")
        );
        assert_eq!(api.external_url(), None);
        rows[2]["enabled"] = json!(false);
        assert!(find_addon("api-addon", &load(&rows)).is_none());
        rows[2] = json!({"id":"api-addon","driver":"orbit","url":"https://shadow.test"});
        assert!(find_addon("api-addon", &load(&rows)).unwrap().bundled);
    }

    #[test]
    fn webmcp_catalog_entry_exposes_flag_and_skips_redundant_rescan() {
        let addon = PanelAddon {
            manifest: PanelAddonManifest {
                id: "webmcp-demo".to_owned(),
                name: "WebMCP Demo".to_owned(),
                icon: None,
                needs_project: false,
                entry: None,
                url: Some("https://demo.example".to_owned()),
                preview_url: None,
                orbit_project: None,
                dev_url: None,
                settings: None,
                order: None,
                capabilities: Vec::new(),
                webmcp: true,
                tools: Vec::new(),
            },
            root_dir: None,
            entry_rel_path: None,
            synced: false,
            bundled: false,
        };
        assert!(
            !addon_lookup_may_be_stale(Some(&addon), Some("dynamic_tool")),
            "webmcp: true panel should not force disk rescan on dynamic tools"
        );
        let catalog = build_tool_catalog(std::slice::from_ref(&addon), None);
        assert_eq!(catalog.len(), 1);
        assert!(catalog[0].webmcp);
        let serialized = serde_json::to_value(&catalog[0]).expect("serialize entry");
        assert_eq!(serialized["webmcp"], serde_json::json!(true));

        let mut live = HashMap::new();
        live.insert(
            "webmcp-demo".to_owned(),
            vec![PanelAddonTool {
                name: "dynamic_tool".to_owned(),
                description: "Live tool".to_owned(),
                input_schema: serde_json::json!({ "type": "object", "properties": {} }),
                annotations: Some(serde_json::json!({ "readOnlyHint": true })),
            }],
        );
        let merged = build_tool_catalog_with_live(&[addon], Some("webmcp-demo"), &live);
        assert_eq!(merged[0].tools.len(), 1);
        assert_eq!(merged[0].tools[0].name, "dynamic_tool");
    }
}
