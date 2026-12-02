//! Native resource and prompt catalog rows, bound to the session that listed them.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    Live, McpBridge, McpBridgeReply, McpMethod, McpRequest, McpServerDraft, McpServerStore,
    Secrets, redact, replaced, scrub_urls, secrets, session_id,
};
use crate::servers::{expand_template, template_variables};
use crate::store::{McpPrompt, McpResource, McpResourceTemplate};

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CatalogSession {
    #[serde(default)]
    pub project_key: String,
    pub owner_key: String,
    pub server_id: String,
    pub generation: u64,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct CatalogRequest {
    #[serde(flatten)]
    pub session: CatalogSession,
    id: String,
    #[serde(default)]
    arguments: HashMap<String, String>,
}

#[derive(Clone, Copy)]
pub(super) enum Kind {
    Resources,
    Prompts,
}

#[derive(Debug)]
pub(super) enum Item {
    Resource(String),
    Template(String),
    Prompt(McpPrompt),
}

impl Item {
    fn key(&self) -> (&'static str, &str) {
        match self {
            Self::Resource(uri) => ("resource", uri),
            Self::Template(uri) => ("template", uri),
            Self::Prompt(prompt) => ("prompt", &prompt.name),
        }
    }
}

#[derive(Debug, Clone, Default)]
struct List {
    revision: u64,
    items: Arc<HashMap<String, Item>>,
}

#[derive(Debug, Clone, Default)]
pub(super) struct Catalogs {
    resources: List,
    prompts: List,
}

impl Catalogs {
    fn slot(&mut self, kind: Kind) -> &mut List {
        match kind {
            Kind::Resources => &mut self.resources,
            Kind::Prompts => &mut self.prompts,
        }
    }

    pub(super) fn invalidate(&mut self, kind: Kind) {
        let slot = self.slot(kind);
        slot.revision += 1;
        slot.items = Arc::default();
    }
}

/// Keep URI-template expressions intact while hiding credentials in literal URI components.
fn display_uri(raw: &str) -> String {
    let mut expression = false;
    let end = raw
        .char_indices()
        .find_map(|(i, ch)| match ch {
            '{' => {
                expression = true;
                None
            }
            '}' => {
                expression = false;
                None
            }
            '?' | '#' if !expression => Some(i),
            _ => None,
        })
        .unwrap_or(raw.len());
    let visible = &raw[..end];
    let start = visible
        .find("://")
        .map(|i| i + 3)
        .or_else(|| visible.starts_with("//").then_some(2));
    if let Some(start) = start {
        let authority = visible[start..].split('/').next().unwrap_or_default();
        if let Some((_, host)) = authority.rsplit_once('@') {
            return format!(
                "{}{host}{}",
                &visible[..start],
                &visible[start + authority.len()..]
            );
        }
    }
    visible.to_owned()
}

fn protect_locator(private: &mut Secrets, raw: &str) {
    let visible = display_uri(raw);
    if visible == raw {
        return;
    }
    private.hide(raw, &visible);
    if let Ok(url) = url::Url::parse(raw) {
        private.hide(url.username(), super::REDACTED);
        for part in [url.password(), url.query(), url.fragment()]
            .into_iter()
            .flatten()
        {
            private.hide(part, super::REDACTED);
        }
        for (_, value) in url.query_pairs() {
            private.hide(&value, super::REDACTED);
        }
    }
}

fn clean(value: &mut Value, private: &Secrets) {
    match value {
        Value::Object(object) => object.retain(|key, child| {
            if private.apply(key).as_deref() != Some(key) || scrub_urls(key) != *key {
                return false;
            }
            if matches!(key.as_str(), "uri" | "uriTemplate")
                && let Value::String(uri) = child
            {
                *uri = private
                    .apply(&display_uri(uri))
                    .unwrap_or_else(|| super::REDACTED.into());
            } else {
                clean(child, private);
            }
            true
        }),
        Value::Array(values) => values.iter_mut().for_each(|v| clean(v, private)),
        Value::String(text) => {
            *text = private
                .apply(&scrub_urls(text))
                .unwrap_or_else(|| super::REDACTED.into())
        }
        Value::Number(_) if private.quoted_in(value) => *value = Value::Null,
        _ => {}
    }
}

static NEXT_ITEM: AtomicU64 = AtomicU64::new(1);

fn row(
    items: &mut HashMap<String, Item>,
    prior: &HashMap<(&str, &str), &str>,
    private: &Secrets,
    raw: impl Serialize,
    item: Item,
) -> Value {
    let mut row = json!(raw);
    if let Item::Template(template) = &item {
        row["variables"] = json!(template_variables(template));
    }
    clean(&mut row, private);
    let id = prior
        .get(&item.key())
        .map(|id| (*id).to_owned())
        .unwrap_or_else(|| NEXT_ITEM.fetch_add(1, Ordering::Relaxed).to_string());
    row["id"] = json!(id);
    items.insert(id, item);
    row
}

impl McpBridge {
    pub(super) async fn browse(
        &self,
        store: &McpServerStore,
        session: CatalogSession,
        kind: Kind,
    ) -> McpBridgeReply {
        if !self.owns_catalog(&session.owner_key, &session.project_key) {
            return McpBridgeReply::failed("The catalog belongs to another panel context.", 0.0)
                .on(session.generation);
        }
        let (draft, live) = match self
            .current(
                store,
                &session.project_key,
                &session.server_id,
                Some(session.generation),
            )
            .await
        {
            Ok(pair) => pair,
            Err(error) => return McpBridgeReply::failed(error, 0.0).on(session.generation),
        };
        let base = session_id(&session.project_key, &draft.id);
        let (revision, previous) = {
            let mut state = self.state();
            let Some(connection) = state
                .connections
                .get_mut(&base)
                .filter(|c| c.live_id == live.id)
            else {
                return McpBridgeReply::failed(replaced(draft, live.generation), 0.0)
                    .on(live.generation);
            };
            let slot = connection.catalogs.slot(kind);
            slot.revision += 1;
            (slot.revision, Arc::clone(&slot.items))
        };
        let prior = previous
            .iter()
            .map(|(id, item)| (item.key(), id.as_str()))
            .collect();
        let mut items = HashMap::new();
        let mut private = secrets(draft);
        let (result, ms) = match kind {
            Kind::Resources => {
                let ((resources, a), (templates, b)) = tokio::join!(
                    self.catalog::<McpResource>(
                        draft,
                        &live,
                        McpMethod::ResourcesList,
                        "resources"
                    ),
                    self.catalog::<McpResourceTemplate>(
                        draft,
                        &live,
                        McpMethod::ResourceTemplatesList,
                        "resourceTemplates"
                    )
                );
                for resource in resources.iter().flatten() {
                    protect_locator(&mut private, &resource.uri);
                }
                for template in templates.iter().flatten() {
                    protect_locator(&mut private, &template.uri_template);
                }
                let error = resources.as_ref().err().map(|(e, _)| e.clone());
                let templates_error = templates
                    .as_ref()
                    .err()
                    .and_then(|(e, unsupported)| (!unsupported).then_some(e.clone()));
                let resources: Vec<_> = resources
                    .unwrap_or_default()
                    .into_iter()
                    .map(|r| {
                        let item = Item::Resource(r.uri.clone());
                        row(&mut items, &prior, &private, r, item)
                    })
                    .collect();
                let templates: Vec<_> = templates
                    .unwrap_or_default()
                    .into_iter()
                    .map(|r| {
                        let item = Item::Template(r.uri_template.clone());
                        row(&mut items, &prior, &private, r, item)
                    })
                    .collect();
                (
                    Ok(
                        json!({"resources":resources,"resourceTemplates":templates,"resourcesError":error,"templatesError":templates_error}),
                    ),
                    a.max(b),
                )
            }
            Kind::Prompts => {
                let (prompts, ms) = self
                    .catalog::<McpPrompt>(draft, &live, McpMethod::PromptsList, "prompts")
                    .await;
                (
                    prompts
                        .map(|prompts| {
                            let rows: Vec<_> = prompts
                                .into_iter()
                                .map(|p| {
                                    row(&mut items, &prior, &private, &p, Item::Prompt(p.clone()))
                                })
                                .collect();
                            json!({"prompts":rows})
                        })
                        .map_err(|(error, _)| error),
                    ms,
                )
            }
        };
        match self.catalog_current(&session, &live).await {
            Ok(true) => {}
            Ok(false) => {
                return McpBridgeReply::failed(replaced(draft, live.generation), ms)
                    .on(live.generation);
            }
            Err(error) => {
                return McpBridgeReply::failed(error, ms).on(live.generation);
            }
        }
        let mut state = self.state();
        let Some(connection) = state
            .connections
            .get_mut(&base)
            .filter(|c| c.live_id == live.id)
        else {
            return McpBridgeReply::failed(replaced(draft, live.generation), ms)
                .on(live.generation);
        };
        let slot = connection.catalogs.slot(kind);
        if slot.revision != revision {
            return McpBridgeReply::failed("The catalog changed while loading. Refresh it.", ms)
                .on(live.generation);
        }
        slot.items = Arc::new(items);
        match result {
            Ok(result) => McpBridgeReply::ok(result, ms),
            Err(error) => McpBridgeReply::failed(error, ms),
        }
        .on(live.generation)
    }

    async fn catalog_current(&self, session: &CatalogSession, live: &Live) -> Result<bool, String> {
        if !self.owns_catalog(&session.owner_key, &session.project_key) {
            return Ok(false);
        }
        let store = self.load_store_checked()?;
        Ok(self
            .current(
                &store,
                &session.project_key,
                &session.server_id,
                Some(live.generation),
            )
            .await
            .is_ok())
    }

    pub(super) async fn run_catalog_item(
        &self,
        store: &McpServerStore,
        request: CatalogRequest,
        kind: Kind,
    ) -> McpBridgeReply {
        let session = &request.session;
        if !self.owns_catalog(&session.owner_key, &session.project_key) {
            return McpBridgeReply::failed("The catalog belongs to another panel context.", 0.0)
                .on(session.generation);
        }
        let (draft, live) = match self
            .current(
                store,
                &session.project_key,
                &session.server_id,
                Some(session.generation),
            )
            .await
        {
            Ok(current) => current,
            Err(error) => return McpBridgeReply::failed(error, 0.0).on(session.generation),
        };
        let items = self
            .connection(&session_id(&session.project_key, &draft.id))
            .filter(|c| c.live_id == live.id)
            .map(|mut c| Arc::clone(&c.catalogs.slot(kind).items));
        let Some(item) = items.as_ref().and_then(|items| items.get(&request.id)) else {
            return McpBridgeReply::failed(
                "This item is no longer listed. Refresh the catalog.",
                0.0,
            )
            .on(live.generation);
        };
        let (method, params) = match item.request(draft, &request.arguments) {
            Ok(pair) => pair,
            Err(error) => return McpBridgeReply::failed(error, 0.0).on(live.generation),
        };
        let response = self
            .sessions
            .request(McpRequest {
                session_id: live.id.clone(),
                method,
                params,
            })
            .await;
        let mut private = secrets(draft);
        match item {
            Item::Resource(uri) | Item::Template(uri) => protect_locator(&mut private, uri),
            Item::Prompt(_) => {}
        }
        let reply = match self.catalog_current(session, &live).await {
            Err(error) => McpBridgeReply::failed(error, response.duration_ms),
            Ok(false) => McpBridgeReply::failed(
                "The catalog session was replaced or closed.",
                response.duration_ms,
            ),
            Ok(true) => {
                if let Some(error) = response.error {
                    McpBridgeReply::failed(
                        private
                            .apply(&redact(draft, &error))
                            .unwrap_or_else(|| super::REDACTED.into()),
                        response.duration_ms,
                    )
                } else {
                    let mut value = response.result;
                    clean(&mut value, &private);
                    McpBridgeReply::ok(value, response.duration_ms)
                }
            }
        };
        reply.on(live.generation)
    }
}

impl Item {
    fn request(
        &self,
        draft: &McpServerDraft,
        args: &HashMap<String, String>,
    ) -> Result<(McpMethod, Value), String> {
        let fields: Vec<_> = match self {
            Self::Resource(_) => Vec::new(),
            Self::Template(uri) => template_variables(uri)
                .into_iter()
                .map(|name| (name, true))
                .collect(),
            Self::Prompt(p) => p
                .arguments
                .iter()
                .flatten()
                .map(|arg| (arg.name.clone(), arg.required == Some(true)))
                .collect(),
        };
        let mut raw = HashMap::new();
        for (name, required) in fields {
            let label = redact(draft, &name);
            if label != name {
                return Err("This item's argument name contains private settings.".into());
            }
            let value = args.get(&name);
            if required && value.is_none_or(|v| v.trim().is_empty()) {
                return Err(format!("{label} is required."));
            }
            if let Some(value) = value.filter(|v| !v.is_empty()) {
                raw.insert(name, value.clone());
            }
        }
        if args
            .iter()
            .any(|(k, v)| !v.is_empty() && !raw.contains_key(k))
        {
            return Err("Unknown catalog argument.".into());
        }
        Ok(match self {
            Self::Resource(uri) => (McpMethod::ResourcesRead, json!({"uri":uri})),
            Self::Template(uri) => (
                McpMethod::ResourcesRead,
                json!({"uri":expand_template(uri,&raw)}),
            ),
            Self::Prompt(p) => (
                McpMethod::PromptsGet,
                json!({"name":p.name,"arguments":raw}),
            ),
        })
    }
}
