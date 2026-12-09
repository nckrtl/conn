//! GitHub PR panel and issues RPC wiring. Core panel state, caching, link sweeps, review guides,
//! and the PR watch loop live in `conn-pull-requests`.

use std::sync::{Arc, OnceLock};

use conn_contract::{from_json, rpc::pull_requests as rpc, to_json};
use conn_pull_requests::{Panel, PanelConfig, PanelError};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::Deps;
use crate::table::{Failure, MethodTable};

fn from_panel_error(error: PanelError) -> Failure {
    match error {
        PanelError::Fail(value) => Failure::Fail(value),
        PanelError::Die(defect) => Failure::Die(defect),
    }
}

/// Lazily initialized so HTTP and RPC share the same bounded cache and refresh state.
#[derive(Clone, Default)]
pub struct Shared(Arc<OnceLock<Arc<Panel>>>);

impl std::fmt::Debug for Shared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Shared")
            .field("initialized", &self.0.get().is_some())
            .finish()
    }
}

impl Shared {
    fn panel(&self, deps: &Deps) -> Option<Arc<Panel>> {
        let engine = deps.engine.clone()?;
        Some(
            self.0
                .get_or_init(|| {
                    let activity = deps.provider_status.clone();
                    Panel::new(PanelConfig {
                        engine,
                        settings: deps.environment.as_ref().map(|e| e.settings.clone()),
                        state_dir: deps.environment.as_ref().map(|e| e.state_dir.clone()),
                        laravel_app: deps.laravel_app.clone(),
                        opportunistic: Arc::new(move |settings| activity.opportunistic(settings)),
                        providers: deps.providers.clone(),
                        text_generators: deps.text_generators.clone(),
                    })
                })
                .clone(),
        )
    }
}

/// The panel's operations `/mcp` uses for the watch and guide tools (`conn_mcp::PullRequestHost`).
pub(crate) fn mcp_host(deps: &Deps) -> Option<conn_mcp::PullRequestHost> {
    let panel = deps.pull_requests.panel(deps)?;
    Some(Arc::new(move |operation: &'static str, input: Value| {
        let panel = panel.clone();
        Box::pin(async move {
            panel
                .mcp_call(operation, input)
                .await
                .map_err(PanelError::into_value)
        }) as conn_engine::BoxFuture<'static, Result<Value, Value>>
    }))
}

/// Starts the pull request watch loop for the server's life.
pub(crate) fn start_watches(deps: &Deps) {
    if let Some(panel) = deps.pull_requests.panel(deps) {
        panel.start_watches();
    }
}

/// The merge rule of worktree cleanup reads a branch's pull request fresh from GitHub, as
/// T3's cleanup calls `branchPullRequest` with `refresh`.
pub(crate) fn merge_lookup(deps: &Deps) -> Option<Arc<dyn crate::worktree_cleanup::MergeLookup>> {
    let panel = deps.pull_requests.panel(deps)?;
    Some(Arc::new(PanelMerges(panel)))
}

struct PanelMerges(Arc<Panel>);

impl crate::worktree_cleanup::MergeLookup for PanelMerges {
    fn branch_pull_request<'a>(
        &'a self,
        project_id: &'a str,
        cwd: &'a std::path::Path,
        branch: &'a str,
    ) -> conn_engine::BoxFuture<'a, Option<crate::worktree_cleanup::PullRequestHead>> {
        Box::pin(async move {
            let found = self.0.branch_pull_request(project_id, cwd, branch).await?;
            Some(crate::worktree_cleanup::PullRequestHead {
                state: found.state,
                head_ref: found.head_ref,
                base_ref: found.base_ref,
                head_sha: found.head_sha,
            })
        })
    }
}

pub(super) fn register(table: &mut MethodTable, deps: &Deps) {
    if let Some(panel) = deps.pull_requests.panel(deps) {
        register_panel(table, panel);
    }
}

