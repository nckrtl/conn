//! Disk-backed MCP server store helpers (`mcp.json`) shared by the desktop host and
//! bundled `mcp-addon` web panel bridge.

use std::path::PathBuf;

use crate::servers::AgentMcpServer;
use crate::store::McpServerStore;

/// Whether agent server preparation updates the project's selected server or leaves it alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentSelectionPolicy {
    /// Update the project's selected server (foreground thread in view).
    Select,
    /// Leave the project's selected server untouched (background thread; visible thread keeps its
    /// picker).
    Preserve,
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

/// Points this thread's MCP helpers at `path` for their saved servers.
#[cfg(any(test, feature = "test-support"))]
#[must_use]
pub fn set_test_store_path(path: PathBuf) -> TestStorePathGuard {
    TestStorePathGuard(TEST_STORE_PATH.with(|slot| slot.borrow_mut().replace(path)))
}

/// Path to the shared `mcp.json` saved-server store.
#[must_use]
pub fn store_path() -> Option<PathBuf> {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(path) = TEST_STORE_PATH.with(|slot| slot.borrow().clone()) {
        return Some(path);
    }
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join("Library/Application Support/conn-gpui/mcp.json"))
}

/// Verifies that `mcp.json` is either absent (`NotFound`) or readable valid JSON, without
/// mutating it. Used by default packaged calls so malformed or `0200` stores refuse dispatch
/// instead of silently falling back to an empty store.
///
/// # Errors
///
/// Returns a user-facing refusal message if the store path is unavailable or unreadable.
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
#[must_use]
pub fn unclaimed_legacy_server_count(env: &str, raw_key: &str, scoped_key: &str) -> Option<usize> {
    let path = store_path()?;
    let store = McpServerStore::load_from_file(&path).ok()?;
    store.unclaimed_legacy_project(env, raw_key, scoped_key)
}

/// Explicitly assigns (moves) an unassigned legacy raw-key entry (`raw_key`) to `scoped_key` on
/// disk after local human confirmation, preserving IDs, selection, headers, and env.
///
/// # Errors
///
/// Returns a user-facing refusal message if the store path is unavailable or cannot be updated.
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
///
/// # Errors
///
/// Returns a user-facing refusal message if the store path is unavailable or cannot be updated.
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

/// Prepares (upserts or selects) an agent's MCP server directly in `mcp.json` for `project_key`.
///
/// # Errors
///
/// Returns a user-facing refusal message if the store path is unavailable or cannot be updated.
pub fn prepare_agent_server_on_disk(
    project_key: &str,
    selection: AgentSelectionPolicy,
    spec: &AgentMcpServer,
) -> Result<String, String> {
    let path = store_path()
        .ok_or("Conn could not save servers: no home folder, so it did not run this.")?;
    let (_, id) = McpServerStore::transact_file(&path, project_key, |store, key| {
        let draft = match selection {
            AgentSelectionPolicy::Select => store.prepare_agent_server(key, spec),
            AgentSelectionPolicy::Preserve => store.upsert_agent_server(key, spec),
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
/// `project_key`.
///
/// # Errors
///
/// Returns a user-facing refusal message if the store cannot be read/updated or no matching server
/// exists.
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
        return store
            .agent_call_server(project_key, server)
            .map(|draft| draft.id.clone());
    }
    let (_, id) = McpServerStore::transact_file(&path, project_key, |store, key| {
        let id = store.agent_call_server(key, server)?.id.clone();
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
