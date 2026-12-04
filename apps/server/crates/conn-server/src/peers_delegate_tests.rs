//! `delegate_task` to another Conn server, over HTTP between two real servers: the child there
//! keeps `delegatedFrom`, so its clients list it under the parent's subagents, for every way
//! one server reaches another (a peer link, an Orbit held session for an Orbit instance or a
//! task copy, and the one-time-token session Orbit pairs for another Node). A server from
//! before the delegate launch refuses the task before it starts anything.

use std::sync::Arc;

use axum::{Router, response::IntoResponse, routing::any};
use conn_engine::Engine;
use serde_json::{Value, json};

use super::*;
use crate::{
    auth::{self, AuthStore, ClientInfo},
    http::AppState,
    orbit_link::{OrbitAccess, Transport},
    table::MethodTable,
};

const MODEL: &str = "claude-haiku-5-5";

/// One Conn server on loopback with `/mcp`, peer links and Linked environments on, a project,
/// and the fake `claudeAgent` provider.
struct Server {
    url: String,
    environment: Arc<Environment>,
    engine: Arc<dyn Engine>,
    peers: Arc<PeerLinks>,
    mcp: Arc<conn_mcp::McpService>,
    project_id: String,
}

impl Server {
    async fn start(name: &str, label: &str, orbit: Option<OrbitAccess>) -> Self {
        let dir =
            std::env::temp_dir().join(format!("conn-delegate-{name}-{}", conn_support::uuid_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("settings.json"),
            r#"{"linkedEnvironmentsEnabled":true}"#,
        )
        .unwrap();
        let environment = Arc::new(
            Environment::load(&dir, Some(label.into()), dir.clone(), Default::default()).unwrap(),
        );
        let workspace = dir.join("project");
        std::fs::create_dir_all(&workspace).unwrap();
        let workspace = workspace.to_string_lossy().into_owned();
        let mut config = conn_engine::EngineConfig::new(dir.join("engine.sqlite"));
        config.projects = vec![conn_engine::ProjectConfig {
            title: "P".into(),
            workspace_root: workspace.clone(),
        }];
        let fake: Arc<dyn conn_provider::Provider> =
            Arc::new(conn_engine::fake::FakeProvider::new("claudeAgent"));
        config.provider_set = Some(conn_provider::ProviderSet::from(vec![fake]));
        let engine: Arc<dyn Engine> = Arc::new(conn_engine::SqliteEngine::open(config).unwrap());
        let peers = PeerLinks::with_orbit(environment.clone(), engine.clone(), orbit);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut deps = crate::methods::Deps {
            peers: Some(peers.clone()),
            environment: Some(environment.clone()),
            engine: Some(engine.clone()),
            ..Default::default()
        };
        let mcp = crate::routes::mcp::service(&deps, addr).unwrap();
        deps.mcp = Some(mcp.clone());
        let state = AppState {
            table: Arc::new(MethodTable::new()),
            auth: environment.auth.clone(),
            descriptor: environment.subscribe_descriptor(),
            engine: None,
            deps,
        };
        tokio::spawn(async move { axum::serve(listener, crate::http::router(state)).await });
        Self {
            url: format!("http://{addr}"),
            environment,
            engine,
            peers,
            mcp,
            project_id: conn_engine::SqliteEngine::project_id_for(&workspace),
        }
    }

    fn id(&self) -> String {
        self.environment.environment_id().to_owned()
    }

    fn auth(&self) -> &Arc<AuthStore> {
        &self.environment.auth
    }

    /// A thread whose run is still going (the fake provider's `hang`), and an agent token for
    /// it, as its provider session would hold.
    async fn running_thread(&self) -> (String, String) {
        let launched = self
            .engine
            .launch_thread(json!({
                "commandId": "launch-parent", "threadId": "thread:parent",
                "projectId": self.project_id, "title": "Planner",
                "runtimeMode": "full-access", "interactionMode": "default",
                "modelSelection": {"instanceId": "claudeAgent", "model": MODEL},
                "workspaceStrategy": {"type": "root"},
                "initialMessage": {"messageId": "m", "text": "hang", "attachments": []},
            }))
            .await
            .unwrap();
        let thread = launched["projection"]["thread"]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let mut turning = false;
        for _ in 0..500 {
            let projection = self
                .engine
                .get_thread_projection(conn_contract::ThreadId::from(thread.as_str()))
                .await
                .unwrap();
            turning = projection["providerTurns"]
                .as_array()
                .is_some_and(|turns| turns.iter().any(|t| t["status"] == "running"))
                && projection["thread"]["activeProviderThreadId"].is_string();
            if turning {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(turning, "no provider turn ran on {thread}");
        let entry = self
            .mcp
            .issue_thread_credential(conn_mcp::ThreadCredentialRequest {
                thread_id: thread.clone(),
                provider_instance_id: "claudeAgent".into(),
                preview: false,
                device: false,
                subagent: false,
            });
        let token = entry
            .authorization
            .strip_prefix("Bearer ")
            .unwrap()
            .to_owned();
        (thread, token)
    }

    /// A session the Orbit Gateway would hold here, made as Orbit makes it: its admin session
    /// (CLI-issued, labeled "Orbit Gateway") mints a pairing code over HTTP, and the code is
    /// spent. `body` is the mint's request body (`{"orbitHeld":true}` or `{}`).
    async fn orbit_session(&self, body: &str) -> auth::IssuedSession {
        let admin = self
            .auth()
            .issue_session(auth::SessionRequest {
                scopes: auth::STANDARD_SCOPES
                    .iter()
                    .map(|s| (*s).to_owned())
                    .collect(),
                label: Some(crate::thread_push::REGISTRATION_LABEL.into()),
                subject: None,
                ttl_ms: auth::SESSION_TTL_MS,
            })
            .unwrap()
            .token;
        let response = send_peer(
            HttpRequest::new(Method::POST, format!("{}/api/auth/pairing-token", self.url))
                .header("content-type", "application/json")
                .secret_header("authorization", "Bearer ", Secret::new(admin))
                .body(body.as_bytes().to_vec()),
        )
        .await
        .unwrap();
        assert_eq!(response.status, 200, "{}", response.text());
        let code = serde_json::from_str::<Value>(&response.text()).unwrap()["credential"]
            .as_str()
            .unwrap()
            .to_owned();
        self.auth()
            .exchange(&code, None, ClientInfo::default())
            .unwrap()
    }

    /// `delegate_task` from the agent holding `token`, over this server's `/mcp`.
    async fn delegate(&self, token: &str, there: &Server) -> Value {
        let arguments = json!({
            "task": "hang",
            "target": {"environmentId": there.id(), "providerInstanceId": "claudeAgent",
                "model": MODEL, "projectId": there.project_id},
        });
        mcp_call(&self.url, token, "delegate_task", arguments).await
    }

    /// The thread the parent's remote task follows there.
    async fn remote_child(&self, parent: &str) -> String {
        let projection = self
            .engine
            .get_thread_projection(conn_contract::ThreadId::from(parent))
            .await
            .unwrap();
        projection["subagents"][0]["remoteChild"]["threadId"]
            .as_str()
            .unwrap_or_else(|| panic!("no remote task: {}", projection["subagents"]))
            .to_owned()
    }

    /// `delegatedFrom` of `thread` here: in its projection, and in the shell row clients list.
    async fn delegated_from(&self, thread: &str) -> Value {
        let projection = self
            .engine
            .get_thread_projection(conn_contract::ThreadId::from(thread))
            .await
            .unwrap();
        let shell = self.engine.shell_snapshot().await.unwrap();
        let row = shell["threads"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["id"] == thread))
            .cloned()
            .unwrap_or_else(|| panic!("no shell row for {thread}: {shell}"));
        assert_eq!(row["delegatedFrom"], projection["thread"]["delegatedFrom"]);
        projection["thread"]["delegatedFrom"].clone()
    }
}

/// One `tools/call` on the `/mcp` at `url` with `token`, in a fresh MCP session. Returns the
/// JSON-RPC reply.
async fn mcp_call(url: &str, token: &str, tool: &str, arguments: Value) -> Value {
    let token = Secret::new(token.to_owned());
    let initialize = json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
        "protocolVersion": PROTOCOL_VERSION, "capabilities": {},
        "clientInfo": {"name": "test-agent", "version": "1"}}});
    let opened = send_peer(PeerLinks::mcp_request(url, &token, &initialize, &[]))
        .await
        .unwrap();
    assert_eq!(opened.status, 200, "{}", opened.text());
    let session = opened.header("mcp-session-id").unwrap().to_owned();
    let headers = [
        ("mcp-session-id", session),
        ("mcp-protocol-version", PROTOCOL_VERSION.to_owned()),
    ];
    let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {"name": tool, "arguments": arguments}});
    let reply = send_peer(PeerLinks::mcp_request(url, &token, &call, &headers))
        .await
        .unwrap();
    assert_eq!(reply.status, 200, "{}", reply.text());
    serde_json::from_str(&response_json(&reply)).unwrap()
}

