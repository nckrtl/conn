//! The profile's schema-2 panel list. Writes start from the original JSON so extensions
//! and unsupported rows survive edits by clients that cannot decode them.

use super::{
    MAX_CONFLICT_ATTEMPTS, MAX_PROFILE_PANELS, OrbitProfileClient, OrbitProfileSettings,
    PANELS_SECTION, ProfileError, ProfileResult, SectionPatch, gateway_value, invalid,
};
use crate::panels::{OrbitPanelDescriptor, decode_panel, is_valid_panel_url, panel_to_wire};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::value::{RawValue, to_raw_value};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashSet};

const SCHEMA: i64 = 2;

type RawObject = IndexMap<String, Box<RawValue>>;

enum PanelUpdate {
    Patch,
    Unchanged,
    MissingItem,
}

#[derive(Clone, Debug)]
pub struct ProfilePanelsSection {
    fields: RawObject,
    rows: Vec<Box<RawValue>>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(
    tag = "driver",
    rename_all = "lowercase",
    rename_all_fields = "camelCase"
)]
pub enum PanelDriver {
    Builtin,
    Orbit {
        url: Option<String>,
        #[serde(alias = "preview_url")]
        preview_url: Option<String>,
        dev: Option<Value>,
        #[serde(alias = "orbit_project")]
        orbit_project: Option<String>,
        /// Tool descriptors can contain arbitrary schemas and extension properties.
        #[serde(default)]
        tools: Vec<Value>,
    },
}

impl PanelDriver {
    /// The route to load after clearing a preview override.
    fn default_url(&self) -> Option<&str> {
        let Self::Orbit { url, dev, .. } = self else {
            return None;
        };
        let dev_url = dev
            .as_ref()
            .and_then(|dev| dev.get("url"))
            .and_then(Value::as_str);
        [url.as_deref(), dev_url]
            .into_iter()
            .flatten()
            .map(str::trim)
            .find(|url| is_valid_panel_url(url))
    }

    fn preview_url(&self) -> Option<&str> {
        let Self::Orbit { preview_url, .. } = self else {
            return None;
        };
        preview_url
            .as_deref()
            .map(str::trim)
            .filter(|url| is_valid_panel_url(url))
    }

