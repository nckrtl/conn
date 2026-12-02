//! Scoped configuration of the native MCP server store by the bundled panel.

use super::{DEFAULT_PROJECT_KEY, LegacyAssignmentSource, McpBridge, McpBridgeReply};
use crate::servers::{
    McpRow, McpServerDraft, McpTransport, duplicate_server, new_mcp_server, project_mcp_servers,
};
use crate::store::{McpProjectServers, McpServerStore};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    fmt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, PoisonError},
};

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConfigScope {
    #[serde(default)]
    pub project_key: String,
    owner_key: String,
}

#[derive(Clone, PartialEq, Deserialize)]
#[serde(
    tag = "op",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum Change {
    Create,
    Import {
        server_id: String,
    },
    Select {
        server_id: String,
    },
    Duplicate {
        server_id: String,
    },
    Delete {
        server_id: String,
    },
    Edit {
        server_id: String,
        name: Option<String>,
        transport: Option<McpTransport>,
        cwd: Option<String>,
        url: Option<String>,
        command_line: Option<String>,
    },
    AddRow {
        server_id: String,
        kind: Rows,
    },
    EditRow {
        server_id: String,
        kind: Rows,
        row_id: String,
        name: Option<String>,
        value: Option<String>,
        enabled: Option<bool>,
    },
    RemoveRow {
        server_id: String,
        kind: Rows,
        row_id: String,
    },
}

impl fmt::Debug for Change {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("MCP configuration change")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Rows {
    Headers,
    Env,
}

impl Rows {
    fn in_server(self, server: &mut McpServerDraft) -> &mut Vec<McpRow> {
        match self {
            Self::Env => &mut server.env,
            Self::Headers => &mut server.headers,
        }
    }
}

fn server_mut<'a>(
    project: &'a mut McpProjectServers,
    id: &str,
) -> Result<&'a mut McpServerDraft, String> {
    project
        .servers
        .iter_mut()
        .find(|row| row.id == id)
        .ok_or_else(|| "The selected MCP server was removed.".into())
}

impl Change {
    fn existing_id(&self) -> Option<&str> {
        match self {
            Self::Create | Self::Import { .. } | Self::Select { .. } | Self::Duplicate { .. } => {
                None
            }
            Self::Delete { server_id }
            | Self::Edit { server_id, .. }
            | Self::AddRow { server_id, .. }
            | Self::EditRow { server_id, .. }
            | Self::RemoveRow { server_id, .. } => Some(server_id),
        }
    }

    fn apply(
        self,
        project: &mut McpProjectServers,
        imports: Vec<McpServerDraft>,
    ) -> Result<(), String> {
        match self {
            Self::Create => project.add(new_mcp_server(None)),
            Self::Import { server_id } => {
                let draft = imports
                    .into_iter()
                    .find(|s| s.id == server_id)
                    .filter(|_| !project.servers.iter().any(|s| s.id == server_id))
                    .ok_or("This import is no longer available.")?;
                project.add(draft);
            }
            Self::Select { server_id } => {
                server_mut(project, &server_id)?;
                project.select(&server_id);
            }
            Self::Duplicate { server_id } => {
                let draft = duplicate_server(server_mut(project, &server_id)?);
                project.add(draft);
            }
            Self::Delete { server_id } => {
                server_mut(project, &server_id)?;
                project.remove(&server_id);
            }
            Self::Edit {
                server_id,
                name,
                transport,
                cwd,
                url,
                command_line,
            } => {
                let server = server_mut(project, &server_id)?;
                if let Some(value) = name {
                    server.name = value;
                }
                if let Some(value) = transport {
                    server.transport = value;
                }
                if let Some(value) = cwd {
                    server.cwd = value;
                }
                if let Some(value) = url {
                    server.url = value;
                }
                if let Some(value) = command_line {
                    server.command_line = value;
                }
            }
            Self::AddRow { server_id, kind } => kind
                .in_server(server_mut(project, &server_id)?)
                .push(McpRow::new("", "")),
            Self::EditRow {
                server_id,
                kind,
                row_id,
                name,
                value,
                enabled,
            } => {
                let row = kind
                    .in_server(server_mut(project, &server_id)?)
                    .iter_mut()
                    .find(|r| r.id == row_id)
                    .ok_or("The configuration row was removed.")?;
                if let Some(name) = name {
                    row.name = name;
                }
                if let Some(value) = value {
                    row.value = value;
                }
                if let Some(enabled) = enabled {
                    row.enabled = enabled;
                }
            }
            Self::RemoveRow {
                server_id,
                kind,
                row_id,
            } => {
                let rows = kind.in_server(server_mut(project, &server_id)?);
                let index = rows
                    .iter()
                    .position(|r| r.id == row_id)
                    .ok_or("The configuration row was removed.")?;
                rows.remove(index);
            }
        }
        Ok(())
    }
}