fn register_panel(table: &mut MethodTable, panel: Arc<Panel>) {
    macro_rules! unary {
        ($name:literal,$area:ident) => {{
            let panel = panel.clone();
            table.unary($name, move |_, input: rpc::$area::Payload| {
                let panel = panel.clone();
                async move {
                    let result = panel
                        .call(
                            $name.strip_prefix("pullRequests.").unwrap_or($name),
                            to_json(&input),
                        )
                        .await
                        .map_err(from_panel_error)?;
                    from_json::<rpc::$area::Success>(result).map_err(|e| {
                        Failure::die(format!("Invalid pullRequests.{} result: {e}", $name))
                    })
                }
            });
        }};
    }
    unary!("pullRequests.list", list);
    unary!("pullRequests.comment", comment);
    unary!("pullRequests.replyToThread", reply_to_thread);
    unary!("pullRequests.updateComment", update_comment);
    unary!("pullRequests.setReaction", set_reaction);
    unary!("pullRequests.setThreadResolution", set_thread_resolution);
    unary!("pullRequests.submitReview", submit_review);
    unary!("pullRequests.requestReviewers", request_reviewers);
    unary!("pullRequests.reviewerCandidates", reviewer_candidates);
    unary!("pullRequests.labelCandidates", label_candidates);
    unary!("pullRequests.setLabels", set_labels);
    unary!("pullRequests.update", update);
    unary!("pullRequests.runAction", run_action);
    unary!("pullRequests.stack", stack);
    unary!("pullRequests.generateReviewGuide", generate_review_guide);
    unary!("pullRequests.reviewGuide", review_guide);

    unary!("pullRequests.listStats", list_stats);
    unary!("pullRequests.filterOptions", filter_options);
    unary!("pullRequests.detail", detail);
    unary!("pullRequests.summary", summary);
    unary!("pullRequests.checks", checks);
    unary!("pullRequests.changeBreakdown", change_breakdown);
    unary!("pullRequests.diffFileContents", diff_file_contents);
    unary!("pullRequests.activity", activity);
    unary!("pullRequests.threadComments", thread_comments);
    unary!("pullRequests.linkedThreads", linked_threads);
    unary!("pullRequests.preview", preview);
    unary!("pullRequests.routing", routing);
    unary!("pullRequests.routingIdentity", routing_identity);
    unary!("pullRequests.reportState", report_state);
    unary!("pullRequests.invalidate", invalidate);
    unary!("pullRequests.filesViewed", files_viewed);
    unary!("pullRequests.setFilesViewed", set_files_viewed);

    macro_rules! issue {
        ($name:literal,$area:ident) => {{
            let panel = panel.clone();
            table.unary(
                $name,
                move |_, input: conn_contract::rpc::issues::$area::Payload| {
                    let panel = panel.clone();
                    async move {
                        let result = panel
                            .issue_call(
                                $name.strip_prefix("issues.").unwrap_or($name),
                                &to_json(&input),
                            )
                            .await
                            .map_err(from_panel_error)?;
                        from_json::<conn_contract::rpc::issues::$area::Success>(result)
                            .map_err(|e| Failure::die(format!("Invalid {} result: {e}", $name)))
                    }
                },
            );
        }};
    }
    issue!("issues.list", list);
    issue!("issues.detail", detail);
    issue!("issues.linkedThreads", linked_threads);
    issue!("issues.comments", comments);
    issue!("issues.templates", templates);
    issue!("issues.candidates", candidates);
    issue!("issues.create", create);
    issue!("issues.comment", comment);
    issue!("issues.update", update);
    issue!("issues.setState", set_state);
    issue!("issues.react", react);

    for (tag, linked) in [
        ("pullRequests.subscribeRefreshes", false),
        ("pullRequests.subscribeLinkedThreadRefreshes", true),
    ] {
        let panel = panel.clone();
        table.stream(tag, move |_, _: Value| {
            let panel = panel.clone();
            async move {
                let mut changes = panel
                    .subscribe_refreshes(linked)
                    .await
                    .map_err(from_panel_error)?;
                let (tx, rx) = mpsc::channel(1);
                tokio::spawn(async move {
                    loop {
                        let value = *changes.borrow_and_update();
                        if tx.send(Ok(json!(value))).await.is_err() {
                            return;
                        }
                        tokio::select! {
                            _ = tx.closed() => return,
                            result = changes.changed() => if result.is_err() { return; }
                        }
                    }
                });
                Ok(rx)
            }
        });
    }
}