    fn is_known(&self) -> bool {
        match self {
            Self::Builtin => true,
            // A declared URL still identifies an editable profile row even if Conn cannot load it.
            Self::Orbit { url, .. } => {
                url.as_deref().is_some_and(|url| !url.trim().is_empty())
                    || self.default_url().is_some()
                    || self.preview_url().is_some()
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PanelItem {
    pub id: String,
    #[serde(flatten)]
    pub driver: PanelDriver,
    pub name: Option<String>,
    pub icon: Option<String>,
    #[serde(default = "enabled_by_default")]
    pub enabled: bool,
    pub order: Option<i64>,
    #[serde(default, alias = "needs_project")]
    pub needs_project: bool,
    pub settings: Option<Map<String, Value>>,
}

fn enabled_by_default() -> bool {
    true
}

#[derive(Debug)]
pub enum ProfilePanelRow<'a> {
    Known(PanelItem),
    /// Unsupported driver, invalid id or a shape this client cannot use.
    Unknown(&'a RawValue),
}

fn decode_item(raw: &RawValue) -> ProfilePanelRow<'_> {
    if let Ok(item) = serde_json::from_str::<PanelItem>(raw.get())
        && item.driver.is_known()
        && (1..=64).contains(&item.id.len())
        && item
            .id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        ProfilePanelRow::Known(item)
    } else {
        ProfilePanelRow::Unknown(raw)
    }
}

/// A change to one property. Clearing an optional property removes its key.
#[derive(Debug, Clone)]
pub enum ProfilePanelEdit {
    Name(Option<String>),
    Icon(Option<String>),
    Enabled(bool),
    Order(Option<i64>),
    NeedsProject(bool),
    Settings(Option<Map<String, Value>>),
    Url(String),
    PreviewUrl(Option<String>),
    OrbitProject(Option<String>),
    Tools(Vec<Value>),
}

impl ProfilePanelEdit {
    fn field(&self, driver: &PanelDriver) -> Result<(&'static str, Option<Value>), ProfileError> {
        let field = match self {
            Self::Name(s) => ("name", s.clone().map(Value::String)),
            Self::Icon(s) => ("icon", s.clone().map(Value::String)),
            Self::Enabled(b) => ("enabled", Some(Value::Bool(*b))),
            Self::Order(n) => ("order", n.map(Value::from)),
            Self::NeedsProject(b) => ("needsProject", Some(Value::Bool(*b))),
            // Settings keys and tool schemas are opaque to the sync library.
            Self::Settings(map) => {
                return Ok((
                    "settings",
                    map.clone().filter(|m| !m.is_empty()).map(Value::Object),
                ));
            }
            Self::Tools(tools) if matches!(driver, PanelDriver::Orbit { .. }) => {
                return Ok(("tools", Some(Value::Array(tools.clone()))));
            }
            Self::Url(s) if matches!(driver, PanelDriver::Orbit { .. }) && !s.trim().is_empty() => {
                ("url", Some(Value::String(s.clone())))
            }
            Self::PreviewUrl(s) if matches!(driver, PanelDriver::Orbit { .. }) => {
                ("previewUrl", s.clone().map(Value::String))
            }
            Self::OrbitProject(s) if matches!(driver, PanelDriver::Orbit { .. }) => {
                ("orbitProject", s.clone().map(Value::String))
            }
            _ => return Err(invalid("panels item driver")),
        };
        let (key, value) = field;
        let normalized = value.map(|v| gateway_value(&v));
        Ok((key, normalized))
    }
}

/// Parse an in-memory settings document. Gateway reads retain the raw tokens via
/// [`OrbitProfileSettings::profile_panels`].
pub fn parse_profile_panels(value: &Value) -> Option<ProfilePanelsSection> {
    ProfilePanelsSection::from_json(&value.to_string())
}

impl OrbitProfileSettings {
    pub fn profile_panels(&self) -> ProfileResult<Option<ProfilePanelsSection>> {
        let parsed = match self.panels_json.as_deref() {
            Some(raw) => ProfilePanelsSection::from_json(raw),
            None => match self.document.get(PANELS_SECTION) {
                Some(raw) => parse_profile_panels(raw),
                None => return Ok(None),
            },
        };
        parsed.map(Some).ok_or_else(|| invalid("panels"))
    }
}

/// Encode the schema-2 section, carrying unknown values through as their original JSON.
pub fn profile_panels_to_wire(section: &ProfilePanelsSection) -> ProfileResult<Box<RawValue>> {
    let mut fields = section.fields.clone();
    fields.insert("items".into(), raw_value(&section.rows)?);
    raw_value(&fields)
}

fn raw_value(value: &impl Serialize) -> ProfileResult<Box<RawValue>> {
    to_raw_value(value).map_err(|_| invalid("panels"))
}

impl ProfilePanelsSection {
    pub fn from_json(json: &str) -> Option<Self> {
        let mut fields: RawObject = serde_json::from_str(json).ok()?;
        let schema: i64 = serde_json::from_str(fields.get("schema")?.get()).ok()?;
        if !matches!(schema, 1 | SCHEMA) {
            return None;
        }
        let items = fields.get_mut("items")?;
        let mut rows: Vec<Box<RawValue>> = serde_json::from_str(items.get()).ok()?;
        if rows.len() > MAX_PROFILE_PANELS {
            return None;
        }
        // Keep the slot in place for encoding, without retaining a second copy of the list.
        *items = RawValue::NULL.to_owned();
        fields.insert("schema".into(), to_raw_value(&SCHEMA).ok()?);
        for row in &mut rows {
            let Ok(mut object) = serde_json::from_str::<RawObject>(row.get()) else {
                continue;
            };
            if !object.contains_key("driver") {
                object.insert("driver".into(), to_raw_value("orbit").ok()?);
                let migrated = to_raw_value(&object).ok()?;
                if matches!(decode_item(&migrated), ProfilePanelRow::Known(_)) {
                    *row = migrated;
                }
            }
        }
        Some(Self { fields, rows })
    }

    pub fn items(&self) -> impl Iterator<Item = ProfilePanelRow<'_>> {
        self.rows.iter().map(|row| decode_item(row))
    }

    /// Disabled profile rows suppress discovery entries with the same id.
    pub fn disabled_ids(&self) -> HashSet<String> {
        self.items()
            .filter_map(|row| match row {
                ProfilePanelRow::Known(item) if !item.enabled => Some(item.id),
                _ => None,
            })
            .collect()
    }

    /// The existing web-panel UI consumes only usable Orbit descriptors.
    pub fn orbit_descriptors(&self) -> Vec<OrbitPanelDescriptor> {
        let mut seen = HashSet::new();
        self.rows
            .iter()
            .filter_map(|raw| {
                let ProfilePanelRow::Known(item) = decode_item(raw) else {
                    return None;
                };
                if !item.enabled
                    || !matches!(item.driver, PanelDriver::Orbit { .. })
                    || !seen.insert(item.id.clone())
                {
                    return None;
                }
                orbit_descriptor(raw, &item).filter(|panel| is_valid_panel_url(&panel.url))
            })
            .collect()
    }

    /// An id must identify a single row before we modify it.
    fn index(&self, id: &str) -> ProfileResult<Option<usize>> {
        let mut indices = self
            .rows
            .iter()
            .enumerate()
            .filter(|(_, row)| {
                serde_json::from_str::<RawObject>(row.get()).is_ok_and(|item| {
                    item.get("id").is_some_and(|raw| {
                        serde_json::from_str::<String>(raw.get()).is_ok_and(|value| value == id)
                    })
                })
            })
            .map(|(index, _)| index);
        let first = indices.next();
        if indices.next().is_some() {
            return Err(invalid("duplicate panels item id"));
        }
        Ok(first)
    }

    fn edit(&mut self, id: &str, edit: &ProfilePanelEdit) -> ProfileResult<PanelUpdate> {
        let Some(index) = self.index(id)? else {
            return Ok(PanelUpdate::MissingItem);
        };
        let row = &mut self.rows[index];
        let ProfilePanelRow::Known(item) = decode_item(row) else {
            return Err(invalid("panels item driver"));
        };
        let (key, value) = edit.field(&item.driver)?;
        if key == "previewUrl" {
            return edit_preview_url(row, &item.driver, value);
        }
        replace_field(row, key, value)?;
        Ok(PanelUpdate::Patch)
    }
}

fn edit_preview_url(
    row: &mut Box<RawValue>,
    driver: &PanelDriver,
    value: Option<Value>,
) -> ProfileResult<PanelUpdate> {
    let requested = value.as_ref().and_then(Value::as_str);
    let default = driver.default_url();
    if default.is_none()
        && let Some(preview) = driver.preview_url()
    {
        if let Some(next) = requested {
            if !is_valid_panel_url(next) {
                return Err(invalid("panels item previewUrl"));
            }
            if next != preview {
                return Err(ProfileError::PreviewOnlyRoute);
            }
        }
        return Ok(PanelUpdate::Unchanged);
    }
    let next = requested.filter(|url| Some(*url) != default);
    replace_field(row, "previewUrl", next.map(Value::from))?;
    Ok(PanelUpdate::Patch)
}

fn orbit_descriptor(raw: &RawValue, item: &PanelItem) -> Option<OrbitPanelDescriptor> {
    let PanelDriver::Orbit { .. } = item.driver else {
        return None;
    };
    let mut row: Map<String, Value> = serde_json::from_str(raw.get()).ok()?;
    let preview = item.driver.preview_url();
    // With no loadable route, retain the raw URL so an upsert can still repair the row.
    if let Some(default) = item.driver.default_url().or(preview) {
        row.insert("url".into(), default.into());
    }
    if row
        .get("name")
        .and_then(Value::as_str)
        .is_none_or(|name| name.trim().is_empty())
    {
        row.insert("name".into(), item.id.clone().into());
    }
    let mut descriptor = decode_panel(&Value::Object(row))?;
    descriptor.preview_url = preview.map(str::to_owned);
    Some(descriptor)
}

fn replace_field(row: &mut Box<RawValue>, key: &str, value: Option<Value>) -> ProfileResult<()> {
    let mut object: RawObject =
        serde_json::from_str(row.get()).map_err(|_| invalid("panels item"))?;
    if let Some(alias) = match key {
        "previewUrl" => Some("preview_url"),
        "orbitProject" => Some("orbit_project"),
        "needsProject" => Some("needs_project"),
        _ => None,
    } {
        object.shift_remove(alias);
    }
    if let Some(value) = value {
        object.insert(key.into(), raw_value(&value)?);
    } else {
        object.shift_remove(key);
    }
    *row = raw_value(&object)?;
    Ok(())
}

impl OrbitProfileClient {
    /// Apply a single property edit to the last read settings. On conflict, repeat just that
    /// edit on the latest section. A removed row stays removed (`Ok(None)`).
    pub async fn edit_profile_panel(
        &self,
        base: OrbitProfileSettings,
        id: &str,
        edit: &ProfilePanelEdit,
    ) -> ProfileResult<Option<ProfilePanelsSection>> {
        let saved = self
            .update_panels(base, |section| section.edit(id, edit))
            .await?;
        match saved {
            Some(settings) => settings
                .profile_panels()?
                .map(Some)
                .ok_or_else(|| invalid("saved panels")),
            None => Ok(None),
        }
    }