/// A tool call's structured result; panics on a refusal.
fn ok(reply: &Value) -> Value {
    assert_ne!(reply["result"]["isError"], true, "{reply}");
    reply["result"]["structuredContent"].clone()
}

/// A refused tool call's code and message.
fn refusal(reply: &Value) -> (String, String) {
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    let failure: Value =
        serde_json::from_str(reply["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    (
        failure["code"].as_str().unwrap().to_owned(),
        failure["message"].as_str().unwrap().to_owned(),
    )
}

/// An Orbit Gateway that answers this Node's session read for `environment` with `token` at
/// `url`, as Orbit does for an Orbit instance, a task copy or a linked Node.
fn gateway(environment: String, url: String, token: String) -> OrbitAccess {
    let transport: Transport = Arc::new(move |_method, path| {
        let expected = format!(
            "/api/v1/conn/environments/{}/session",
            conn_support::ids::encode_component(&environment)
        );
        let answer = (path == expected).then(|| {
            json!({"data": {"environment_id": environment, "url": url, "pairing_id": 1,
                "token_type": "Bearer", "access_token": token,
                "expires_at": "2099-01-01T00:00:00.000Z"}, "meta": {}})
            .to_string()
        });
        Box::pin(async move {
            Ok(match answer {
                Some(body) => (200, body),
                None => (404, json!({"error": {"code": "not_found"}}).to_string()),
            })
        })
    });
    OrbitAccess::with_transport(transport)
}

/// Stores a full-access peer link to `there` whose token is `token`, as a link's pairing does.
async fn store_link(peers: &Arc<PeerLinks>, there: &Server, token: &str) {
    store_link_with(peers, there, token, "full-access").await;
}

/// [`store_link`] at `access`.
async fn store_link_with(peers: &Arc<PeerLinks>, there: &Server, token: &str, access: &str) {
    let (id, url, access) = (there.id(), there.url.clone(), access.to_owned());
    let now = now_ms();
    peers
        .change(move |rows| {
            rows.push(Row {
                environment_id: id,
                secret_name: "peer-link-delegate".into(),
                label: "There".into(),
                urls: vec![url],
                access,
                linked_at_ms: now,
                expires_at_ms: now + 60 * 60 * 1000,
                last_reached_at_ms: None,
                last_error: None,
            })
        })
        .await
        .unwrap();
    conn_support::secret_store::write(&peers.secrets_dir, "peer-link-delegate", token.as_bytes())
        .unwrap();
}

/// Delegates from a running thread here to `there`, and checks the child there names that
/// thread as `delegatedFrom`, so it never shows in the main list.
async fn assert_child_is_a_subagent(here: &Server, token: &str, parent: &str, there: &Server) {
    let reply = here.delegate(token, there).await;
    let task = ok(&reply);
    assert!(task["taskId"].is_string(), "{reply}");
    let child = here.remote_child(parent).await;
    assert_eq!(
        there.delegated_from(&child).await,
        json!({"environmentId": here.id(), "threadId": parent, "title": "Planner"}),
    );
}

/// (a) A stored peer link: the session there is the link's MCP client session.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_peer_link_delegate_is_a_subagent_there() {
    let there = Server::start("link-there", "There", None).await;
    let link = there
        .auth()
        .issue_mcp_client_session(
            "Here",
            "full-access",
            true,
            ClientInfo::default(),
            auth::MCP_CLIENT_SESSION_TTL_MS,
        )
        .unwrap();
    let here = Server::start("link-here", "Here", None).await;
    store_link(&here.peers, &there, &link.token).await;
    let (parent, token) = here.running_thread().await;
    assert_child_is_a_subagent(&here, &token, &parent, &there).await;
}

