//! Laravel console commands for non-`serve` `conn-server` CLI subcommands.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use laravel::console::{Commands, clap};

use crate::{
    auth::{self, AuthStore, STANDARD_SCOPES},
    home,
};

pub mod commands;

/// State-directory flags accepted in any position on every Conn CLI command.
#[derive(Clone, Debug, Default, clap::Args)]
pub struct GlobalStateDirArgs {
    /// Explicit server state directory.
    #[arg(long = "state-dir", global = true)]
    pub state_dir: Option<PathBuf>,
    /// Base directory (state lives at `<base-dir>/userdata`).
    #[arg(long = "base-dir", global = true)]
    pub base_dir: Option<PathBuf>,
    /// Alias for `--base-dir`.
    #[arg(long = "home-dir", global = true)]
    pub home_dir: Option<PathBuf>,
}

impl GlobalStateDirArgs {
    pub fn resolve(&self) -> Result<PathBuf, String> {
        home::resolve_state_dir(
            self.state_dir.clone(),
            self.base_dir.clone().or_else(|| self.home_dir.clone()),
        )
    }
}

/// Registers all Conn CLI console commands on the Laravel application.
pub fn register(commands: &mut Commands) {
    commands::register(commands);
}

pub(crate) fn resolve_scopes(
    repeated_scope: &[String],
    scopes_list: Option<&str>,
) -> Result<Vec<String>, String> {
    if !repeated_scope.is_empty() {
        return auth::parse_scopes(&repeated_scope.join(" "));
    }
    match scopes_list {
        Some(list) => auth::parse_scopes(list),
        None => Ok(STANDARD_SCOPES.iter().map(|s| (*s).to_owned()).collect()),
    }
}

pub(crate) fn resolve_ttl(ttl: Option<&str>, default: u64) -> Result<u64, String> {
    match ttl {
        Some(ttl) => auth::parse_ttl_ms(ttl).ok_or_else(|| format!("invalid --ttl `{ttl}`")),
        None => Ok(default),
    }
}

pub(crate) fn open_auth(state_dir: &Path) -> Result<Arc<AuthStore>, String> {
    AuthStore::open(state_dir.join("auth.json")).map_err(|e| {
        format!(
            "could not read {}: {e}",
            state_dir.join("auth.json").display()
        )
    })
}

#[cfg(test)]
mod tests {
    use std::fs;

    use laravel::testing::MakesConsoleRequests as _;

    use super::*;
    use crate::laravel_app::build_cli_application;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "conn-console-{label}-{}-{}",
                std::process::id(),
                conn_support::uuid_v4()
            ));
            fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn pair_command_prints_pairing_url_to_stdout() {
        let dir = TempDir::new("pair");
        let app = build_cli_application(&dir.0).expect("build cli app");

        // Without server-runtime.json, pair fails cleanly.
        let missing = app
            .command(&format!("pair --state-dir {}", dir.0.display()))
            .await;
        assert_eq!(missing.exit_code(), 1, "pair without runtime should exit 1");

        // With server-runtime.json, pair writes Pairing URL/Token/Expires to stdout.
        home::RuntimeState::new("127.0.0.1", 3773, "test-owner".into())
            .publish(&dir.0)
            .expect("publish runtime");

        let ok = app
            .command(&format!(
                "pair --state-dir {} --label my-box --ttl 10m",
                dir.0.display()
            ))
            .await;
        ok.assert_successful()
            .assert_output_contains("Pairing with my-box (http://127.0.0.1:3773).")
            .assert_output_contains("Pairing URL: http://127.0.0.1:3773/pair#token=")
            .assert_output_contains("Token: ")
            .assert_output_contains("Expires: ");
    }

    #[tokio::test]
    async fn auth_pairing_and_session_lifecycle_via_console() {
        let dir = TempDir::new("auth");
        let app = build_cli_application(&dir.0).expect("build cli app");
        let sd = dir.0.display().to_string();

        // Create pairing credential with --json and --base-url.
        let created = app
            .command(&format!(
                "auth pairing create --state-dir {sd} --scope orchestration:read --scope orchestration:operate --label cli-test --base-url http://127.0.0.1:3773 --json"
            ))
            .await;
        created.assert_successful();
        let parsed: serde_json::Value =
            serde_json::from_str(created.output().trim()).expect("valid pairing json");
        let pairing_id = parsed["id"].as_str().expect("pairing id").to_owned();
        assert!(
            parsed["pairUrl"]
                .as_str()
                .is_some_and(|u| u.starts_with("http://127.0.0.1:3773/pair#token=")),
            "pairUrl should be formatted from --base-url"
        );

        // List pairing credentials.
        let listed = app
            .command(&format!("auth --state-dir {sd} pairing list --json"))
            .await;
        listed
            .assert_successful()
            .assert_output_contains(&pairing_id);

        // Revoke pairing credential.
        let revoked = app
            .command(&format!(
                "auth pairing revoke {pairing_id} --state-dir {sd}"
            ))
            .await;
        revoked
            .assert_successful()
            .assert_output_contains(&format!("Revoked pairing credential {pairing_id}."));

        // Issue session with --json.
        let issued = app
            .command(&format!(
                "auth session issue --state-dir {sd} --scopes orchestration:read --label cli-sess --subject user-1 --json"
            ))
            .await;
        issued.assert_successful();
        let sess: serde_json::Value =
            serde_json::from_str(issued.output().trim()).expect("valid session json");
        let session_id = sess["sessionId"].as_str().expect("sessionId").to_owned();
        assert_eq!(sess["subject"], "user-1", "subject should match");

        // List sessions.
        let sess_list = app
            .command(&format!("auth session list --state-dir {sd} --json"))
            .await;
        sess_list
            .assert_successful()
            .assert_output_contains(&session_id);

        // Revoke session.
        let sess_revoke = app
            .command(&format!(
                "auth session revoke {session_id} --state-dir {sd}"
            ))
            .await;
        sess_revoke
            .assert_successful()
            .assert_output_contains(&format!("Revoked session {session_id}."));
    }

    #[tokio::test]
    async fn project_add_command_writes_projects_json_and_stdout() {
        let state = TempDir::new("project-state");
        let workspace = TempDir::new("project-ws");
        let app = build_cli_application(&state.0).expect("build cli app");

        let res = app
            .command(&format!(
                "project add {} --title DemoProj --state-dir {}",
                workspace.0.display(),
                state.0.display()
            ))
            .await;
        res.assert_successful()
            .assert_output_contains("Added project ")
            .assert_output_contains("(DemoProj)");
        assert!(
            state.0.join("projects.json").exists(),
            "projects.json should be created"
        );
    }

    #[tokio::test]
    async fn thread_and_environment_commands_return_expected_exit_codes() {
        let state = TempDir::new("thread-env");
        let app = build_cli_application(&state.0).expect("build cli app");
        let sd = state.0.display().to_string();

        // thread list without a running server exits 1.
        let thread_res = app.command(&format!("thread list --state-dir {sd}")).await;
        assert_eq!(
            thread_res.exit_code(),
            1,
            "thread list without running server should exit 1"
        );

        // environment link-orbit with linked environments disabled exits 1 and prints `links_off:` to stderr.
        let env_res = app
            .command(&format!("environment link-orbit env-123 --state-dir {sd}"))
            .await;
        assert_eq!(
            env_res.exit_code(),
            1,
            "environment link-orbit when links are off should exit 1"
        );
        env_res.assert_error_output_contains("links_off:");
    }
}