    /// The desktop also consumes the saved section metadata when adopting a preview route.
    pub async fn set_panel_preview_url(
        &self,
        profile_id: i64,
        panel_id: &str,
        preview_url: Option<String>,
    ) -> ProfileResult<Option<OrbitProfileSettings>> {
        let base = self.settings(profile_id).await?;
        let edit = ProfilePanelEdit::PreviewUrl(preview_url);
        self.update_panels(base, |section| section.edit(panel_id.trim(), &edit))
            .await
    }

    /// Upsert a web descriptor without replacing unrelated properties of an existing row.
    pub async fn upsert_profile_panel(
        &self,
        profile_id: i64,
        panel: OrbitPanelDescriptor,
    ) -> ProfileResult<OrbitProfileSettings> {
        let base = self.settings(profile_id).await?;
        let mut wire = panel_to_wire(&panel);
        wire["driver"] = json!("orbit");
        let wire_json = raw_value(&wire)?;
        if !matches!(decode_item(&wire_json), ProfilePanelRow::Known(_)) {
            return Err(invalid("panels item"));
        }
        let saved = self
            .update_panels(base, |section| {
                let index = section.index(panel.id.trim())?;
                let rows = &mut section.rows;
                if let Some(index) = index {
                    let row = &mut rows[index];
                    let ProfilePanelRow::Known(item) = decode_item(row) else {
                        return Err(invalid("panels item driver"));
                    };
                    let prior = orbit_descriptor(row, &item)
                        .ok_or_else(|| invalid("panels item driver"))?;
                    // Only replace descriptor fields whose projected value actually changed.
                    let before = panel_to_wire(&prior);
                    let keys = [
                        "name",
                        "icon",
                        "url",
                        "previewUrl",
                        "orbitProject",
                        "needsProject",
                        "platforms",
                        "capabilities",
                        "tools",
                    ];
                    let mut update = PanelUpdate::Unchanged;
                    for key in keys {
                        if before.get(key) != wire.get(key) {
                            let value = wire.get(key).cloned();
                            if key == "previewUrl" && before.get("url") == wire.get("url") {
                                if matches!(
                                    edit_preview_url(row, &item.driver, value)?,
                                    PanelUpdate::Unchanged
                                ) {
                                    continue;
                                }
                            } else {
                                replace_field(row, key, value)?;
                            }
                            update = PanelUpdate::Patch;
                        }
                    }
                    return Ok(update);
                }
                if rows.len() >= MAX_PROFILE_PANELS {
                    return Err(invalid("panels item limit"));
                }
                rows.push(wire_json.clone());
                Ok(PanelUpdate::Patch)
            })
            .await?;
        saved.ok_or_else(|| invalid("panels"))
    }