/// A read-only peer link to a server that has the delegate launch: the task is refused for the
/// link's access, never with the upgrade message, and nothing starts there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_read_only_link_is_refused_for_access_not_version() {
    let there = Server::start("ro-there", "There", None).await;
    let link = there
        .auth()
        .issue_mcp_client_session(
            "Here",
            "read-only",
            true,
            ClientInfo::default(),
            auth::MCP_CLIENT_SESSION_TTL_MS,
        )
        .unwrap();
    let here = Server::start("ro-here", "Here", None).await;
    store_link_with(&here.peers, &there, &link.token, "read-only").await;
    let (_, token) = here.running_thread().await;
    let before = there.engine.shell_snapshot().await.unwrap()["threads"].clone();
    let (code, message) = refusal(&here.delegate(&token, &there).await);
    assert_eq!(code, "capability_denied", "{message}");
    assert!(!message.contains("Update Conn"), "{message}");
    assert_eq!(
        there.engine.shell_snapshot().await.unwrap()["threads"],
        before,
        "a thread started there"
    );
}

/// (b) Orbit's held session (`orbitHeld`), read from the Gateway by the real resolver: for an
/// Orbit instance and for a task copy, both of which Orbit registers with an admin session
/// labeled "Orbit Gateway" (`t3-orbit-register`, a copy's `clone-register`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_orbit_held_delegate_is_a_subagent_there() {
    for kind in ["instance", "task-copy"] {
        let there = Server::start(&format!("held-{kind}"), kind, None).await;
        let held = there.orbit_session(r#"{"orbitHeld":true}"#).await;
        assert_eq!(held.principal.subject, auth::SUBJECT_ORBIT_HELD, "{kind}");
        let orbit = gateway(there.id(), there.url.clone(), held.token.clone());
        let here = Server::start(&format!("held-{kind}-here"), "Here", Some(orbit)).await;
        let (parent, token) = here.running_thread().await;
        assert_child_is_a_subagent(&here, &token, &parent, &there).await;
        assert!(here.peers.cached_held(&there.id()).is_some(), "{kind}");
    }
}