#[derive(Debug)]
struct Route {
    assignment_previewed: Option<LegacyAssignmentSource>,
    owner: Arc<str>,
    project: String,
    root: Option<PathBuf>,
}

#[derive(Clone, Default)]
pub(super) struct Editor {
    path: Option<PathBuf>,
    route: Arc<Mutex<Option<Route>>>,
    visible: Arc<std::sync::atomic::AtomicBool>,
}

impl Editor {
    /// The outer option distinguishes an unbound test/embedded bridge from a desktop bridge.
    pub(super) fn runtime_root(&self, project: &str) -> Result<Option<Option<String>>, String> {
        if self.path.is_none() {
            return Ok(None);
        }
        let route = self.route.lock().unwrap_or_else(PoisonError::into_inner);
        let route = route
            .as_ref()
            .filter(|route| route.project == project)
            .ok_or("The MCP panel is no longer bound to this project.")?;
        Ok(Some(
            route
                .root
                .as_ref()
                .map(|root| root.to_string_lossy().into_owned()),
        ))
    }

    pub(super) fn load_store(&self) -> Option<Result<McpServerStore, String>> {
        self.path.as_deref().map(McpServerStore::load_from_file)
    }

    pub(super) fn with_owner<T>(
        &self,
        project: &str,
        f: impl FnOnce(Option<&Arc<str>>, Option<Option<&str>>) -> T,
    ) -> T {
        let route = self.route.lock().unwrap_or_else(PoisonError::into_inner);
        let route = route.as_ref().filter(|r| r.project == project);
        let root = self
            .path
            .as_ref()
            .map(|_| route.and_then(|r| r.root.as_deref()).and_then(Path::to_str));
        f(route.map(|r| &r.owner), root)
    }

    pub(super) fn with_visible_owner<T>(
        &self,
        owner: &str,
        project: &str,
        f: impl FnOnce() -> T,
    ) -> Option<T> {
        let route = self.route.lock().unwrap_or_else(PoisonError::into_inner);
        let _owner = route.as_ref().filter(|r| {
            r.owner.as_ref() == owner
                && r.project == project
                && self.visible.load(std::sync::atomic::Ordering::Acquire)
        })?;
        Some(f())
    }
}

impl McpBridge {
    pub(super) fn owns_catalog(&self, owner: &str, project: &str) -> bool {
        self.editor
            .route
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .is_some_and(|route| route.owner.as_ref() == owner && route.project == project)
    }