pub(crate) async fn diff(
    deps: &Deps,
    input: conn_contract::PullRequestDiffInput,
) -> Result<Value, Failure> {
    let panel = deps
        .pull_requests
        .panel(deps)
        .ok_or_else(|| from_panel_error(conn_pull_requests::unsupported()))?;
    panel
        .call("diff", to_json(&input))
        .await
        .map_err(from_panel_error)
}

#[cfg(test)]
mod tests {
    use std::{
        os::unix::fs::PermissionsExt,
        path::{Path, PathBuf},
        sync::{
            Arc,
            atomic::{AtomicU64, Ordering},
        },
    };

    use conn_contract::{
        Command, DispatchCommandError, DispatchCommandResult, GetShellSnapshotError,
        GetThreadProjectionError, ShellStreamItem, SubscribeShellInput, SubscribeThreadInput,
        ThreadStreamItem,
    };
    use conn_engine::{BoxFuture, Engine, EngineError, Subscription};
    use conn_source_control::{
        http::{self, HttpRequest, Method},
        pull_requests::normalize::text,
    };
    use serde_json::{Value, json};

    use super::*;
    use crate::table::{CallContext, Handler};

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!(
                "conn-server-pr-http-{}-{}",
                std::process::id(),
                conn_support::uuid_v4()
            ));
            std::fs::create_dir_all(&dir).expect("temp dir");
            Self(dir)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct StubShell(Value);

    impl Engine for StubShell {
        fn dispatch(
            &self,
            _: Command,
        ) -> BoxFuture<'_, Result<DispatchCommandResult, EngineError<DispatchCommandError>>>
        {
            Box::pin(async { Err(EngineError::Internal("not called".into())) })
        }
        fn subscribe_thread(
            &self,
            _: SubscribeThreadInput,
        ) -> BoxFuture<
            '_,
            Result<
                Subscription<ThreadStreamItem, GetThreadProjectionError>,
                EngineError<GetThreadProjectionError>,
            >,
        > {
            Box::pin(async { Err(EngineError::Internal("not called".into())) })
        }
        fn shell_snapshot(
            &self,
        ) -> BoxFuture<'_, Result<Value, EngineError<GetShellSnapshotError>>> {
            let snapshot = self.0.clone();
            Box::pin(async move { Ok(snapshot) })
        }
        fn subscribe_shell(
            &self,
            _: SubscribeShellInput,
        ) -> BoxFuture<
            '_,
            Result<
                Subscription<ShellStreamItem, GetShellSnapshotError>,
                EngineError<GetShellSnapshotError>,
            >,
        > {
            Box::pin(async { Err(EngineError::Internal("not called".into())) })
        }
    }

    fn test_panel(dir: &TestDir, endpoint: &str) -> (Arc<StubShell>, Arc<Panel>) {
        let gh = dir.0.join("gh");
        std::fs::write(&gh, "#!/bin/sh\nprintf '%s\\n' fake-pr-token\n").expect("stub gh");
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).expect("executable");
        let mut path = dir.0.as_os_str().to_os_string();
        path.push(":");
        path.push(std::env::var_os("PATH").unwrap_or_default());
        let engine = Arc::new(StubShell(json!({
            "projects": [{
                "id": "p1",
                "title": "Repo",
                "workspaceRoot": Path::new(&dir.0),
                "repositoryIdentity": { "locator": { "remoteUrl": "git@github.com:a/b.git" } }
            }],
            "threads": []
        })));
        let panel = Panel::new_for_test(
            engine.clone(),
            endpoint.to_owned(),
            vec![("PATH", path), ("HOME", dir.0.clone().into_os_string())],
        );
        (engine, panel)
    }

    async fn call(table: &MethodTable, tag: &str, input: Value) -> Result<Value, Failure> {
        match table.get(tag) {
            Some(Handler::Unary(call)) => call(CallContext::default(), input).await,
            _ => panic!("{tag} is registered"),
        }
    }

    fn reference() -> Value {
        json!({"projectId":"p1","host":"github.com","repository":"a/b","number":7})
    }

    fn revision_head(revision: u64) -> String {
        (revision + 1).to_string().repeat(40)
    }

    fn revision_patch(revision: u64) -> String {
        format!(
            "diff --git a/a.ts b/a.ts\n--- a/a.ts\n+++ b/a.ts\n@@ -1 +1 @@\n-base\n+revision {revision}\n"
        )
    }

    /// Pass 11.1: the guide's detail read records the head it saw, as T3 routes it through the
    /// PR detail service, so the next HTTP diff never serves an older head than the guide showed.
    #[tokio::test]
    async fn the_guides_detail_read_moves_the_http_diff_on() {
        use axum::{
            Json, Router,
            routing::{get, post},
        };
        let revision = Arc::new(AtomicU64::new(0));
        let diff_reads = Arc::new(AtomicU64::new(0));
        let (rev_gql, rev_diff, reads) = (revision.clone(), revision.clone(), diff_reads.clone());
        let api = Router::new()
            .route(
                "/graphql",
                post(move || {
                    let rev = rev_gql.load(Ordering::SeqCst);
                    async move {
                        let mut pr: Value = serde_json::from_str(include_str!(
                            "../../../conn-source-control/src/pull_requests/sample.json"
                        ))
                        .expect("sample");
                        pr["headRefOid"] = json!(revision_head(rev));
                        pr["updatedAt"] = json!(format!("2026-11-2{rev}T15:00:00Z"));
                        Json(json!({"data":{"viewer":{"login":"reader"},"repository":{"pullRequest":pr,"viewerPermission":"WRITE"}}}))
                    }
                }),
            )
            .route(
                "/user",
                get(|| async { Json(json!({"id":12,"login":"reader"})) }),
            )
            .route(
                "/repos/a/b/pulls/7",
                get(move || {
                    reads.fetch_add(1, Ordering::SeqCst);
                    let rev = rev_diff.load(Ordering::SeqCst);
                    async move { revision_patch(rev) }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind api");
        let base = format!("http://{}", listener.local_addr().expect("addr"));
        let api_task = tokio::spawn(async move {
            axum::serve(listener, api).await.expect("api");
        });
        let dir = TestDir::new();
        let (engine, panel) = test_panel(&dir, &base);
        let deps = Deps {
            engine: Some(engine),
            ..Deps::default()
        };
        assert!(
            deps.pull_requests.0.set(panel).is_ok(),
            "inject shared service"
        );
        let mut table = MethodTable::new();
        register(&mut table, &deps);
        let table = Arc::new(table);
        let auth = crate::auth::AuthStore::in_memory();
        let session = auth
            .issue_session(crate::auth::SessionRequest {
                scopes: vec!["orchestration:read".into()],
                label: None,
                subject: None,
                ttl_ms: crate::auth::SESSION_TTL_MS,
            })
            .expect("session");
        let state = crate::AppState {
            table: table.clone(),
            auth,
            descriptor: crate::environment::fixed_descriptor(json!({})),
            engine: deps.engine.clone(),
            deps,
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind server");
        let url = format!(
            "http://{}/api/pull-requests/diff",
            listener.local_addr().expect("addr")
        );
        let server_task = tokio::spawn(async move {
            axum::serve(listener, crate::http::router(state))
                .await
                .expect("server");
        });
        let http_patch = || async {
            let response = http::send(
                HttpRequest::new(Method::Post, url.clone())
                    .header("content-type", "application/json")
                    .header("authorization", format!("Bearer {}", session.token))
                    .body(reference().to_string().into_bytes()),
            )
            .await
            .expect("HTTP diff");
            assert_eq!(response.status, 200, "{}", response.text());
            text(
                &serde_json::from_slice::<Value>(&response.body).expect("JSON"),
                "patch",
            )
            .to_owned()
        };

        let summary = call(&table, "pullRequests.summary", reference())
            .await
            .expect("summary A");
        assert_eq!(summary["updatedAt"], "2026-11-20T15:00:00Z");
        assert_eq!(http_patch().await, revision_patch(0));

        revision.store(1, Ordering::SeqCst);
        let guide = call(&table, "pullRequests.reviewGuide", reference())
            .await
            .expect("guide");
        assert_eq!(guide["currentHeadSha"], revision_head(1));
        assert_eq!(
            (http_patch().await, diff_reads.load(Ordering::SeqCst)),
            (revision_patch(1), 2),
            "the guide showed head B, so the diff is B's"
        );
        server_task.abort();
        api_task.abort();
    }

    #[tokio::test]
    async fn http_diff_shares_the_rpc_panels_cache_and_skips_account_verification() {
        use axum::{Router, routing::get};
        let count = Arc::new(AtomicU64::new(0));
        let counter = count.clone();
        let api = Router::new().route(
            "/repos/a/b/pulls/7",
            get(move || {
                counter.fetch_add(1, Ordering::Relaxed);
                async { "diff --git a/file b/file\n" }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind api");
        let base = format!("http://{}", listener.local_addr().expect("addr"));
        let api_task = tokio::spawn(async move {
            axum::serve(listener, api).await.expect("api");
        });
        let dir = TestDir::new();
        let (engine, panel) = test_panel(&dir, &base);
        let deps = Deps {
            engine: Some(engine),
            ..Deps::default()
        };
        assert!(
            deps.pull_requests.0.set(panel).is_ok(),
            "inject shared service"
        );
        let mut table = MethodTable::new();
        register(&mut table, &deps);
        let table = Arc::new(table);
        let auth = crate::auth::AuthStore::in_memory();
        let session = auth
            .issue_session(crate::auth::SessionRequest {
                scopes: vec!["orchestration:read".into()],
                label: None,
                subject: None,
                ttl_ms: crate::auth::SESSION_TTL_MS,
            })
            .expect("session");
        let state = crate::AppState {
            table: table.clone(),
            auth,
            descriptor: crate::environment::fixed_descriptor(json!({})),
            engine: deps.engine.clone(),
            deps,
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind server");
        let url = format!(
            "http://{}/api/pull-requests/diff",
            listener.local_addr().expect("addr")
        );
        let server_task = tokio::spawn(async move {
            axum::serve(listener, crate::http::router(state))
                .await
                .expect("server");
        });
        let mut input = reference();
        input["expectedAccountId"] = json!("different-account");
        let request = || {
            HttpRequest::new(Method::Post, url.clone())
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {}", session.token))
                .body(input.to_string().into_bytes())
        };
        let (first, second) = tokio::join!(http::send(request()), http::send(request()));
        for response in [first.expect("first"), second.expect("second")] {
            assert_eq!(response.status, 200, "{}", response.text());
            assert_eq!(
                serde_json::from_slice::<Value>(&response.body).expect("JSON")["patch"],
                "diff --git a/file b/file\n"
            );
        }
        assert_eq!(count.load(Ordering::Relaxed), 1, "HTTP callers coalesce");
        http::send(request()).await.expect("warm");
        assert_eq!(
            count.load(Ordering::Relaxed),
            1,
            "HTTP requests share the cache"
        );
        call(
            &table,
            "pullRequests.invalidate",
            json!({"reference":reference()}),
        )
        .await
        .expect("RPC refresh");
        http::send(request()).await.expect("fresh");
        assert_eq!(
            count.load(Ordering::Relaxed),
            2,
            "RPC refresh evicts the HTTP diff"
        );
        server_task.abort();
        api_task.abort();
    }

    #[tokio::test]
    async fn set_files_viewed_requires_write_scope_before_mutating() {
        let dir = TestDir::new();
        let (_engine, panel) = test_panel(&dir, "http://127.0.0.1:1");
        let mut table = MethodTable::new();
        register_panel(&mut table, panel);
        let Some(Handler::Unary(write)) = table.get("pullRequests.setFilesViewed") else {
            panic!("write handler registered");
        };
        let context = CallContext {
            principal: Some(Arc::new(crate::auth::Principal {
                session_id: "test".into(),
                subject: "test".into(),
                scopes: vec!["orchestration:read".into()],
                expires_at_ms: u64::MAX,
            })),
            ..CallContext::default()
        };
        let mut input = reference();
        input["files"] = json!([]);
        let error = write(context, input).await.expect_err("read-only client");
        assert!(
            matches!(error, Failure::Fail(ref v) if v["_tag"] == "EnvironmentAuthorizationError"),
            "typed permission error: {error:?}"
        );
    }
}