    pub async fn remove_profile_panel(
        &self,
        profile_id: i64,
        id: &str,
    ) -> ProfileResult<OrbitProfileSettings> {
        let base = self.settings(profile_id).await?;
        self.update_panels(base, |section| {
            let Some(index) = section.index(id.trim())? else {
                return Ok(PanelUpdate::Unchanged);
            };
            section.rows.remove(index);
            Ok(PanelUpdate::Patch)
        })
        .await?
        .ok_or_else(|| invalid("panels"))
    }

    async fn update_panels(
        &self,
        mut latest: OrbitProfileSettings,
        apply: impl Fn(&mut ProfilePanelsSection) -> ProfileResult<PanelUpdate>,
    ) -> ProfileResult<Option<OrbitProfileSettings>> {
        let profile_id = latest.profile_id;
        for attempt in 1..=MAX_CONFLICT_ATTEMPTS {
            let mut section = match latest.profile_panels()? {
                Some(section) => section,
                None => ProfilePanelsSection {
                    fields: IndexMap::from([("schema".into(), raw_value(&SCHEMA)?)]),
                    rows: Vec::new(),
                },
            };
            match apply(&mut section)? {
                PanelUpdate::Patch => {}
                PanelUpdate::Unchanged => return Ok(Some(latest)),
                PanelUpdate::MissingItem => return Ok(None),
            }
            let value = profile_panels_to_wire(&section)?;
            let meta = latest
                .sections
                .as_ref()
                .ok_or(ProfileError::Unsupported)?
                .get(PANELS_SECTION);
            if latest.document.contains_key(PANELS_SECTION) && meta.is_none() {
                return Err(invalid("panels version"));
            }
            let patch = SectionPatch {
                version: meta.map_or(0, |m| m.version),
                value: Some(value),
            };
            match self
                .send_section_patches(profile_id, BTreeMap::from([(PANELS_SECTION, patch)]))
                .await
            {
                Ok(saved) if saved.profile_id == profile_id => return Ok(Some(saved)),
                Ok(_) => return Err(invalid("panels profile id")),
                Err(ProfileError::VersionConflict) if attempt < MAX_CONFLICT_ATTEMPTS => {
                    latest = self.settings(profile_id).await?;
                    if latest.profile_id != profile_id {
                        return Err(invalid("panels profile id"));
                    }
                }
                Err(error) => return Err(error),
            }
        }
        Err(ProfileError::VersionConflict)
    }
}

#[cfg(test)]
mod tests;
