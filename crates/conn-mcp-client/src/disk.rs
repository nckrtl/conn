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

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "conn-mcp-client-disk-{label}-{}-{n}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }

        fn join(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn http_spec(name: &str, url: &str) -> AgentMcpServer {
        AgentMcpServer {
            name: Some(name.to_owned()),
            url: Some(url.to_owned()),
            transport: None,
            command: None,
            headers: None,
            env: None,
        }
    }

    #[test]
    fn test_store_path_guard_nests_and_restores() {
        let dir = TempDir::new("guard");
        let outer_path = dir.join("outer.json");
        let inner_path = dir.join("inner.json");
        let original = store_path();
        {
            let _outer = set_test_store_path(outer_path.clone());
            assert_eq!(store_path(), Some(outer_path.clone()));
            {
                let _inner = set_test_store_path(inner_path.clone());
                assert_eq!(store_path(), Some(inner_path));
            }
            assert_eq!(store_path(), Some(outer_path));
        }
        assert_eq!(store_path(), original);
    }

    #[test]
    fn verify_store_readable_handles_missing_valid_and_malformed() {
        let dir = TempDir::new("readable");
        let path = dir.join("mcp.json");
        let _guard = set_test_store_path(path.clone());

        verify_store_readable().expect("absent file is treated as empty valid store");

        let valid_json =
            serde_json::to_string(&McpServerStore::default()).expect("serialize empty store");
        std::fs::write(&path, valid_json).expect("write valid json");
        verify_store_readable().expect("valid store parses");

        std::fs::write(&path, "{not-valid-json").expect("write malformed json");
        let err = verify_store_readable().expect_err("malformed json must fail");
        assert!(err.starts_with("Conn "), "{err}");
        assert!(err.ends_with(", so it did not run this."), "{err}");
    }

    #[test]
    fn prepare_agent_server_and_call_respect_selection_policy() {
        let dir = TempDir::new("prepare");
        let path = dir.join("mcp.json");
        let _guard = set_test_store_path(path.clone());

        let first_id = prepare_agent_server_on_disk(
            "env-a:proj-1",
            AgentSelectionPolicy::Select,
            &http_spec("Alpha", "https://alpha.test/mcp"),
        )
        .expect("select alpha");
        let second_id = prepare_agent_server_on_disk(
            "env-a:proj-1",
            AgentSelectionPolicy::Preserve,
            &http_spec("Beta", "https://beta.test/mcp"),
        )
        .expect("preserve beta");
        assert_ne!(first_id, second_id);

        let store = McpServerStore::load_from_file(&path).expect("load store");
        let project = store.project("env-a:proj-1").expect("project bucket");
        assert_eq!(
            project.selected().map(|s| s.id.as_str()),
            Some(first_id.as_str()),
            "Preserve must not overwrite the selected server"
        );

        // Preserve call resolves Beta without changing selection.
        let preserved = prepare_agent_call_server_on_disk(
            "env-a:proj-1",
            AgentSelectionPolicy::Preserve,
            Some("Beta"),
        )
        .expect("resolve beta");
        assert_eq!(preserved, second_id);
        let store = McpServerStore::load_from_file(&path).expect("load store");
        assert_eq!(
            store
                .project("env-a:proj-1")
                .and_then(|p| p.selected())
                .map(|s| s.id.as_str()),
            Some(first_id.as_str())
        );

        // Select call updates selection to Beta.
        let selected = prepare_agent_call_server_on_disk(
            "env-a:proj-1",
            AgentSelectionPolicy::Select,
            Some("Beta"),
        )
        .expect("select beta");
        assert_eq!(selected, second_id);
        let store = McpServerStore::load_from_file(&path).expect("load store");
        assert_eq!(
            store
                .project("env-a:proj-1")
                .and_then(|p| p.selected())
                .map(|s| s.id.as_str()),
            Some(second_id.as_str())
        );

        // Missing server name returns an error without wrapping it as an I/O failure.
        let missing = prepare_agent_call_server_on_disk(
            "env-a:proj-1",
            AgentSelectionPolicy::Select,
            Some("Nonexistent"),
        )
        .expect_err("unknown server must error");
        assert!(!missing.is_empty());
    }

    #[test]
    fn unclaimed_legacy_count_and_explicit_assignment_move_servers() {
        let dir = TempDir::new("legacy");
        let path = dir.join("mcp.json");
        let _guard = set_test_store_path(path.clone());

        prepare_agent_server_on_disk(
            "proj-legacy",
            AgentSelectionPolicy::Select,
            &http_spec("Legacy", "https://legacy.test/mcp"),
        )
        .expect("seed raw-key bucket");

        assert_eq!(
            unclaimed_legacy_server_count("env-a", "proj-legacy", "env-a:proj-legacy"),
            Some(1)
        );
        let moved = assign_legacy_project_on_disk("env-a", "proj-legacy", "env-a:proj-legacy")
            .expect("assign legacy bucket");
        assert!(moved);
        assert_eq!(
            unclaimed_legacy_server_count("env-a", "proj-legacy", "env-a:proj-legacy"),
            None
        );

        let store = McpServerStore::load_from_file(&path).expect("load store");
        assert!(store.project("proj-legacy").is_none());
        let scoped = store.project("env-a:proj-legacy").expect("scoped bucket");
        assert_eq!(scoped.servers.len(), 1);
        assert_eq!(scoped.servers[0].name, "Legacy");
    }
}
