//! One saved-server scope for the native inspector and the web MCP bridge.

#[derive(Debug, PartialEq, Eq)]
pub(super) struct McpScope {
    pub project_id: Option<String>,
    pub workspace_root: Option<String>,
}

impl McpScope {
    #[cfg(feature = "panel-mcp")]
    pub(super) fn project_key(&self) -> &str {
        self.project_id
            .as_deref()
            .unwrap_or(conn_mcp_client::bridge::DEFAULT_PROJECT_KEY)
    }
}

pub(super) fn resolve(
    project: Option<&str>,
    workspace_root: Option<&str>,
    linked: bool,
    environment: Option<&str>,
    confirmed_general: bool,
) -> McpScope {
    let project_id = project.map(str::trim).filter(|id| !id.is_empty());
    let environment = environment.map(str::trim).filter(|id| !id.is_empty());
    let project_id = if confirmed_general {
        None
    } else {
        project_id.map(|id| match (linked, environment) {
            (true, Some(env))
                if !id
                    .strip_prefix(env)
                    .is_some_and(|rest| rest.starts_with(':')) =>
            {
                format!("{env}:{id}")
            }
            _ => id.to_owned(),
        })
    };
    McpScope {
        workspace_root: workspace_root
            .filter(|_| !linked && project_id.is_some())
            .map(str::to_owned),
        project_id,
    }
}

/// Moves only a confirmed scratch project's legacy native entries into General. The atomic
/// transaction preserves current default entries, selection, and distinct drafts with equal IDs.
#[cfg(feature = "panel-mcp")]
pub(super) fn migrate_general(path: &std::path::Path, legacy: Option<&str>) -> Result<(), String> {
    use conn_mcp_client::{bridge::DEFAULT_PROJECT_KEY, store::McpServerStore};

    let Some(legacy) = legacy.filter(|key| !key.trim().is_empty() && *key != DEFAULT_PROJECT_KEY)
    else {
        return Ok(());
    };
    if McpServerStore::load_from_file(path)?
        .project(legacy)
        .is_none()
    {
        return Ok(());
    }
    McpServerStore::transact_file(path, DEFAULT_PROJECT_KEY, |store, key| {
        let Some(old) = store.by_project_key.remove(legacy) else {
            return Ok(());
        };
        let target = store.project_mut(key);
        let keep_selection = target.selected().is_some();
        for mut server in old.servers {
            let selected = old.selected_id.as_ref() == Some(&server.id);
            if let Some(existing) = target.servers.iter().find(|saved| saved.id == server.id) {
                if existing == &server {
                    if !keep_selection && selected {
                        target.selected_id = Some(server.id);
                    }
                    continue;
                }
                server.id = uuid::Uuid::new_v4().to_string();
            }
            if !keep_selection && selected {
                target.selected_id = Some(server.id.clone());
            }
            target.servers.push(server);
        }
        Ok(())
    })?;
    Ok(())
}

#[cfg(test)]
mod tests;
