//! The sidecar routes over real HTTP, on an engine with the scripted fake provider and a
//! project that is a throwaway git repository.

use std::{path::PathBuf, process::Command, sync::Arc, time::Duration};

use conn_contract::from_json;
use conn_engine::{Engine, EngineConfig, ProjectConfig, SqliteEngine};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::{AppState, auth, table::MethodTable};

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("conn-orbit-{}", conn_support::uuid_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(std::fs::canonicalize(&dir).unwrap())
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn git(cwd: &std::path::Path, args: &[&str]) {
    let out = Command::new("git")
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .current_dir(cwd)
        .env("GIT_AUTHOR_NAME", "test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

struct Server {
    _dir: TempDir,
    root: PathBuf,
    addr: std::net::SocketAddr,
    engine: Arc<SqliteEngine>,
    /// A session with every standard scope.
    token: String,
    /// A session without `orchestration:read`.
    narrow: String,
}

async fn serve() -> Server {
    let dir = TempDir::new();
    let root = dir.0.join("repo");
    std::fs::create_dir_all(&root).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    git(&root, &["config", "user.name", "test"]);
    git(&root, &["config", "user.email", "test@example.com"]);
    std::fs::write(root.join("a.txt"), "one\n").unwrap();
    git(&root, &["add", "-A"]);
    git(&root, &["commit", "-qm", "init"]);
    serve_in(dir, root).await
}

/// A server over `dir` whose one project is the repository at `root`.
async fn serve_in(dir: TempDir, root: PathBuf) -> Server {
    let mut config = EngineConfig::new(dir.0.join("engine.sqlite"));
    config.projects = vec![ProjectConfig {
        title: "Project".into(),
        workspace_root: root.to_string_lossy().into_owned(),
    }];
    config.providers = vec![Arc::new(conn_engine::fake::FakeProvider::new(
        "claudeAgent",
    ))];
    // As `serve` sets it for every server but an inert copy.
    config.checkpoints = true;
    let engine = Arc::new(SqliteEngine::open(config).unwrap());
    let auth = auth::AuthStore::in_memory();
    let issue = |scopes: Vec<String>| {
        auth.issue_session(auth::SessionRequest {
            scopes,
            label: None,
            subject: None,
            ttl_ms: auth::SESSION_TTL_MS,
        })
        .unwrap()
        .token
    };
    let token = issue(
        auth::STANDARD_SCOPES
            .iter()
            .map(|s| (*s).to_owned())
            .collect(),
    );
    let narrow = issue(vec!["terminal:read".into()]);
    let state = AppState {
        table: Arc::new(MethodTable::new()),
        auth: auth.clone(),
        descriptor: crate::environment::fixed_descriptor(crate::environment::descriptor(
            "env-test", "Test", false, None,
        )),
        engine: Some(engine.clone()),
        deps: Default::default(),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, crate::http::router(state)).await });
    Server {
        _dir: dir,
        root,
        addr,
        engine,
        token,
        narrow,
    }
}

impl Server {
    fn project_id(&self) -> String {
        SqliteEngine::project_id_for(&self.root.to_string_lossy())
    }

    async fn create(&self, thread: &str) {
        self.create_in(thread, Value::Null, Value::Null).await;
    }

    async fn create_in(&self, thread: &str, branch: Value, worktree: Value) {
        let create = json!({
            "type": "thread.create", "commandId": format!("{thread}:create"), "threadId": thread,
            "projectId": self.project_id(), "title": "Secret title",
            "modelSelection": {"instanceId": "claudeAgent", "model": "claude-haiku-4-5"},
            "runtimeMode": "full-access", "interactionMode": "default",
            "branch": branch, "worktreePath": worktree, "createdBy": "user",
            "creationSource": "web",
        });
        self.engine
            .dispatch(from_json(create).unwrap())
            .await
            .ok()
            .unwrap();
    }

    async fn command(&self, command: Value) {
        self.engine
            .dispatch(from_json(command).unwrap())
            .await
            .ok()
            .unwrap();
    }

    async fn send(&self, thread: &str, n: u32, text: &str) {
        let message = json!({
            "type": "message.dispatch", "commandId": format!("{thread}:send:{n}"),
            "threadId": thread, "messageId": format!("message:{thread}:{n}"), "text": text,
            "attachments": [], "dispatchMode": {"type": "start_immediately"},
            "createdBy": "user", "creationSource": "web",
        });
        self.engine
            .dispatch(from_json(message).unwrap())
            .await
            .ok()
            .unwrap();
    }

    /// GET `path` with `token`: the status and the body as JSON (null when not JSON).
    async fn get(&self, path: &str, token: Option<&str>) -> (u16, Value) {
        let mut stream = tokio::net::TcpStream::connect(self.addr).await.unwrap();
        let auth = token.map_or(String::new(), |t| format!("authorization: Bearer {t}\r\n"));
        let request = format!("GET {path} HTTP/1.1\r\nhost: x\r\n{auth}connection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut bytes = Vec::new();
        stream.read_to_end(&mut bytes).await.unwrap();
        let text = String::from_utf8(bytes).unwrap();
        let status = text[9..12].parse().unwrap();
        let body = text.split_once("\r\n\r\n").map_or("", |(_, b)| b);
        (status, serde_json::from_str(body).unwrap_or(Value::Null))
    }

    /// Waits until the thread's latest run settled and `turns` turns are captured.
    async fn wait_turns(&self, thread: &str, turns: u64) {
        for _ in 0..500 {
            let shell = self.engine.shell_snapshot().await.unwrap();
            let settled = shell["threads"].as_array().unwrap().iter().any(|t| {
                t["id"] == thread && matches!(t["status"].as_str(), Some("completed" | "failed"))
            });
            let diff = self.engine.thread_line_diff(thread).await.unwrap();
            if settled && diff.is_some_and(|d| d["turns"] == turns) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let shell = self.engine.shell_snapshot().await.unwrap();
        let row = shell["threads"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["id"] == thread)
            .cloned();
        let diff = self.engine.thread_line_diff(thread).await;
        panic!(
            "thread {thread} never reached {turns} captured turns: status {:?}, diff {diff:?}",
            row.map(|r| r["status"].clone())
        );
    }
}

#[tokio::test(flavor = "current_thread")]
async fn every_route_needs_a_session_with_orchestration_read() {
    let server = serve().await;
    for path in [
        "/api/orbit/events",
        "/api/orbit/threads/t1/usage",
        "/api/orbit/threads/t1/line-diff",
        "/api/orbit/work",
    ] {
        let (status, body) = server.get(path, None).await;
        assert_eq!(status, 401, "{path}");
        assert_eq!(body["code"], "auth_invalid");
        let (status, body) = server.get(path, Some("not-a-token")).await;
        assert_eq!(status, 401, "{path}");
        assert_eq!(body["reason"], "invalid_credential");
        let (status, body) = server.get(path, Some(&server.narrow)).await;
        assert_eq!(status, 403, "{path}");
        assert_eq!(body["requiredPermission"], "orchestration:read");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn usage_and_line_diff_follow_a_threads_turns() {
    let server = serve().await;
    let (status, body) = server
        .get("/api/orbit/threads/nope/usage", Some(&server.token))
        .await;
    assert_eq!((status, &body["reason"]), (404, &json!("thread_not_found")));
    let (status, _) = server
        .get("/api/orbit/threads/nope/line-diff", Some(&server.token))
        .await;
    assert_eq!(status, 404);

    server.create("t1").await;
    server.send("t1", 1, "usage").await;
    server.wait_turns("t1", 1).await;
    // The second turn changes the checkout: one line changed, one added, one new file.
    std::fs::write(server.root.join("a.txt"), "ONE\ntwo\n").unwrap();
    std::fs::write(server.root.join("b.txt"), "b\n").unwrap();
    server.send("t1", 2, "usage").await;
    server.wait_turns("t1", 2).await;

    let (status, usage) = server
        .get("/api/orbit/threads/t1/usage", Some(&server.token))
        .await;
    assert_eq!(status, 200, "{usage}");
    assert_eq!(usage["threadId"], "t1");
    assert_eq!(usage["totals"]["inputTokens"], 2400);
    assert_eq!(usage["totals"]["cachedInputTokens"], 1600);
    assert_eq!(usage["totals"]["outputTokens"], 600);
    assert_eq!(usage["totals"]["turns"], 2);
    assert_eq!(usage["models"].as_array().unwrap().len(), 1);
    assert_eq!(usage["models"][0]["model"], "fake-model");
    assert_eq!(usage["models"][0]["provider"], "claudeAgent");
    assert_eq!(usage["costUsd"], Value::Null);
    assert_eq!(usage["costSource"], "unreported");

    let (status, diff) = server
        .get("/api/orbit/threads/t1/line-diff", Some(&server.token))
        .await;
    assert_eq!(status, 200, "{diff}");
    assert_eq!(
        diff,
        json!({"threadId": "t1", "turns": 2, "files": 2, "additions": 3, "deletions": 1})
    );
}

#[tokio::test(flavor = "current_thread")]
async fn work_lists_unpushed_commits_and_uncommitted_changes() {
    let server = serve().await;
    let (status, body) = server.get("/api/orbit/work", Some(&server.token)).await;
    assert_eq!(status, 200, "{body}");
    // No remote: the one commit is unpushed.
    assert_eq!(body["state"], "dirty");
    let checkout = &body["checkouts"][0];
    assert_eq!(checkout["path"], server.root.to_string_lossy().as_ref());
    assert_eq!(checkout["projectId"], server.project_id());
    assert_eq!(checkout["work"]["hasRemote"], false);
    assert_eq!(checkout["work"]["unpushed"]["count"], 1);
    assert_eq!(
        checkout["work"]["unpushed"]["commits"][0]["subject"],
        "init"
    );
    assert_eq!(checkout["work"]["uncommitted"]["files"], 0);
    assert_eq!(checkout["reason"], Value::Null);

    std::fs::write(server.root.join("c.txt"), "c\n").unwrap();
    let (_, body) = server.get("/api/orbit/work", Some(&server.token)).await;
    let work = &body["checkouts"][0]["work"];
    assert_eq!(work["uncommitted"]["files"], 1);
    assert_eq!(work["uncommitted"]["paths"], json!(["c.txt"]));
}

/// The checkout entry for `path` in a work answer.
fn checkout<'a>(body: &'a Value, path: &std::path::Path) -> &'a Value {
    let path = path.to_string_lossy();
    body["checkouts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["path"] == path.as_ref())
        .unwrap_or_else(|| panic!("no checkout {path} in {body}"))
}

#[tokio::test(flavor = "current_thread")]
async fn work_finds_worktrees_of_archived_and_deleted_threads_and_outside_conn() {
    let server = serve().await;
    // A remote that holds `main`, so the project root itself is clean.
    let origin = server._dir.0.join("origin.git");
    git(
        &server._dir.0,
        &[
            "init",
            "-q",
            "--bare",
            "-b",
            "main",
            origin.to_str().unwrap(),
        ],
    );
    git(
        &server.root,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    git(&server.root, &["push", "-q", "-u", "origin", "main"]);

    // An archived thread's detached worktree: a commit on no branch, and an uncommitted edit.
    let archived = server._dir.0.join("wt-archived");
    git(
        &server.root,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            archived.to_str().unwrap(),
        ],
    );
    std::fs::write(archived.join("a.txt"), "detached\n").unwrap();
    git(&archived, &["commit", "-qam", "detached work"]);
    std::fs::write(archived.join("draft.txt"), "draft\n").unwrap();
    server
        .create_in("ta", Value::Null, json!(archived.to_string_lossy()))
        .await;
    server
        .command(json!({"type": "thread.archive", "commandId": "archive", "threadId": "ta"}))
        .await;

    // A deleted thread's branch worktree with an uncommitted edit.
    let deleted = server._dir.0.join("wt-deleted");
    git(
        &server.root,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "task",
            deleted.to_str().unwrap(),
        ],
    );
    std::fs::write(deleted.join("a.txt"), "deleted thread edit\n").unwrap();
    server
        .create_in("td", json!("task"), json!(deleted.to_string_lossy()))
        .await;
    server
        .command(json!({"type": "thread.delete", "commandId": "delete", "threadId": "td"}))
        .await;

    // A worktree made with `git worktree add`, outside Conn.
    let outside = server._dir.0.join("wt-outside");
    git(
        &server.root,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "manual",
            outside.to_str().unwrap(),
        ],
    );
    std::fs::write(outside.join("new.txt"), "new\n").unwrap();

    let (status, body) = server.get("/api/orbit/work", Some(&server.token)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["state"], "dirty", "{body}");
    assert_eq!(
        checkout(&body, &server.root)["work"]["state"],
        "clean",
        "{body}"
    );

    let row = checkout(&body, &archived);
    assert_eq!(row["threadIds"], json!(["ta"]), "{body}");
    assert_eq!(row["work"]["state"], "dirty");
    assert_eq!(row["work"]["branch"], Value::Null);
    assert_eq!(row["work"]["unpushed"]["head"], 1);
    assert_eq!(
        row["work"]["unpushed"]["commits"][0]["subject"],
        "detached work"
    );
    assert_eq!(row["work"]["uncommitted"]["paths"], json!(["draft.txt"]));

    let row = checkout(&body, &deleted);
    assert_eq!(row["threadIds"], json!(["td"]), "{body}");
    assert_eq!(row["work"]["uncommitted"]["paths"], json!(["a.txt"]));

    let row = checkout(&body, &outside);
    assert_eq!(row["threadIds"], json!([]));
    assert_eq!(row["projectId"], server.project_id());
    assert_eq!(row["work"]["uncommitted"]["paths"], json!(["new.txt"]));

    // A worktree folder removed by hand: listed by git, reported missing, not clean.
    std::fs::remove_dir_all(&outside).unwrap();
    let (_, body) = server.get("/api/orbit/work", Some(&server.token)).await;
    assert_eq!(checkout(&body, &outside)["reason"], "missing");
}

/// A repository whose one commit is pushed to a bare remote: clean.
fn clean_repo(dir: &std::path::Path) {
    let remote = dir.join("remote.git");
    let repo = dir.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(dir, &["init", "-q", "--bare", "remote.git"]);
    git(&repo, &["init", "-q", "-b", "main"]);
    std::fs::write(repo.join("a.txt"), "a\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    git(
        &repo,
        &["remote", "add", "origin", &remote.to_string_lossy()],
    );
    git(&repo, &["push", "-q", "-u", "origin", "main"]);
}

#[tokio::test(flavor = "current_thread")]
async fn work_past_the_limit_is_never_clean() {
    let dir = TempDir::new();
    for name in ["a", "b", "c"] {
        clean_repo(&dir.0.join(name));
    }
    let all = || {
        ["a", "b", "c"]
            .map(|name| {
                let repo = dir.0.join(name).join("repo");
                (
                    repo.to_string_lossy().into_owned(),
                    super::Checkout {
                        exists: true,
                        ..super::Checkout::default()
                    },
                )
            })
            .into_iter()
            .collect::<std::collections::BTreeMap<_, _>>()
    };

    let body = super::read_work(all(), 3, false).await;
    assert_eq!(body["state"], "clean", "{body}");
    assert_eq!(body["truncated"], false);

    // Two of three read: the third is unread, so the answer is unknown, not clean.
    let body = super::read_work(all(), 2, false).await;
    assert_eq!(body["state"], "unknown", "{body}");
    assert_eq!(body["truncated"], true);
    assert_eq!(body["checkouts"].as_array().unwrap().len(), 2);
    assert!(
        body["checkouts"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["work"]["state"] == "clean")
    );

    // A dirty listed checkout still makes the answer dirty.
    std::fs::write(dir.0.join("a").join("repo").join("new.txt"), "n\n").unwrap();
    let body = super::read_work(all(), 2, false).await;
    assert_eq!(body["state"], "dirty", "{body}");
    assert_eq!(body["truncated"], true);
}

#[tokio::test(flavor = "current_thread")]
async fn work_reads_an_archived_threads_worktree() {
    let dir = TempDir::new();
    clean_repo(&dir.0.join("project"));
    clean_repo(&dir.0.join("worktree"));
    let worktree = dir.0.join("worktree").join("repo");
    let root = dir.0.join("project").join("repo");
    let server = serve_in(dir, root).await;

    let create = json!({
        "type": "thread.create", "commandId": "archived:create", "threadId": "archived",
        "projectId": server.project_id(), "title": "Archived",
        "modelSelection": {"instanceId": "claudeAgent", "model": "claude-haiku-4-5"},
        "runtimeMode": "full-access", "interactionMode": "default",
        "branch": "main", "worktreePath": worktree.to_string_lossy(),
        "createdBy": "user", "creationSource": "web",
    });
    let archive = json!({"type": "thread.archive", "commandId": "archived:archive",
        "threadId": "archived"});
    for command in [create, archive] {
        server
            .engine
            .dispatch(from_json(command).unwrap())
            .await
            .ok()
            .unwrap();
    }
    let shell = server.engine.shell_snapshot().await.unwrap();
    assert!(
        shell["threads"]
            .as_array()
            .unwrap()
            .iter()
            .all(|t| t["id"] != "archived"),
        "the thread is archived: {shell}"
    );

    let (status, body) = server.get("/api/orbit/work", Some(&server.token)).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["state"], "clean", "{body}");

    // Uncommitted work in the archived thread's worktree, and nowhere else.
    std::fs::write(worktree.join("new.txt"), "n\n").unwrap();
    let (_, body) = server.get("/api/orbit/work", Some(&server.token)).await;
    assert_eq!(body["state"], "dirty", "{body}");
    assert_eq!(body["truncated"], false);
    let row = body["checkouts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["path"] == worktree.to_string_lossy().as_ref())
        .unwrap_or_else(|| panic!("the worktree is listed: {body}"));
    assert_eq!(row["threadIds"], json!(["archived"]));
    assert_eq!(row["projectId"], server.project_id());
    assert_eq!(row["work"]["uncommitted"]["paths"], json!(["new.txt"]));
}

#[tokio::test(flavor = "current_thread")]
async fn work_whose_worktrees_could_not_all_be_listed_is_never_clean() {
    let dir = TempDir::new();
    clean_repo(&dir.0.join("a"));
    let repo = dir.0.join("a").join("repo");
    let all = std::collections::BTreeMap::from([(
        repo.to_string_lossy().into_owned(),
        super::Checkout {
            exists: true,
            ..super::Checkout::default()
        },
    )]);
    let body = super::read_work(all, 64, true).await;
    assert_eq!(body["state"], "unknown", "{body}");
    assert_eq!(body["checkouts"][0]["work"]["state"], "clean");
}

/// Reads server-sent events from `stream` until `done` holds for the events so far.
async fn read_events(
    stream: &mut tokio::net::TcpStream,
    seen: &mut String,
    done: impl Fn(&[Value]) -> bool,
) -> Vec<Value> {
    let mut buf = [0u8; 4096];
    loop {
        let events: Vec<Value> = seen
            .lines()
            .filter_map(|l| l.strip_prefix("data: "))
            .filter_map(|d| serde_json::from_str(d).ok())
            .collect();
        if done(&events) {
            return events;
        }
        let n = tokio::time::timeout(Duration::from_secs(10), stream.read(&mut buf))
            .await
            .expect("an event in time")
            .unwrap();
        assert!(n > 0, "the stream ended: {seen}");
        seen.push_str(&String::from_utf8_lossy(&buf[..n]));
    }
}

fn has(events: &[Value], kind: &str, thread: &str) -> bool {
    events
        .iter()
        .any(|e| e["type"] == kind && e["threadId"] == thread)
}

#[tokio::test(flavor = "current_thread")]
async fn events_give_the_current_state_then_live_turns() {
    let server = serve().await;
    server.create("t1").await;
    server.send("t1", 1, "hello").await;
    server.wait_turns("t1", 1).await;

    let mut stream = tokio::net::TcpStream::connect(server.addr).await.unwrap();
    let request = format!(
        "GET /api/orbit/events HTTP/1.1\r\nhost: x\r\nauthorization: Bearer {}\r\n\r\n",
        server.token
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut seen = String::new();
    let events = read_events(&mut stream, &mut seen, |e| {
        e.iter().any(|e| e["type"] == "synchronized")
    })
    .await;
    assert!(seen.starts_with("HTTP/1.1 200"), "{seen}");
    assert!(
        seen.to_ascii_lowercase()
            .contains("content-type: text/event-stream")
    );
    let finished = events
        .iter()
        .find(|e| e["type"] == "turn_finished")
        .expect("the finished turn is the initial state");
    assert_eq!(finished["threadId"], "t1");
    assert_eq!(finished["initial"], true);
    assert_eq!(finished["projectId"], server.project_id());

    server.create("t2").await;
    server.send("t2", 1, "question").await;
    let events = read_events(&mut stream, &mut seen, |e| {
        has(e, "waiting_for_input", "t2")
    })
    .await;
    assert!(has(&events, "turn_started", "t2"), "{seen}");
    let asking = events
        .iter()
        .find(|e| e["type"] == "waiting_for_input")
        .unwrap();
    assert_eq!(asking["kind"], "input");
    assert_eq!(asking["initial"], false);
    assert!(asking["requestId"].is_string());
    assert!(!seen.contains("Secret title"), "no titles on the wire");
}

#[tokio::test(flavor = "current_thread")]
async fn a_turn_that_ends_with_a_follow_up_queued_still_ends() {
    let server = serve().await;
    let mut stream = tokio::net::TcpStream::connect(server.addr).await.unwrap();
    let request = format!(
        "GET /api/orbit/events HTTP/1.1\r\nhost: x\r\nauthorization: Bearer {}\r\n\r\n",
        server.token
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut seen = String::new();
    read_events(&mut stream, &mut seen, |e| {
        e.iter().any(|e| e["type"] == "synchronized")
    })
    .await;

    // r1 asks for an approval; r2 is queued behind it, so `latestRunId` names r2.
    server.create("t1").await;
    server.send("t1", 1, "ask").await;
    let events = read_events(&mut stream, &mut seen, |e| {
        has(e, "waiting_for_input", "t1")
    })
    .await;
    let asking = events
        .iter()
        .find(|e| e["type"] == "waiting_for_input")
        .unwrap()
        .clone();
    let first = asking["runId"].as_str().unwrap().to_owned();
    server
        .command(json!({
            "type": "message.dispatch", "commandId": "t1:send:2", "threadId": "t1",
            "messageId": "message:t1:2", "text": "fail", "attachments": [],
            "dispatchMode": {"type": "queue_after_active"},
            "createdBy": "user", "creationSource": "web",
        }))
        .await;
    server
        .command(
            json!({"type": "runtime-request.respond", "commandId": "approve",
            "threadId": "t1", "requestId": asking["requestId"], "decision": "accept"}),
        )
        .await;

    // r1 completes, r2 starts and fails: both runs end, r1 first.
    let events = read_events(&mut stream, &mut seen, |e| {
        e.iter()
            .any(|e| e["type"] == "turn_failed" && e["runId"] != first.as_str())
    })
    .await;
    let order: Vec<(String, String)> = events
        .iter()
        .filter(|e| e["threadId"] == "t1")
        .map(|e| {
            (
                e["type"].as_str().unwrap_or_default().to_owned(),
                e["runId"].as_str().unwrap_or_default().to_owned(),
            )
        })
        .filter(|(kind, _)| kind.starts_with("turn_"))
        .collect();
    let second = order
        .iter()
        .find(|(kind, run)| kind == "turn_failed" && *run != first)
        .unwrap()
        .1
        .clone();
    assert_eq!(
        order,
        [
            ("turn_started".to_owned(), first.clone()),
            ("turn_finished".to_owned(), first),
            ("turn_started".to_owned(), second.clone()),
            ("turn_failed".to_owned(), second),
        ],
        "{seen}"
    );
    let failed = events.iter().find(|e| e["type"] == "turn_failed").unwrap();
    assert_eq!(failed["errorClass"], "provider_error");
}

#[tokio::test(flavor = "current_thread")]
async fn gone_thread_worktrees_do_not_fill_the_checkout_limit() {
    let dir = TempDir::new();
    clean_repo(&dir.0.join("project"));
    let root = dir.0.join("project").join("repo");
    // A live thread's worktree folder that exists but is no repository.
    let plain = dir.0.join("plain");
    std::fs::create_dir_all(&plain).unwrap();
    // More deleted threads than the limit, whose worktree folders are gone: their rows stay.
    let mut threads: Vec<Value> = (0..70)
        .map(|n| {
            json!({"id": format!("gone-{n}"), "projectId": "p1", "deleted": true,
                "worktreePath": dir.0.join(format!("gone-{n}")).to_string_lossy()})
        })
        .collect();
    threads.push(json!({"id": "live", "projectId": "p1",
        "worktreePath": plain.to_string_lossy()}));
    let known = json!({
        "projects": [{"id": "p1", "workspaceRoot": root.to_string_lossy()}],
        "threads": threads,
    });

    let (all, incomplete) = super::checkouts(&known).await;
    assert!(!incomplete);
    let body = super::read_work(all, super::MAX_CHECKOUTS, incomplete).await;
    assert_eq!(body["truncated"], false, "{body}");
    assert_eq!(body["state"], "clean", "{body}");
    let paths: Vec<&str> = body["checkouts"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["path"].as_str())
        .collect();
    assert_eq!(
        paths,
        [
            plain.to_string_lossy().as_ref(),
            root.to_string_lossy().as_ref()
        ],
        "only folders that exist: {body}"
    );
}