/// (c) The session Orbit pairs for another Node with a plain pairing code: subject
/// `one-time-token`, no peer link, as in the agent → beast/mini/nick links.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_one_time_token_delegate_is_a_subagent_there() {
    let there = Server::start("ott-there", "Beast", None).await;
    let session = there.orbit_session("{}").await;
    assert_eq!(session.principal.subject, auth::SUBJECT_ONE_TIME_TOKEN);
    let orbit = gateway(there.id(), there.url.clone(), session.token.clone());
    let here = Server::start("ott-here", "Agent", Some(orbit)).await;
    let (parent, token) = here.running_thread().await;
    assert_child_is_a_subagent(&here, &token, &parent, &there).await;

    // The same session's own launch stays a top-level thread there.
    let own = ok(&mcp_call(
        &there.url,
        &session.token,
        "conn_thread_launch",
        json!({"projectId": there.project_id, "title": "Mine",
            "delegatedFrom": {"environmentId": here.id(), "threadId": parent, "title": "P"},
            "modelSelection": {"instanceId": "claudeAgent", "model": MODEL}}),
    )
    .await);
    assert!(
        there
            .delegated_from(own["threadId"].as_str().unwrap())
            .await
            .is_null()
    );
}

/// (d) A server from before the delegate launch has no such tool. `delegate_task` stops with an
/// upgrade message, and no launch of any kind went there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_server_without_the_marker_refuses_before_any_thread() {
    let called: Arc<Mutex<Vec<String>>> = Arc::default();
    let old = old_server(called.clone()).await;
    let here = Server::start("old-here", "Here", None).await;
    let now = now_ms();
    here.peers
        .change(move |rows| {
            rows.push(Row {
                environment_id: OLD_ID.into(),
                secret_name: "peer-link-old".into(),
                label: "Old".into(),
                urls: vec![old],
                access: "full-access".into(),
                linked_at_ms: now,
                expires_at_ms: now + 60 * 60 * 1000,
                last_reached_at_ms: None,
                last_error: None,
            })
        })
        .await
        .unwrap();
    conn_support::secret_store::write(&here.peers.secrets_dir, "peer-link-old", b"token").unwrap();
    let (parent, token) = here.running_thread().await;
    let reply = mcp_call(
        &here.url,
        &token,
        "delegate_task",
        json!({"task": "hang", "target": {"environmentId": OLD_ID,
            "providerInstanceId": "claudeAgent", "model": MODEL, "projectId": "p"}}),
    )
    .await;
    let (code, message) = refusal(&reply);
    assert_eq!(code, "capability_denied");
    assert!(message.contains("Update Conn on"), "{message}");
    assert_eq!(
        *called.lock().unwrap(),
        [DELEGATE_LAUNCH],
        "the old server was asked to launch otherwise"
    );
    let projection = here
        .engine
        .get_thread_projection(conn_contract::ThreadId::from(parent.as_str()))
        .await
        .unwrap();
    assert!(
        projection["subagents"]
            .as_array()
            .is_none_or(|rows| rows.is_empty()),
        "{}",
        projection["subagents"]
    );
}