    /// Revokes settings and catalog access when the host cannot establish an owner.
    pub fn clear_config_context(&self) {
        *self
            .editor
            .route
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// Only the visible bundled panel edits settings. Agent actions keep their own capabilities.
    pub fn set_config_visible(&self, visible: bool) {
        self.editor
            .visible
            .store(visible, std::sync::atomic::Ordering::Release);
    }

    /// Enables native settings edits at the same store as this bridge's loader.
    pub fn with_config_file(mut self, path: PathBuf) -> Self {
        self.editor.path = Some(path);
        self
    }

    /// Takes the owner and project from the desktop context, never from a guest-supplied path.
    pub fn set_config_context(&self, owner: &str, project: Option<&str>, root: Option<&Path>) {
        let mut bound = self
            .editor
            .route
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let project = project
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(DEFAULT_PROJECT_KEY);
        if let Some(route) = bound
            .as_mut()
            .filter(|r| r.owner.as_ref() == owner && r.project == project)
        {
            route.root = root.map(Path::to_owned);
        } else {
            *bound = Some(Route {
                assignment_previewed: None,
                owner: owner.into(),
                project: project.into(),
                root: root.map(Path::to_owned),
            });
        }
    }

    pub(super) fn assign_legacy(
        &self,
        scope: ConfigScope,
        source: LegacyAssignmentSource,
        confirm: bool,
    ) -> Result<Value, String> {
        let mut bound = self
            .editor
            .route
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let route = bound
            .as_mut()
            .filter(|r| r.owner.as_ref() == scope.owner_key && r.project == scope.project_key)
            .ok_or("The MCP panel context changed.")?;
        let (env, raw) = route
            .project
            .split_once(':')
            .filter(|(env, raw)| {
                !env.is_empty()
                    && !raw.is_empty()
                    && route
                        .owner
                        .split_once(':')
                        .is_some_and(|(owner_env, _)| owner_env == *env)
            })
            .ok_or("No environment-scoped project is bound.")?;
        // The old General bucket has no reliable project/environment identity. Only an explicit
        // source selection and confirmation may move it; never use it as a catalog fallback.
        let legacy_key = match source {
            LegacyAssignmentSource::Project => raw,
            LegacyAssignmentSource::Default => DEFAULT_PROJECT_KEY,
        };
        let path = self
            .editor
            .path
            .as_deref()
            .ok_or("Saved-server store unavailable.")?;
        if confirm {
            if route.assignment_previewed.take() != Some(source) {
                return Err("Preview the same assignment source before confirming.".into());
            }
            McpServerStore::transact_file(path, &route.project, |store, key| {
                store
                    .assign_legacy_project(env, legacy_key, key)?
                    .then_some(())
                    .ok_or_else(|| "No legacy servers available.".into())
            })?;
            return Ok(json!({"assigned": true}));
        }
        let count = McpServerStore::load_from_file(path)?
            .unclaimed_legacy_project(env, legacy_key, &route.project)
            .unwrap_or_default();
        route.assignment_previewed = (count > 0).then_some(source);
        Ok(
            json!({"count": count, "environment": env, "project": raw, "source": source, "assigned": false}),
        )
    }

    pub(super) async fn configure(
        &self,
        scope: ConfigScope,
        change: Option<Change>,
    ) -> McpBridgeReply {
        let key = scope.project_key.clone();
        let (snapshot, retire) = match self.edit_snapshot(scope, change) {
            Ok(snapshot) => snapshot,
            Err(error) => return McpBridgeReply::failed(error, 0.0),
        };
        if let Some(id) = retire {
            self.end(&key, &id).await;
        }
        McpBridgeReply::ok(snapshot, 0.0)
    }

    fn edit_snapshot(
        &self,
        scope: ConfigScope,
        change: Option<Change>,
    ) -> Result<(Value, Option<String>), String> {
        let route = self
            .editor
            .route
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let route = route
            .as_ref()
            .filter(|r| r.owner.as_ref() == scope.owner_key && r.project == scope.project_key)
            .ok_or("The panel context changed. Reload the server settings.")?;
        if change.is_some()
            && !self
                .editor
                .visible
                .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err("Open the MCP panel before editing its settings.".into());
        }
        let path = self
            .editor
            .path
            .as_deref()
            .ok_or("The saved-server store is unavailable.")?;
        let mut available = route
            .root
            .as_deref()
            .map(project_mcp_servers)
            .unwrap_or_default();
        let (store, retire) = if let Some(change) = change {
            let imports = if matches!(change, Change::Import { .. }) {
                available.clone()
            } else {
                Vec::new()
            };
            McpServerStore::transact_file(path, &route.project, move |store, key| {
                let project = store.project_mut(key);
                let id = change.existing_id().map(str::to_owned);
                let settings = |project: &McpProjectServers| {
                    id.as_ref()
                        .and_then(|id| project.servers.iter().find(|row| &row.id == id))
                        .map(|d| {
                            crate::servers::to_desktop_mcp_server(d, None)
                                .map(|s| crate::servers::effective_server_fingerprint(&s))
                        })
                };
                let before = settings(project);
                change.apply(project, imports)?;
                Ok(if before != settings(project) {
                    id
                } else {
                    None
                })
            })
            .map_err(|e| {
                if e.starts_with("could not ") {
                    "Could not save the MCP server settings.".to_owned()
                } else {
                    e
                }
            })?
        } else {
            (
                McpServerStore::load_from_file(path)
                    .map_err(|_| "Could not read the MCP server settings.")?,
                None,
            )
        };
        let drafts = store
            .project(&route.project)
            .map_or(&[][..], |p| p.servers.as_slice());
        let servers: Vec<_> = self
            .servers(
                &store,
                &route.project,
                Some(&route.owner),
                Some(route.root.as_deref().and_then(Path::to_str)),
            )
            .into_iter()
            .zip(drafts)
            .map(|(public, d)| {
                let private = super::secrets(d);
                let display = |text: &str| {
                    private
                        .apply(text)
                        .unwrap_or_else(|| super::REDACTED.into())
                };
                let rows = |rows: &[McpRow]| {
                    rows.iter()
                        .map(|r| {
                            json!({
                                "id":r.id, "name":display(&r.name),
                                "enabled":r.enabled, "hasValue":!r.value.is_empty()
                            })
                        })
                        .collect::<Vec<_>>()
                };
                let mut row = json!(public);
                row["name"] = json!(display(&d.name));
                row["cwd"] = json!(display(&d.cwd));
                row["headers"] = json!(rows(&d.headers));
                row["env"] = json!(rows(&d.env));
                row
            })
            .collect();
        available.retain(|d| !drafts.iter().any(|saved| saved.id == d.id));
        let imports: Vec<_> = available
            .iter()
            .map(|d| json!({"id":d.id,"name":d.name,"transport":d.transport}))
            .collect();
        Ok((json!({"servers":servers,"imports":imports}), retire))
    }
}