const OLD_ID: &str = "environment:old";
const DELEGATE_LAUNCH: &str = "delegate_task_launch";

/// A Conn server from before `delegate_task_launch`, as its `/mcp` answers: it opens sessions
/// and says a tool it does not have is "not found". Records each tool called.
async fn old_server(called: Arc<Mutex<Vec<String>>>) -> String {
    let descriptor = json!({
        "environmentId": OLD_ID, "label": "Old",
        "platform": {"os": "linux", "arch": "x64"}, "serverVersion": "0.7.0",
        "capabilities": {"mcpModeLimitHeader": true, "linkFence": true},
    });
    let router = Router::new()
        .route(
            "/.well-known/t3/environment",
            any(move || {
                let descriptor = descriptor.clone();
                async move { axum::Json(descriptor) }
            }),
        )
        .route(
            "/mcp",
            any(move |body: axum::body::Bytes| {
                let called = called.clone();
                async move {
                    let request: Value = serde_json::from_slice(&body).unwrap_or_default();
                    let reply = match request["method"].as_str() {
                        Some("initialize") => json!({"jsonrpc": "2.0", "id": 0, "result": {
                            "protocolVersion": PROTOCOL_VERSION, "capabilities": {},
                            "serverInfo": {"name": "conn", "version": "0.7.0"}}}),
                        Some("tools/call") => {
                            let tool = request["params"]["name"].as_str().unwrap_or_default();
                            called.lock().unwrap().push(tool.to_owned());
                            json!({"jsonrpc": "2.0", "id": request["id"], "error": {
                                "code": -32602, "message": format!("Tool '{tool}' not found")}})
                        }
                        _ => return axum::http::StatusCode::ACCEPTED.into_response(),
                    };
                    ([("mcp-session-id", "old-session")], axum::Json(reply)).into_response()
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, router).await });
    format!("http://{addr}")
}
