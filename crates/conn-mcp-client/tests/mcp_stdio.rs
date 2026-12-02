//! The MCP session manager against a fake stdio server (`tests/fixtures/fake_mcp_server.py`),
//! and, ignored by default, against `@modelcontextprotocol/server-everything` through `npx`.

use std::collections::BTreeMap;
use std::time::Duration;

use conn_mcp_client::store::{McpListKind, McpSession, McpTool};
use conn_mcp_client::{
    McpConnectRequest, McpEvent, McpEventKind, McpMethod, McpOptions, McpRequest, McpServer,
    McpSessions,
};
use serde_json::{Value, json};
use tokio::sync::mpsc;

fn fixture() -> String {
    format!(
        "{}/tests/fixtures/fake_mcp_server.py",
        env!("CARGO_MANIFEST_DIR")
    )
}

fn fake_server() -> McpServer {
    McpServer::Stdio {
        command: "python3".into(),
        args: vec!["-u".into(), fixture()],
        env: BTreeMap::new(),
        cwd: Some(env!("CARGO_MANIFEST_DIR").into()),
    }
}

fn sessions() -> (McpSessions, mpsc::Receiver<McpEvent>) {
    McpSessions::with_options(McpOptions {
        environment: Some(std::env::vars().collect()),
        ..McpOptions::default()
    })
}

async fn request(sessions: &McpSessions, method: McpMethod, params: Value) -> Value {
    let response = sessions
        .request(McpRequest {
            session_id: "s".into(),
            method,
            params,
        })
        .await;
    assert_eq!(response.error, None, "{} failed", method.as_str());
    response.result
}

/// Every event that arrives until none comes for a moment.
async fn drain(events: &mut mpsc::Receiver<McpEvent>) -> Vec<McpEvent> {
    let mut seen = Vec::new();
    while let Ok(Some(event)) =
        tokio::time::timeout(Duration::from_millis(300), events.recv()).await
    {
        seen.push(event);
    }
    seen
}

fn process_alive(pid: i32) -> bool {
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

#[tokio::test]
async fn talks_to_a_stdio_server() {
    let (sessions, mut events) = sessions();
    let connected = sessions
        .connect(McpConnectRequest {
            session_id: "s".into(),
            server: fake_server(),
        })
        .await;
    assert_eq!(connected.error, None, "connect error");
    let info = connected.info.expect("info");
    assert_eq!(info.name, "fake", "name");
    assert_eq!(info.title.as_deref(), Some("Fake Server"), "title");
    assert_eq!(
        info.protocol_version.as_deref(),
        Some("2025-06-18"),
        "version"
    );
    assert!(
        info.capabilities.tools && info.capabilities.resources && info.capabilities.prompts,
        "capabilities"
    );
    assert!(!info.capabilities.logging, "no logging");

    let tools = request(&sessions, McpMethod::ToolsList, Value::Null).await;
    let names: Vec<&str> = tools["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    assert_eq!(names, ["echo", "fail", "exit", "spawn"], "both pages");
    assert!(tools.get("nextCursor").is_none(), "cursor folded away");

    let echoed = request(
        &sessions,
        McpMethod::ToolsCall,
        json!({ "name": "echo", "arguments": { "message": "hello" } }),
    )
    .await;
    assert_eq!(echoed["content"][0]["text"], "hello", "echo");

    let failed = sessions
        .request(McpRequest {
            session_id: "s".into(),
            method: McpMethod::ToolsCall,
            params: json!({ "name": "fail", "arguments": {} }),
        })
        .await;
    assert_eq!(
        failed.error.as_deref(),
        Some("MCP error -32602: Tool failed on purpose"),
        "rpc error"
    );

    let resources = request(&sessions, McpMethod::ResourcesList, Value::Null).await;
    assert_eq!(
        resources,
        json!({ "resources": [{ "uri": "mem://a", "name": "a" }] }),
        "resources"
    );
    let templates = request(&sessions, McpMethod::ResourceTemplatesList, Value::Null).await;
    assert_eq!(
        templates["resourceTemplates"][0]["uriTemplate"], "mem://{id}",
        "templates"
    );
    let prompts = request(&sessions, McpMethod::PromptsList, Value::Null).await;
    assert_eq!(prompts["prompts"][0]["name"], "greet", "prompts");
    request(&sessions, McpMethod::Ping, Value::Null).await;

    // The log: every message both ways, stderr, and the reply to the server's own ping.
    let log = drain(&mut events).await;
    let mut session = McpSession::default();
    session.begin_connect();
    for event in &log {
        session.receive_event(event);
    }
    assert!(
        log.iter().all(|event| event.session_id == "s"),
        "session id"
    );
    assert!(
        log.iter().any(|event| matches!(&event.kind,
            McpEventKind::Stderr { text } if text.contains("fake server starting"))),
        "stderr logged"
    );
    let sent = |method: &str| {
        log.iter().any(|event| {
            matches!(&event.kind, McpEventKind::Send { message } if message["method"] == method)
        })
    };
    assert!(
        sent("initialize") && sent("notifications/initialized"),
        "handshake logged"
    );
    assert!(
        log.iter().any(|event| matches!(&event.kind,
            McpEventKind::Send { message } if message["id"] == "srv-1" && message["result"] == json!({}))),
        "answered the server's ping"
    );
    let tool_pages = session
        .log
        .iter()
        .filter(|entry| entry.kind == "receive" && entry.method.as_deref() == Some("tools/list"))
        .count();
    assert_eq!(tool_pages, 2, "two pages, each named by its request");
    assert!(
        session
            .log
            .iter()
            .any(|entry| entry.is_error && entry.method.as_deref() == Some("tools/call")),
        "error row"
    );
    session.apply_list(
        McpListKind::Tools,
        &conn_mcp_client::McpResponse {
            error: None,
            result: tools,
            duration_ms: 0.0,
        },
    );
    assert_eq!(
        session.tools.as_deref().map(<[McpTool]>::len),
        Some(4),
        "store parses tools"
    );

    // Disconnect stops the server and anything it left in its process group.
    let spawned = request(&sessions, McpMethod::ToolsCall, json!({ "name": "spawn" })).await;
    let grandchild: i32 = spawned["content"][0]["text"]
        .as_str()
        .and_then(|pid| pid.parse().ok())
        .expect("pid");
    assert!(process_alive(grandchild), "grandchild running");
    sessions.disconnect("s").await;
    assert!(!sessions.is_connected("s"), "disconnected");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!process_alive(grandchild), "process group stopped");
    let after = sessions
        .request(McpRequest {
            session_id: "s".into(),
            method: McpMethod::Ping,
            params: Value::Null,
        })
        .await;
    assert_eq!(
        after.error.as_deref(),
        Some("The server is not connected."),
        "gone"
    );
    let late = drain(&mut events).await;
    assert!(
        !late.iter().any(|event| event.kind == McpEventKind::Closed),
        "a disconnect is not reported as the server closing"
    );
}

#[tokio::test]
async fn reports_a_server_that_exits() {
    let (sessions, mut events) = sessions();
    let connected = sessions
        .connect(McpConnectRequest {
            session_id: "s".into(),
            server: fake_server(),
        })
        .await;
    assert_eq!(connected.error, None, "connect");
    let exited = sessions
        .request(McpRequest {
            session_id: "s".into(),
            method: McpMethod::ToolsCall,
            params: json!({ "name": "exit" }),
        })
        .await;
    assert_eq!(
        exited.error.as_deref(),
        Some("MCP error -32000: Connection closed"),
        "pending call fails"
    );
    let log = drain(&mut events).await;
    assert_eq!(
        log.last().map(|event| &event.kind),
        Some(&McpEventKind::Closed),
        "closed comes last"
    );
    assert!(!sessions.is_connected("s"), "session dropped");
}

#[tokio::test]
async fn explains_failed_connects() {
    let (sessions, _events) = sessions();
    let missing = sessions
        .connect(McpConnectRequest {
            session_id: "s".into(),
            server: McpServer::Stdio {
                command: "definitely-not-a-command-xyz".into(),
                args: Vec::new(),
                env: BTreeMap::new(),
                cwd: None,
            },
        })
        .await;
    assert_eq!(
        missing.error.as_deref(),
        Some("definitely-not-a-command-xyz was not found on this machine's PATH."),
        "not found"
    );
    let crashed = sessions
        .connect(McpConnectRequest {
            session_id: "s".into(),
            server: McpServer::Stdio {
                command: "sh".into(),
                args: vec![
                    "-c".into(),
                    "echo 'cannot start: no key' >&2; exit 1".into(),
                ],
                env: BTreeMap::new(),
                cwd: None,
            },
        })
        .await;
    assert_eq!(
        crashed.error.as_deref(),
        Some("MCP error -32000: Connection closed\n\ncannot start: no key"),
        "stderr appended"
    );
    let bad_url = sessions
        .connect(McpConnectRequest {
            session_id: "s".into(),
            server: McpServer::Http {
                url: "app.test/mcp".into(),
                headers: Vec::new(),
            },
        })
        .await;
    assert_eq!(
        bad_url.error.as_deref(),
        Some("Enter a full URL, such as https://app.test/mcp."),
        "url"
    );
}

/// `cargo test -p conn-desktop --test mcp_stdio -- --ignored` (needs `npx` and the network).
#[tokio::test]
#[ignore = "runs npx and downloads @modelcontextprotocol/server-everything"]
async fn server_everything_over_npx() {
    let (sessions, mut events) = McpSessions::new();
    let connected = sessions
        .connect(McpConnectRequest {
            session_id: "s".into(),
            server: McpServer::Stdio {
                command: "npx".into(),
                args: vec![
                    "-y".into(),
                    "@modelcontextprotocol/server-everything".into(),
                ],
                env: BTreeMap::new(),
                cwd: None,
            },
        })
        .await;
    assert_eq!(connected.error, None, "connect");
    let info = connected.info.expect("info");
    println!("connected: {info:?} in {} ms", connected.duration_ms);
    let tools = request(&sessions, McpMethod::ToolsList, Value::Null).await;
    let names: Vec<&str> = tools["tools"]
        .as_array()
        .expect("tools")
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    println!("tools: {names:?}");
    assert!(names.contains(&"echo"), "has echo");
    let echoed = request(
        &sessions,
        McpMethod::ToolsCall,
        json!({ "name": "echo", "arguments": { "message": "from conn-gpui" } }),
    )
    .await;
    println!("echo: {echoed}");
    let resources = request(&sessions, McpMethod::ResourcesList, Value::Null).await;
    let count = resources["resources"].as_array().map_or(0, Vec::len);
    println!("resources: {count} (paged)");
    assert!(count > 0, "has resources");
    let templates = sessions
        .request(McpRequest {
            session_id: "s".into(),
            method: McpMethod::ResourceTemplatesList,
            params: Value::Null,
        })
        .await;
    println!(
        "templates: {:?}",
        templates.error.as_ref().map_or_else(
            || templates.result["resourceTemplates"]
                .as_array()
                .map_or(0, Vec::len)
                .to_string(),
            Clone::clone
        )
    );
    let prompts = request(&sessions, McpMethod::PromptsList, Value::Null).await;
    println!(
        "prompts: {}",
        prompts["prompts"].as_array().map_or(0, Vec::len)
    );
    request(&sessions, McpMethod::Ping, Value::Null).await;
    sessions.disconnect("s").await;
    let log = drain(&mut events).await;
    println!("log events: {}", log.len());
    assert!(
        log.iter()
            .any(|event| matches!(event.kind, McpEventKind::Send { .. })),
        "logged"
    );
}

/// A server-everything process in its own process group; dropping it stops the group.
struct HttpEverything(std::process::Child);

impl HttpEverything {
    /// Starts it on `port` in `mode` (`streamableHttp` or `sse`).
    fn start(mode: &str, port: u16) -> std::io::Result<Self> {
        use std::os::unix::process::CommandExt;
        std::process::Command::new("sh")
            .args([
                "-lc",
                &format!("exec npx -y @modelcontextprotocol/server-everything {mode}"),
            ])
            .env("PORT", port.to_string())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .process_group(0)
            .spawn()
            .map(Self)
    }
}

impl Drop for HttpEverything {
    fn drop(&mut self) {
        let _ = std::process::Command::new("kill")
            .args(["-TERM", &format!("-{}", self.0.id())])
            .status();
        let _ = self.0.wait();
    }
}

/// Connects, retrying while the server starts (up to 30 seconds).
async fn connect_when_up(
    sessions: &McpSessions,
    server: McpServer,
) -> conn_mcp_client::McpConnectResponse {
    let mut attempts = 0;
    loop {
        let response = sessions
            .connect(McpConnectRequest {
                session_id: "s".into(),
                server: server.clone(),
            })
            .await;
        attempts += 1;
        if response.error.is_none() || attempts >= 60 {
            return response;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// `cargo test -p conn-desktop --test mcp_stdio -- --ignored` (needs `npx` and the network).
#[tokio::test]
#[ignore = "runs npx and downloads @modelcontextprotocol/server-everything"]
async fn server_everything_over_http_and_sse() {
    for (mode, port, sse) in [
        ("streamableHttp", 38_431_u16, false),
        ("sse", 38_432_u16, true),
    ] {
        let _server = HttpEverything::start(mode, port).expect("start server-everything");
        let (sessions, mut events) = sessions();
        let server = if sse {
            McpServer::Sse {
                url: format!("http://127.0.0.1:{port}/sse"),
                headers: Vec::new(),
            }
        } else {
            McpServer::Http {
                url: format!("http://127.0.0.1:{port}/mcp"),
                headers: Vec::new(),
            }
        };
        let connected = connect_when_up(&sessions, server).await;
        let outcome = async {
            assert_eq!(connected.error, None, "{mode} connect");
            let tools = request(&sessions, McpMethod::ToolsList, Value::Null).await;
            let count = tools["tools"].as_array().map_or(0, Vec::len);
            let echoed = request(
                &sessions,
                McpMethod::ToolsCall,
                json!({ "name": "echo", "arguments": { "message": mode } }),
            )
            .await;
            println!("{mode}: {count} tools, echo {echoed}");
            assert!(count > 0, "{mode} tools");
            sessions.disconnect("s").await;
            let log = drain(&mut events).await;
            assert!(
                log.iter()
                    .any(|event| matches!(event.kind, McpEventKind::Receive { .. })),
                "{mode} logged"
            );
        };
        outcome.await;
    }
}

#[tokio::test]
async fn web_bridge_connects_a_saved_server_and_runs_one_agent_call() {
    use std::collections::HashSet;
    use std::sync::Arc;

    use conn_mcp_client::bridge::{
        CAPABILITY_MCP_CALL, CAPABILITY_MCP_CONNECT, CAPABILITY_MCP_SERVERS, McpBridge,
        McpBridgeAction,
    };
    use conn_mcp_client::servers::{McpServerDraft, McpTransport};
    use conn_mcp_client::store::McpServerStore;

    let mut store = McpServerStore::default();
    store.project_mut("p").add(McpServerDraft {
        id: "fake".into(),
        transport: McpTransport::Stdio,
        command_line: format!("python3 -u {}", fixture()),
        ..McpServerDraft::default()
    });
    let (sessions, mut events) = sessions();
    tokio::spawn(async move { while events.recv().await.is_some() {} });
    let bridge = McpBridge::new(sessions, Arc::new(move || store.clone()));
    let granted: HashSet<String> = [
        CAPABILITY_MCP_SERVERS,
        CAPABILITY_MCP_CONNECT,
        CAPABILITY_MCP_CALL,
    ]
    .into_iter()
    .map(str::to_owned)
    .collect();

    let reply = bridge
        .dispatch(
            McpBridgeAction::AgentCall {
                project_key: "p".into(),
                server: None,
                server_id: None,
                tool: "echo".into(),
                arguments: json!({"message": "hi"})
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
                workspace_root: Some(env!("CARGO_MANIFEST_DIR").into()),
                generation: None,
            },
            &granted,
        )
        .await;
    assert_eq!(reply.error, None, "agent call error");
    assert_eq!(reply.result["serverId"], json!("fake"));
    assert_eq!(reply.result["agent"]["tool"], json!("echo"));
    assert_eq!(reply.result["agent"]["content"][0]["text"], json!("hi"));
    assert_eq!(reply.result["result"]["content"][0]["text"], json!("hi"));

    assert!(reply.result["agent"]["server"] == "python3", "call label");

    let connected = bridge
        .dispatch(
            McpBridgeAction::AgentConnect {
                project_key: "p".into(),
                server: None,
                server_id: None,
                workspace_root: None,
            },
            &granted,
        )
        .await;
    assert!(
        connected.error.is_none() && connected.result["agent"]["server"] == "python3",
        "connect label"
    );

    let missing = bridge
        .dispatch(
            McpBridgeAction::AgentCall {
                project_key: "p".into(),
                server: None,
                server_id: None,
                tool: "missing".into(),
                arguments: serde_json::Map::new(),
                workspace_root: None,
                generation: None,
            },
            &granted,
        )
        .await;
    assert!(
        missing
            .error
            .as_deref()
            .is_some_and(|message| message.starts_with("python3 has no tool")),
        "missing tool label"
    );

    let listed = bridge
        .dispatch(
            McpBridgeAction::Servers {
                project_key: "p".into(),
            },
            &granted,
        )
        .await;
    assert_eq!(listed.result["servers"][0]["connected"], json!(true));

    let failed = bridge
        .dispatch(
            McpBridgeAction::Call {
                project_key: "p".into(),
                server_id: "fake".into(),
                tool: "fail".into(),
                arguments: serde_json::Map::new(),
                generation: None,
            },
            &granted,
        )
        .await;
    assert!(
        failed
            .error
            .as_deref()
            .is_some_and(|error| error.contains("Tool failed on purpose")),
        "{failed:?}"
    );

    bridge.disconnect_all().await;
}

mod web_bridge {
    use std::collections::HashSet;
    use std::sync::{Arc, Mutex, PoisonError};

    use conn_mcp_client::McpSessions;
    use conn_mcp_client::bridge::{
        CAPABILITY_MCP_CALL, CAPABILITY_MCP_CONNECT, CAPABILITY_MCP_SERVERS, McpBridge,
        McpBridgeAction, McpBridgeReply,
    };
    use conn_mcp_client::servers::{McpServerDraft, McpTransport};
    use conn_mcp_client::store::McpServerStore;
    use serde_json::{Map, json};

    fn fixture() -> String {
        format!(
            "{}/tests/fixtures/bridge_mcp_server.py",
            env!("CARGO_MANIFEST_DIR")
        )
    }

    fn stdio(id: &str, name: &str, extra: &str) -> McpServerDraft {
        McpServerDraft {
            id: id.into(),
            name: name.into(),
            transport: McpTransport::Stdio,
            command_line: format!("python3 -u {} {extra}", fixture()),
            ..McpServerDraft::default()
        }
    }

    type Store = Arc<Mutex<McpServerStore>>;

    fn bridge(drafts: Vec<McpServerDraft>) -> (McpBridge, Store) {
        let mut store = McpServerStore::default();
        for draft in drafts {
            store.project_mut("p").add(draft);
        }
        let store = Arc::new(Mutex::new(store));
        let (sessions, mut events) = McpSessions::with_options(conn_mcp_client::McpOptions {
            environment: Some(std::env::vars().collect()),
            ..conn_mcp_client::McpOptions::default()
        });
        let loader = Arc::clone(&store);
        let bridge = McpBridge::new(
            sessions,
            Arc::new(move || {
                loader
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone()
            }),
        );
        let observe = bridge.event_observer();
        tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                observe(&event);
            }
        });
        (bridge, store)
    }

    fn caps(names: &[&str]) -> HashSet<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    fn all() -> HashSet<String> {
        caps(&[
            CAPABILITY_MCP_SERVERS,
            CAPABILITY_MCP_CONNECT,
            CAPABILITY_MCP_CALL,
        ])
    }

    fn agent_call(server: Option<&str>, tool: &str, root: Option<&str>) -> McpBridgeAction {
        McpBridgeAction::AgentCall {
            project_key: "p".into(),
            server: server.map(str::to_owned),
            server_id: None,
            tool: tool.into(),
            arguments: Map::new(),
            workspace_root: root.map(str::to_owned),
            generation: None,
        }
    }

    fn page_call(server_id: &str, tool: &str) -> McpBridgeAction {
        McpBridgeAction::Call {
            project_key: "p".into(),
            server_id: server_id.into(),
            tool: tool.into(),
            arguments: Map::new(),
            generation: None,
        }
    }

    fn page_connect(server_id: &str, root: Option<&str>) -> McpBridgeAction {
        McpBridgeAction::Connect {
            project_key: "p".into(),
            server_id: server_id.into(),
            workspace_root: root.map(str::to_owned),
        }
    }

    fn text(reply: &McpBridgeReply) -> String {
        assert_eq!(reply.error, None, "{reply:?}");
        let result = if reply.result.get("result").is_some() {
            &reply.result["result"]
        } else {
            &reply.result
        };
        result["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    }

    #[tokio::test]
    async fn protocol_log_keeps_redacted_native_events_for_the_visible_owner_and_generation() {
        let marker = "fixture-only-private-payload";
        let mut store = McpServerStore::default();
        store.project_mut("p").add(stdio("a", "A", "--log-probe"));
        let (sessions, mut events) = McpSessions::with_options(conn_mcp_client::McpOptions {
            environment: Some(std::env::vars().collect()),
            ..Default::default()
        });
        let bridge = McpBridge::new(sessions, Arc::new(move || store.clone()));
        let observe = bridge.event_observer();
        let caps = all();
        let log = |action: &str, owner: &str, project: &str, generation: u64| -> McpBridgeAction {
            serde_json::from_value(json!({"action":action,"ownerKey":owner,"projectKey":project,"serverId":"a","generation":generation})).expect("typed Log request")
        };
        let picker = McpBridgeAction::Servers {
            project_key: "p".into(),
        };
        bridge.set_config_context("local:A", Some("p"), None);
        bridge.set_config_visible(true);
        let gen_a = bridge
            .dispatch(page_connect("a", None), &caps)
            .await
            .generation
            .expect("connected");
        let probe = serde_json::from_value(json!({"action":"call","projectKey":"p","serverId":"a","tool":"log_probe","arguments":{"marker":marker},"generation":gen_a})).expect("typed fixture call");
        let reply = bridge.dispatch(probe, &caps).await;
        assert!(reply.error.is_some(), "fixture sent an RPC error");
        let mut stderr_received = false;
        while !stderr_received {
            let event = events.recv().await.expect("fixture stderr");
            stderr_received = matches!(event.kind, conn_mcp_client::McpEventKind::Stderr { .. });
            observe(&event);
        }
        while let Ok(event) = events.try_recv() {
            observe(&event);
        }
        let read = log("protocolLog", "local:A", "p", gen_a);
        let clear = log("clearProtocolLog", "local:A", "p", gen_a);
        let first = bridge.dispatch(read.clone(), &caps).await;
        assert!(first.error.is_none());
        let serialized = first.result.to_string();
        assert!(!serialized.contains(marker) && !serialized.contains("708334"));
        let rows = first.result["entries"].as_array().expect("native rows");
        assert!(
            rows.windows(2)
                .all(|pair| pair[0]["id"].as_u64() < pair[1]["id"].as_u64())
        );
        assert!(
            rows.iter()
                .any(|r| r["method"] == "initialize" && r["kind"] == "send")
        );
        assert!(rows.iter().any(|r| r["method"] == "tools/call"
            && r["kind"] == "receive"
            && r["isError"] == true
            && r["message"]["error"] == "[redacted]"));
        assert!(
            rows.iter().any(|r| r["kind"] == "stderr"
                && r["text"] == "[redacted]"
                && r["message"].is_null())
        );
        assert!(
            rows.iter()
                .any(|r| r["method"] == "[redacted]" && r["message"]["params"] == "[redacted]")
        );
        let last_id = rows.last().expect("log row")["id"]
            .as_u64()
            .expect("row id");
        assert_eq!(
            bridge.dispatch(picker.clone(), &caps).await.result["servers"][0]["logGeneration"],
            gen_a
        );
        assert!(
            bridge
                .dispatch(clear.clone(), &HashSet::new())
                .await
                .error
                .is_some()
        );
        bridge.set_config_visible(false);
        for action in [&read, &clear] {
            assert!(bridge.dispatch(action.clone(), &caps).await.error.is_some());
        }
        bridge.set_config_visible(true);
        assert!(
            bridge
                .dispatch(log("clearProtocolLog", "local:A", "linked:p", gen_a), &caps)
                .await
                .error
                .is_some()
        );
        assert_eq!(
            bridge.dispatch(read.clone(), &caps).await.result,
            first.result
        );
        assert_eq!(
            bridge.dispatch(clear.clone(), &caps).await.result["entries"],
            json!([])
        );
        assert!(
            bridge
                .dispatch(page_call("a", "who"), &caps)
                .await
                .error
                .is_none()
        );
        while let Ok(event) = events.try_recv() {
            observe(&event);
        }
        let after = bridge.dispatch(read.clone(), &caps).await.result;
        assert!(
            after["entries"][0]["id"]
                .as_u64()
                .is_some_and(|id| id > last_id)
        );

        bridge
            .dispatch(
                McpBridgeAction::Disconnect {
                    project_key: "p".into(),
                    server_id: "a".into(),
                },
                &caps,
            )
            .await;
        while let Ok(event) = events.try_recv() {
            observe(&event);
        }
        assert!(
            bridge.dispatch(read.clone(), &caps).await.error.is_none(),
            "read after disconnect"
        );
        bridge.set_config_context("local:B", Some("p"), None);
        assert!(
            bridge.dispatch(picker.clone(), &caps).await.result["servers"][0]
                .get("logGeneration")
                .is_none()
        );
        for owner in ["local:A", "local:B"] {
            for action in ["protocolLog", "clearProtocolLog"] {
                assert!(
                    bridge
                        .dispatch(log(action, owner, "p", gen_a), &caps)
                        .await
                        .error
                        .is_some()
                );
            }
        }
        bridge.set_config_context("local:A", Some("p"), None);
        let gen_b = bridge
            .dispatch(page_connect("a", None), &caps)
            .await
            .generation
            .expect("reconnect");
        while let Ok(event) = events.try_recv() {
            observe(&event);
        }
        assert_ne!(gen_a, gen_b);
        assert!(bridge.dispatch(clear, &caps).await.error.is_some());
        assert!(bridge.dispatch(read, &caps).await.error.is_some());
        assert!(
            bridge
                .dispatch(log("protocolLog", "local:A", "p", gen_b), &caps)
                .await
                .result["entries"]
                .as_array()
                .is_some_and(|r| !r.is_empty())
        );
        let _ = bridge.dispatch(page_call("a", "log_close"), &caps).await;
        loop {
            let event = events.recv().await.expect("fixture peer close");
            observe(&event);
            if matches!(event.kind, conn_mcp_client::McpEventKind::Closed) {
                break;
            }
        }
        let closed = bridge
            .dispatch(log("protocolLog", "local:A", "p", gen_b), &caps)
            .await;
        assert!(
            closed.result["entries"]
                .as_array()
                .expect("closed log")
                .iter()
                .any(|r| r["kind"] == "closed" && r["message"].is_null())
        );
        bridge.disconnect_all().await;
    }

    #[tokio::test]
    async fn native_catalog_rows_run_only_on_the_generation_that_listed_them() {
        let marker = "catalog-fixture-private";
        let mut draft = stdio("a", "A", "");
        draft.command_line = format!("python3 -u {}", super::fixture());
        draft.env.push(conn_mcp_client::servers::McpRow::new(
            "MCP_TEST_PRIVATE",
            marker,
        ));
        let (bridge, _) = bridge(vec![draft]);
        bridge.set_config_context("local:thread", Some("p"), None);
        let generation = bridge
            .dispatch(page_connect("a", None), &all())
            .await
            .generation
            .expect("connected");
        let run = |action: &str,
                   id: &serde_json::Value,
                   args: serde_json::Value,
                   session_gen: u64| {
            let req:McpBridgeAction=serde_json::from_value(json!({"action":action,"serverId":"a","projectKey":"p","ownerKey":"local:thread","generation":session_gen,"id":id,"arguments":args})).expect("typed action");
            let bridge = bridge.clone();
            async move { bridge.dispatch(req, &all()).await }
        };
        let empty = serde_json::Value::Null;
        let resources = run("resources", &empty, json!({}), generation).await;
        assert!(resources.error.is_none(), "resource catalog");
        assert!(
            !resources
                .result
                .to_string()
                .contains("runtime-fixture-locator"),
            "resource locator must stay on the host"
        );
        let concrete = &resources.result["resources"][0];
        let refreshed = run("resources", &empty, json!({}), generation).await;
        assert_eq!(
            concrete["id"], refreshed.result["resources"][0]["id"],
            "stable selection on refresh"
        );
        let template = &resources.result["resourceTemplates"][0];
        assert_eq!(template["variables"], json!(["id"]));
        let read = run("readResource", &concrete["id"], json!({}), generation).await;
        assert!(
            read.error.is_none() && read.result["contents"][0]["uri"] == "mem://a",
            "concrete URI read"
        );
        assert!(
            !read.result.to_string().contains(marker)
                && !read.result.to_string().contains("runtime-fixture-locator"),
            "resource disclosed private settings"
        );
        let read = run(
            "readResource",
            &template["id"],
            json!({"id":"two words"}),
            generation,
        )
        .await;
        assert_eq!(read.result["contents"][0]["uri"], "mem://two%20words");
        assert!(
            run("readResource", &template["id"], json!({}), generation)
                .await
                .error
                .is_some(),
            "required variable"
        );
        let prompts = run("prompts", &empty, json!({}), generation).await;
        let prompt = &prompts.result["prompts"][0];
        assert_eq!(prompt["arguments"][0]["name"], "who");
        let got = run(
            "getPrompt",
            &prompt["id"],
            json!({"who":"catalog guest"}),
            generation,
        )
        .await;
        assert_eq!(
            got.result["messages"][0]["content"]["text"],
            "catalog guest"
        );
        assert!(
            run("readResource", &prompt["id"], json!({}), generation)
                .await
                .error
                .is_some(),
            "cross-kind id"
        );
        bridge.set_config_context("local:other-thread", Some("p"), None);
        assert!(
            run("getPrompt", &prompt["id"], json!({}), generation)
                .await
                .error
                .is_some(),
            "late action from another thread"
        );
        bridge.set_config_context("local:thread", Some("p"), None);
        let next = bridge
            .dispatch(page_connect("a", None), &all())
            .await
            .generation
            .expect("reconnect");
        assert!(
            run("getPrompt", &prompt["id"], json!({}), generation)
                .await
                .error
                .is_some(),
            "old generation"
        );
        assert!(
            run("getPrompt", &prompt["id"], json!({}), next)
                .await
                .error
                .is_some(),
            "old row id"
        );
        bridge.disconnect_all().await;
    }

    #[tokio::test]
    async fn server_controls_share_the_native_store_and_keep_saved_values_private() {
        use conn_mcp_client::bridge::CAPABILITY_MCP_CONFIGURE;
        let dir = tempfile_dir("settings");
        let path = dir.join("mcp.json");
        let marker = "private-config-fixture";
        std::fs::write(
            dir.join(".mcp.json"),
            json!({"mcpServers":{"project fixture":{
                "command":"python3","args":["-u",super::fixture()],"env":{"PRIVATE":marker}
            }}})
            .to_string(),
        )
        .expect("fixture import");
        let (sessions, mut events) = super::sessions();
        let store_path = path.clone();
        let bridge = McpBridge::new(
            sessions,
            Arc::new(move || McpServerStore::load_from_file(&store_path).expect("native store")),
        )
        .with_config_file(path.clone());
        let observer = bridge.event_observer();
        tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                observer(&event);
            }
        });
        bridge.set_config_context("local:thread", "p".into(), Some(&dir));
        bridge.set_config_visible(true);
        let granted = caps(&[CAPABILITY_MCP_CONFIGURE]);
        let config =
            |owner: &str, key: &str, change: Option<serde_json::Value>, caps: HashSet<String>| {
                let mut action = json!({"action":"serverConfig","ownerKey":owner,"projectKey":key});
                if let Some(change) = change {
                    action["action"] = json!("configureServer");
                    action["change"] = change;
                }
                let action = serde_json::from_value(action).expect("config action");
                let bridge = bridge.clone();
                async move {
                    let reply = bridge.dispatch(action, &caps).await;
                    assert!(
                        !serde_json::to_string(&reply)
                            .expect("public reply")
                            .contains(marker),
                        "private setting disclosed"
                    );
                    reply
                }
            };
        let edit = |change| config("local:thread", "p", Some(change), granted.clone());
        assert!(
            config("local:thread", "p", Some(json!({"op":"create"})), all())
                .await
                .error
                .is_some(),
            "write capability"
        );
        assert!(
            config(
                "other:thread",
                "p",
                Some(json!({"op":"create"})),
                granted.clone()
            )
            .await
            .error
            .is_some(),
            "owner binding"
        );
        assert!(
            config(
                "local:thread",
                "q",
                Some(json!({"op":"create"})),
                granted.clone()
            )
            .await
            .error
            .is_some(),
            "project binding"
        );
        let list = config("local:thread", "p", None, granted.clone()).await;
        assert_eq!(list.result["imports"][0]["id"], "mcp.json:project fixture");
        assert!(!path.exists(), "browsing imports must not create the store");
        let imported = edit(json!({"op":"import","serverId":"mcp.json:project fixture"})).await;
        let server = &imported.result["servers"][0];
        let id = &server["id"];
        assert!(
            server["connected"] == false && server["command"] == "python3",
            "import never starts a command"
        );
        let row = &server["env"][0];
        assert!(row.get("value").is_none() && row["hasValue"] == true);
        let row_id = &row["id"];
        edit(json!({"op":"editRow","serverId":id,"kind":"env","rowId":row_id,"name":"RENAMED","enabled":false})).await;
        let dup = edit(json!({"op":"duplicate","serverId":id})).await;
        let copied = &dup.result["servers"][1];
        assert!(copied["selected"] == true && copied["env"][0]["id"] != *row_id);
        let saved = McpServerStore::load_from_file(&path).expect("native read");
        let original = &saved.project("p").expect("project").servers[0];
        assert!(
            original.env[0].value == marker
                && original.env[0].name == "RENAMED"
                && !original.env[0].enabled,
            "omitted value preserved"
        );
        let created = edit(json!({"op":"create"})).await;
        let new_id = &created.result["servers"][2]["id"];
        let updated=edit(json!({"op":"edit","serverId":new_id,"name":"Example","transport":"sse","url":format!("https://example.test/mcp?token={marker}")})).await;
        assert!(updated.result["servers"][2]["url"] == "https://example.test/mcp");
        let add = edit(json!({"op":"addRow","serverId":new_id,"kind":"headers"})).await;
        let header = &add.result["servers"][2]["headers"][0]["id"];
        edit(json!({"op":"editRow","serverId":new_id,"kind":"headers","rowId":header,"name":"X-Fixture","value":marker})).await;
        let cleared = edit(
            json!({"op":"editRow","serverId":new_id,"kind":"headers","rowId":header,"value":""}),
        )
        .await;
        assert!(cleared.result["servers"][2]["headers"][0]["hasValue"] == false);
        let removed =
            edit(json!({"op":"removeRow","serverId":new_id,"kind":"headers","rowId":header})).await;
        assert_eq!(removed.result["servers"][2]["headers"], json!([]));
        let selected = edit(json!({"op":"select","serverId":id})).await;
        assert_eq!(selected.result["servers"][0]["selected"], true);
        let deleted = edit(json!({"op":"delete","serverId":id})).await;
        assert_eq!(deleted.result["servers"][0]["id"], copied["id"]);
        assert_eq!(deleted.result["servers"][0]["selected"], true);
        let active_id = copied["id"].as_str().expect("server ID");
        let connected = bridge.dispatch(page_connect(active_id, None), &all()).await;
        assert!(
            connected.error.is_none(),
            "imported stdio fixture connects through the original settings"
        );
        let list = bridge
            .dispatch(
                McpBridgeAction::Servers {
                    project_key: "p".into(),
                },
                &all(),
            )
            .await;
        assert!(list.error.is_none());
        assert!(
            config("local:thread", "p", None, granted.clone())
                .await
                .error
                .is_none()
        );
        assert!(
            edit(json!({"op":"select", "serverId":active_id}))
                .await
                .error
                .is_none()
        );
        let catalog: McpBridgeAction=serde_json::from_value(json!({"action":"resources","projectKey":"p","ownerKey":"local:thread","serverId":active_id,"generation":connected.generation})).expect("catalog");
        assert!(
            !bridge.dispatch(catalog.clone(), &all()).await.result["resources"]
                .as_array()
                .expect("resources")
                .is_empty()
        );
        edit(json!({"op":"delete","serverId":active_id})).await;
        assert!(
            bridge.dispatch(catalog, &all()).await.error.is_some(),
            "deleted generation retired"
        );
        bridge.set_config_context("linked:thread", Some("other"), None);
        assert!(
            edit(json!({"op":"delete","serverId":new_id}))
                .await
                .error
                .is_some(),
            "stale route cannot write"
        );
        std::fs::write(&path, "malformed").expect("invalid file fixture");
        assert!(
            config(
                "linked:thread",
                "other",
                Some(json!({"op":"create"})),
                granted
            )
            .await
            .error
            .is_some()
        );
        assert_eq!(
            std::fs::read_to_string(path).expect("file retained"),
            "malformed"
        );
        bridge.disconnect_all().await;
        std::fs::remove_dir_all(dir).expect("remove test fixture");
    }

    #[tokio::test]
    async fn calls_never_use_superseded_or_deleted_settings() {
        let (bridge, store) = bridge(vec![stdio("a", "A", "first")]);
        assert_eq!(
            bridge.dispatch(page_connect("a", None), &all()).await.error,
            None
        );
        assert_eq!(
            text(&bridge.dispatch(page_call("a", "who"), &all()).await),
            "first"
        );

        store
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .project_mut("p")
            .change("a", |draft| {
                draft.command_line = format!("python3 -u {} second", fixture());
            });
        let listed = bridge
            .dispatch(
                McpBridgeAction::Servers {
                    project_key: "p".into(),
                },
                &all(),
            )
            .await;
        assert_eq!(listed.result["servers"][0]["connected"], json!(false));
        let stale = bridge.dispatch(page_call("a", "who"), &all()).await;
        assert!(
            stale
                .error
                .as_deref()
                .is_some_and(|e| e.contains("changed")),
            "{stale:?}"
        );
        let tools = bridge
            .dispatch(
                McpBridgeAction::Tools {
                    project_key: "p".into(),
                    server_id: "a".into(),
                    generation: None,
                },
                &all(),
            )
            .await;
        assert!(tools.error.is_some(), "tools on a stale session: {tools:?}");
        assert_eq!(
            text(
                &bridge
                    .dispatch(agent_call(Some("A"), "who", None), &all())
                    .await
            ),
            "second"
        );

        store
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .project_mut("p")
            .remove("a");
        let deleted = bridge.dispatch(page_call("a", "who"), &all()).await;
        assert_eq!(
            deleted.error.as_deref(),
            Some("No saved MCP server with id \"a\".")
        );
        bridge.disconnect_all().await;
    }

    #[tokio::test]
    async fn stdio_runs_in_the_requested_workspace_or_fails() {
        let (bridge, _store) = bridge(vec![stdio("a", "A", "")]);
        let missing = bridge
            .dispatch(
                page_connect("a", Some("/nonexistent/conn-bridge-root")),
                &all(),
            )
            .await;
        assert!(
            missing
                .error
                .as_deref()
                .is_some_and(|e| e.contains("workspace folder")),
            "{missing:?}"
        );
        let first = tempfile_dir("first");
        let second = tempfile_dir("second");
        let cwd = |dir: &std::path::Path| dir.canonicalize().expect("dir").display().to_string();
        let ran = text(
            &bridge
                .dispatch(agent_call(None, "cwd", Some(&cwd(&first))), &all())
                .await,
        );
        assert_eq!(ran, cwd(&first));
        let ran = text(
            &bridge
                .dispatch(agent_call(None, "cwd", Some(&cwd(&second))), &all())
                .await,
        );
        assert_eq!(ran, cwd(&second), "a second workspace gets its own process");
        let reused = text(&bridge.dispatch(agent_call(None, "cwd", None), &all()).await);
        assert_eq!(
            reused,
            cwd(&second),
            "no workspace reuses the connected one"
        );
        bridge.disconnect_all().await;
        let _ = std::fs::remove_dir_all(first);
        let _ = std::fs::remove_dir_all(second);
    }

    fn tempfile_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "conn-bridge-{name}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        assert!(std::fs::create_dir_all(&dir).is_ok(), "temp dir");
        dir
    }

    #[tokio::test]
    async fn tool_discovery_failures_and_changes_are_not_false_answers() {
        let (bridge, _store) = bridge(vec![stdio("a", "A", "--fail-list"), stdio("b", "B", "")]);
        let connect = bridge
            .dispatch(
                McpBridgeAction::AgentConnect {
                    project_key: "p".into(),
                    server: Some("A".into()),
                    server_id: None,
                    workspace_root: None,
                },
                &all(),
            )
            .await;
        assert_eq!(connect.error, None, "{connect:?}");
        assert_eq!(connect.result["status"], json!("partial"));
        assert!(
            connect.result["toolsError"]
                .as_str()
                .is_some_and(|e| e.contains("Could not list the tools")),
            "{connect:?}"
        );
        let call = bridge
            .dispatch(agent_call(Some("A"), "who", None), &all())
            .await;
        let error = call.error.unwrap_or_default();
        assert!(error.contains("Could not list the tools"), "{error}");
        assert!(!error.contains("has no tool"), "{error}");

        assert_eq!(
            text(
                &bridge
                    .dispatch(agent_call(Some("B"), "grow", None), &all())
                    .await
            ),
            "grown"
        );
        assert_eq!(
            text(
                &bridge
                    .dispatch(agent_call(Some("B"), "late", None), &all())
                    .await
            ),
            "late"
        );
        bridge.disconnect_all().await;
    }

    #[tokio::test]
    async fn a_call_only_grant_never_starts_a_server() {
        let marker = std::env::temp_dir().join(format!("conn-bridge-touch-{}", std::process::id()));
        let _ = std::fs::remove_file(&marker);
        let (bridge, _store) = bridge(vec![stdio(
            "a",
            "A",
            &format!("--touch {}", marker.display()),
        )]);
        let reply = bridge
            .dispatch(
                agent_call(Some("A"), "who", None),
                &caps(&[CAPABILITY_MCP_CALL]),
            )
            .await;
        assert!(
            reply
                .error
                .as_deref()
                .is_some_and(|e| e.contains(CAPABILITY_MCP_CONNECT)),
            "{reply:?}"
        );
        assert!(!marker.exists(), "the stdio server must not start");
        assert_eq!(
            bridge.dispatch(page_connect("a", None), &all()).await.error,
            None
        );
        assert!(marker.exists(), "an explicit connect starts it");
        let reply = bridge
            .dispatch(
                agent_call(Some("A"), "who", None),
                &caps(&[CAPABILITY_MCP_CALL]),
            )
            .await;
        assert_eq!(
            reply.error, None,
            "a connected server takes a call-only grant"
        );
        bridge.disconnect_all().await;
        let _ = std::fs::remove_file(marker);
    }

    #[tokio::test]
    async fn agent_actions_address_the_picker_row() {
        let (bridge, _store) = bridge(vec![stdio("a", "", "one"), stdio("b", "B", "two")]);
        // The native selection is "b" (added last); the page connected "a".
        assert_eq!(
            bridge.dispatch(page_connect("a", None), &all()).await.error,
            None
        );
        assert_eq!(
            text(&bridge.dispatch(agent_call(None, "who", None), &all()).await),
            "one"
        );

        let by_id = bridge
            .dispatch(
                McpBridgeAction::AgentCall {
                    project_key: "p".into(),
                    server: None,
                    server_id: Some("b".into()),
                    tool: "who".into(),
                    arguments: Map::new(),
                    workspace_root: None,
                    generation: None,
                },
                &all(),
            )
            .await;
        assert_eq!(text(&by_id), "two");
        assert_eq!(
            text(
                &bridge
                    .dispatch(agent_call(Some("b"), "who", None), &all())
                    .await
            ),
            "two"
        );
        // Both rows show the public command `python3`, so it names neither.
        let ambiguous = bridge
            .dispatch(agent_call(Some("python3"), "who", None), &all())
            .await;
        assert!(
            ambiguous
                .error
                .as_deref()
                .is_some_and(|e| e.contains("More than one saved MCP server matches")),
            "{ambiguous:?}"
        );
        bridge.disconnect_all().await;
    }

    #[tokio::test]
    async fn a_failed_refresh_forgets_the_old_tool_list() {
        let (bridge, _store) = bridge(vec![stdio("a", "A", "--fail-relist")]);
        assert_eq!(
            bridge.dispatch(page_connect("a", None), &all()).await.error,
            None
        );
        let refresh = bridge
            .dispatch(
                McpBridgeAction::Tools {
                    project_key: "p".into(),
                    server_id: "a".into(),
                    generation: None,
                },
                &all(),
            )
            .await;
        assert!(refresh.error.is_some(), "{refresh:?}");
        let call = bridge
            .dispatch(agent_call(Some("A"), "who", None), &all())
            .await;
        assert!(
            call.error
                .as_deref()
                .is_some_and(|e| e.contains("Could not list the tools")),
            "a call must not run on the list the failed refresh replaced: {call:?}"
        );
        bridge.disconnect_all().await;
    }

    #[tokio::test]
    async fn a_reconnect_keeps_the_folder_the_server_ran_in() {
        let (bridge, store) = bridge(vec![stdio("a", "A", "first")]);
        let first = tempfile_dir("kept");
        let root = first.canonicalize().expect("dir").display().to_string();
        assert_eq!(
            text(
                &bridge
                    .dispatch(agent_call(Some("A"), "cwd", Some(&root)), &all())
                    .await
            ),
            root
        );
        store
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .project_mut("p")
            .change("a", |draft| {
                draft.command_line = format!("python3 -u {} second", fixture());
            });
        // The page's call ends the stale session; the agent's next call reconnects.
        assert!(
            bridge
                .dispatch(page_call("a", "who"), &all())
                .await
                .error
                .is_some()
        );
        assert_eq!(
            text(
                &bridge
                    .dispatch(agent_call(Some("A"), "cwd", None), &all())
                    .await
            ),
            root
        );
        bridge.disconnect_all().await;
        let _ = std::fs::remove_dir_all(first);
    }

    #[tokio::test]
    async fn tool_errors_lose_saved_values_and_results_stay_whole() {
        // Reviewer 39787's three-character case and a long token.
        for secret in ["Z9x", "sk-live-abcdef123"] {
            tool_errors_lose(secret).await;
        }
    }

    async fn tool_errors_lose(secret: &str) {
        let mut draft = stdio("a", "A", "plain-argument");
        draft.env = vec![conn_mcp_client::servers::McpRow::new(
            "SECRET_TOKEN",
            secret,
        )];
        let (bridge, _store) = bridge(vec![draft]);
        assert_eq!(
            bridge.dispatch(page_connect("a", None), &all()).await.error,
            None,
            "{secret}"
        );
        let page = bridge.dispatch(page_call("a", "leak"), &all()).await;
        let agent = bridge
            .dispatch(agent_call(Some("A"), "leak", None), &all())
            .await;
        let rpc = bridge.dispatch(page_call("a", "rpc_leak"), &all()).await;
        let agent_rpc = bridge
            .dispatch(agent_call(Some("A"), "rpc_leak", None), &all())
            .await;
        for reply in [&page, &agent, &rpc, &agent_rpc] {
            let json = serde_json::to_string(reply).unwrap_or_default();
            assert!(!json.contains(secret), "{secret} leaked: {json}");
        }
        assert_eq!(page.result["isError"], json!(true), "{secret}");
        assert_eq!(
            page.result.get("structuredContent"),
            None,
            "structured content that quotes {secret} is dropped"
        );
        assert_eq!(page.result["content"][0]["type"], json!("text"), "{secret}");
        assert_eq!(
            page.result["content"][0]["text"],
            json!("denied for [redacted]"),
            "{secret}"
        );
        assert_eq!(agent.result["agent"]["isError"], json!(true), "{secret}");
        assert_eq!(
            rpc.error.as_deref(),
            Some("MCP error -32001: bad key [redacted]"),
            "{secret}"
        );
        // A normal result is returned as the server sent it, saved argument included.
        assert_eq!(
            text(&bridge.dispatch(page_call("a", "who"), &all()).await),
            "plain-argument",
            "{secret}"
        );
        bridge.disconnect_all().await;
    }

    fn agent_connect(server: &str) -> McpBridgeAction {
        McpBridgeAction::AgentConnect {
            project_key: "p".into(),
            server: Some(server.into()),
            server_id: None,
            workspace_root: None,
        }
    }

    #[tokio::test]
    async fn agent_connect_counts_resources_and_prompts_it_offers() {
        let (bridge, _store) = bridge(vec![
            stdio("a", "A", "--catalog"),
            stdio("b", "B", ""),
            stdio("u", "U", "--unsupported-catalog"),
        ]);
        let offered = bridge.dispatch(agent_connect("A"), &all()).await;
        assert_eq!(offered.error, None, "{offered:?}");
        assert_eq!(
            offered.result["agent"]["resourceCount"],
            json!(0),
            "an empty list is zero"
        );
        assert_eq!(offered.result["agent"]["promptCount"], json!(1));
        assert_eq!(offered.result["status"], json!("connected"));
        assert_eq!(
            offered.result["catalog"]["resources"]["status"],
            json!("ok")
        );
        // Default tools-only fixture still answers resources/list (0) and prompts/list (1),
        // matching native discovery.
        let unadvertised = bridge.dispatch(agent_connect("B"), &all()).await;
        assert_eq!(unadvertised.error, None, "{unadvertised:?}");
        assert_eq!(unadvertised.result["agent"]["resourceCount"], json!(0));
        assert_eq!(unadvertised.result["agent"]["promptCount"], json!(1));
        assert_eq!(
            unadvertised.result["catalog"]["resources"]["status"],
            json!("ok")
        );
        assert_eq!(
            unadvertised.result["catalog"]["prompts"]["status"],
            json!("ok")
        );

        // A server that does not advertise resources/prompts AND rejects those lists is
        // reported as unsupported with zero counts.
        let unsupported = bridge.dispatch(agent_connect("U"), &all()).await;
        assert_eq!(unsupported.error, None, "{unsupported:?}");
        assert_eq!(unsupported.result["status"], json!("connected"));
        assert_eq!(unsupported.result["agent"]["resourceCount"], json!(0));
        assert_eq!(unsupported.result["agent"]["promptCount"], json!(0));
        assert_eq!(
            unsupported.result["catalog"]["resources"]["status"],
            json!("unsupported")
        );
        assert_eq!(
            unsupported.result["catalog"]["prompts"]["status"],
            json!("unsupported")
        );
        bridge.disconnect_all().await;
    }

    #[tokio::test]
    async fn a_connect_with_failed_discovery_is_a_typed_partial() {
        let (bridge, _store) = bridge(vec![
            stdio("t", "T", "--catalog --fail-list"),
            stdio("p", "P", "--catalog --fail-prompts"),
        ]);
        // No tool list: successful initialization delivers the typed partial result without
        // a top-level error so legacy callers do not discard `result`.
        let tools = bridge.dispatch(agent_connect("T"), &all()).await;
        assert_eq!(tools.error, None, "{tools:?}");
        assert_eq!(tools.result["status"], json!("partial"));
        assert!(
            tools.result["toolsError"]
                .as_str()
                .is_some_and(|e| e.contains("Could not list the tools")),
            "{tools:?}"
        );
        assert_eq!(tools.result["catalog"]["tools"]["status"], json!("error"));
        assert_eq!(
            tools.result["catalog"]["resources"],
            json!({"status": "ok", "count": 0})
        );
        assert_eq!(
            tools.result["catalog"]["prompts"],
            json!({"status": "ok", "count": 1})
        );
        assert_eq!(tools.result["agent"]["promptCount"], json!(1));
        assert!(tools.generation.is_some(), "the connection is up");
        let page = bridge.dispatch(page_connect("t", None), &all()).await;
        assert_eq!(
            page.error, None,
            "the page's connect answers with its catalog"
        );
        assert_eq!(page.result["status"], json!("partial"));
        assert!(page.result["toolsError"].is_string(), "{page:?}");

        // A failed prompt list leaves tools and resources whole.
        let prompts = bridge.dispatch(agent_connect("P"), &all()).await;
        assert_eq!(prompts.error, None, "{prompts:?}");
        assert_eq!(prompts.result["status"], json!("partial"));
        assert_eq!(
            prompts.result["catalog"]["prompts"]["status"],
            json!("error")
        );
        assert_eq!(prompts.result["catalog"]["tools"]["status"], json!("ok"));
        assert_eq!(prompts.result["agent"]["promptCount"], json!(0));
        assert!(
            !prompts.result["agent"]["tools"]
                .as_array()
                .is_none_or(Vec::is_empty)
        );
        bridge.disconnect_all().await;
    }

    #[tokio::test]
    async fn the_catalog_lists_load_concurrently_on_one_connection() {
        // The fixture answers the three lists only once all three are in flight.
        let (bridge, _store) = bridge(vec![stdio("h", "H", "--catalog --hold-lists")]);
        let connected = tokio::time::timeout(
            std::time::Duration::from_secs(20),
            bridge.dispatch(agent_connect("H"), &all()),
        )
        .await
        .unwrap_or_else(|_| panic!("the lists were asked one after another"));
        assert_eq!(connected.error, None, "{connected:?}");
        assert_eq!(connected.result["catalog"]["prompts"]["count"], json!(1));
        bridge.disconnect_all().await;
    }

    fn alive(dir: &std::path::Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .map(|entry| entry.file_name().to_string_lossy().into_owned())
                    .filter(|pid| pid.parse::<i32>().is_ok_and(super::process_alive))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Up to five seconds for stopped servers to exit.
    async fn settle(dir: &std::path::Path, expected: usize) -> Vec<String> {
        for _ in 0..50 {
            let live = alive(dir);
            if live.len() <= expected {
                return live;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        alive(dir)
    }

    #[tokio::test]
    async fn overlapping_connects_and_a_disconnect_leave_no_orphan() {
        let pids = tempfile_dir("owners");
        let extra = format!("--slow-init 0.3 --pid-dir {}", pids.display());
        let (bridge, _store) = bridge(vec![stdio("a", "A", &extra)]);
        let caps = all();

        // Two connects at once: the newer owns the server, the older ends its own session.
        let (first, second) = tokio::join!(
            bridge.dispatch(page_connect("a", None), &caps),
            bridge.dispatch(page_connect("a", None), &caps),
        );
        let replies = [&first, &second];
        let owners = replies.iter().filter(|reply| reply.error.is_none()).count();
        assert_eq!(owners, 1, "{first:?} {second:?}");
        let loser = replies.iter().find(|reply| reply.error.is_some()).copied();
        assert!(
            loser
                .and_then(|r| r.error.as_deref())
                .is_some_and(|e| e.contains("replaced this")),
            "{first:?} {second:?}"
        );
        let winner = replies.iter().find(|reply| reply.error.is_none()).copied();
        let listed = bridge
            .dispatch(
                McpBridgeAction::Servers {
                    project_key: "p".into(),
                },
                &caps,
            )
            .await;
        assert_eq!(
            listed.result["servers"][0]["generation"],
            json!(winner.and_then(|r| r.generation))
        );
        assert_eq!(settle(&pids, 1).await.len(), 1, "one server process stays");

        // A disconnect while a connect is still starting: the connect does not come back.
        let (late, _) = tokio::join!(
            bridge.dispatch(page_connect("a", None), &caps),
            bridge.dispatch(
                McpBridgeAction::Disconnect {
                    project_key: "p".into(),
                    server_id: "a".into(),
                },
                &caps,
            ),
        );
        assert!(
            late.error
                .as_deref()
                .is_some_and(|e| e.contains("replaced this")),
            "{late:?}"
        );
        let listed = bridge
            .dispatch(
                McpBridgeAction::Servers {
                    project_key: "p".into(),
                },
                &caps,
            )
            .await;
        assert_eq!(listed.result["servers"][0]["connected"], json!(false));
        assert_eq!(
            settle(&pids, 0).await,
            Vec::<String>::new(),
            "no server outlives it"
        );
        bridge.disconnect_all().await;
        let _ = std::fs::remove_dir_all(pids);
    }

    const SSE_SESSION: &str = "priv-sse-session-7731";

    /// The SSE fixture, killed when dropped.
    struct SseServer {
        child: std::process::Child,
        port: u16,
    }

    impl SseServer {
        fn start() -> Self {
            use std::io::BufRead as _;
            let script = format!(
                "{}/tests/fixtures/sse_mcp_server.py",
                env!("CARGO_MANIFEST_DIR")
            );
            let mut child = std::process::Command::new("python3")
                .args(["-u", &script])
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap_or_else(|error| panic!("python3: {error}"));
            let mut line = String::new();
            let stdout = child.stdout.take().unwrap_or_else(|| panic!("stdout"));
            let _ = std::io::BufReader::new(stdout).read_line(&mut line);
            let port = line
                .trim()
                .parse()
                .unwrap_or_else(|_| panic!("port: {line}"));
            Self { child, port }
        }

        fn draft(&self, id: &str, path: &str) -> McpServerDraft {
            McpServerDraft {
                id: id.into(),
                name: id.to_uppercase(),
                transport: McpTransport::Sse,
                url: format!("http://127.0.0.1:{}{path}", self.port),
                ..McpServerDraft::default()
            }
        }
    }

    impl Drop for SseServer {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    fn assert_private(reply: &McpBridgeReply, step: &str) {
        let json = serde_json::to_string(reply).unwrap_or_default();
        assert!(
            !json.contains(SSE_SESSION),
            "{step} leaked the SSE session: {json}"
        );
    }

    #[tokio::test]
    async fn sse_endpoint_sessions_stay_out_of_diagnostics() {
        let failing = SseServer::start();
        let working = SseServer::start();
        let (bridge, _store) = bridge(vec![
            failing.draft("f", "/sse-fail-list"),
            working.draft("w", "/sse"),
        ]);

        // Connect-time discovery fails on the negotiated endpoint.
        let page = bridge.dispatch(page_connect("f", None), &all()).await;
        assert_private(&page, "page connect");
        assert!(page.result["toolsError"].is_string(), "{page:?}");
        let agent = bridge.dispatch(agent_connect("F"), &all()).await;
        assert_private(&agent, "agent connect");
        assert_eq!(agent.error, None, "{agent:?}");
        assert_eq!(agent.result["status"], json!("partial"));
        assert!(agent.result["toolsError"].is_string(), "{agent:?}");

        // A working session whose later requests fail on the endpoint.
        assert_eq!(
            bridge.dispatch(page_connect("w", None), &all()).await.error,
            None
        );
        let agent_call = bridge
            .dispatch(agent_call(Some("W"), "who", None), &all())
            .await;
        assert_private(&agent_call, "agent call");
        assert!(agent_call.error.is_some(), "{agent_call:?}");
        let call = bridge.dispatch(page_call("w", "who"), &all()).await;
        assert_private(&call, "page call");
        assert!(call.error.is_some(), "{call:?}");
        let refresh = bridge
            .dispatch(
                McpBridgeAction::Tools {
                    project_key: "p".into(),
                    server_id: "w".into(),
                    generation: None,
                },
                &all(),
            )
            .await;
        assert_private(&refresh, "refresh");
        assert!(refresh.error.is_some(), "{refresh:?}");
        bridge.disconnect_all().await;
    }

    #[tokio::test]
    async fn a_page_call_for_a_replaced_session_runs_nowhere() {
        let (bridge, _store) = bridge(vec![stdio("a", "A", "")]);
        let first = tempfile_dir("generation-a");
        let second = tempfile_dir("generation-b");
        let dir = |path: &std::path::Path| {
            path.canonicalize()
                .map(|path| path.display().to_string())
                .unwrap_or_default()
        };
        let (first_root, second_root) = (dir(&first), dir(&second));

        // The page connects in the first folder and keeps that generation.
        let connected = bridge
            .dispatch(page_connect("a", Some(&first_root)), &all())
            .await;
        assert_eq!(connected.error, None, "{connected:?}");
        let seen = connected.generation.unwrap_or_default();
        assert_eq!(connected.result["generation"], json!(seen));
        let listed = bridge
            .dispatch(
                McpBridgeAction::Servers {
                    project_key: "p".into(),
                },
                &all(),
            )
            .await;
        assert_eq!(listed.result["servers"][0]["generation"], json!(seen));

        // An agent call in another folder replaces that session.
        let agent = bridge
            .dispatch(agent_call(Some("A"), "cwd", Some(&second_root)), &all())
            .await;
        assert_eq!(text(&agent), second_root, "the agent's own folder");
        let replacement = agent.generation.unwrap_or_default();
        assert_ne!(replacement, seen, "a replacement is a new generation");

        // The page's call, bound to what it validated, is refused, not run in the new folder.
        let stale = bridge
            .dispatch(
                McpBridgeAction::Call {
                    project_key: "p".into(),
                    server_id: "a".into(),
                    tool: "cwd".into(),
                    arguments: Map::new(),
                    generation: Some(seen),
                },
                &all(),
            )
            .await;
        assert!(
            stale
                .error
                .as_deref()
                .is_some_and(|e| e.contains("was replaced or closed. Nothing ran")),
            "{stale:?}"
        );
        assert_eq!(
            stale.result,
            serde_json::Value::Null,
            "no result: nothing ran"
        );
        for action in [
            McpBridgeAction::Tools {
                project_key: "p".into(),
                server_id: "a".into(),
                generation: Some(seen),
            },
            McpBridgeAction::AgentCall {
                project_key: "p".into(),
                server: Some("A".into()),
                server_id: None,
                tool: "cwd".into(),
                arguments: Map::new(),
                workspace_root: None,
                generation: Some(seen),
            },
        ] {
            let refused = bridge.dispatch(action, &all()).await;
            assert!(
                refused
                    .error
                    .as_deref()
                    .is_some_and(|e| e.contains("Nothing ran")),
                "{refused:?}"
            );
        }

        // The current generation, and a legacy call without one, run on the current session.
        let bound = bridge
            .dispatch(
                McpBridgeAction::Call {
                    project_key: "p".into(),
                    server_id: "a".into(),
                    tool: "cwd".into(),
                    arguments: Map::new(),
                    generation: Some(replacement),
                },
                &all(),
            )
            .await;
        assert_eq!(text(&bound), second_root);
        assert_eq!(bound.generation, Some(replacement));
        let legacy = bridge.dispatch(page_call("a", "cwd"), &all()).await;
        assert_eq!(
            text(&legacy),
            second_root,
            "legacy callers take the current session"
        );
        bridge.disconnect_all().await;
        let _ = std::fs::remove_dir_all(first);
        let _ = std::fs::remove_dir_all(second);
    }

    #[tokio::test]
    async fn general_threads_use_the_native_default_scope() {
        // 4590: a thread without a project uses the app-wide `default` servers, as the
        // native panel does; a project keeps its own, under the same server id.
        let (bridge, store) = bridge(vec![stdio("a", "A", "project")]);
        store
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .project_mut(conn_mcp_client::bridge::DEFAULT_PROJECT_KEY)
            .add(stdio("a", "A", "general"));
        let scoped = |key: &str, generation: Option<u64>| McpBridgeAction::Call {
            project_key: key.into(),
            server_id: "a".into(),
            tool: "who".into(),
            arguments: Map::new(),
            generation,
        };
        let connect = |key: &str| McpBridgeAction::Connect {
            project_key: key.into(),
            server_id: "a".into(),
            workspace_root: None,
        };

        // General: no projectKey at all, or a blank one.
        let listed: McpBridgeAction =
            serde_json::from_value(json!({"action": "servers"})).unwrap_or_else(|e| panic!("{e}"));
        let listed = bridge.dispatch(listed, &all()).await;
        assert_eq!(listed.result["servers"][0]["id"], json!("a"), "{listed:?}");
        let general = bridge.dispatch(connect(""), &all()).await;
        assert_eq!(general.error, None, "{general:?}");
        let general_generation = general.generation;
        assert_eq!(
            text(&bridge.dispatch(scoped(" ", None), &all()).await),
            "general"
        );
        let agent = bridge
            .dispatch(
                McpBridgeAction::AgentCall {
                    project_key: String::new(),
                    server: None,
                    server_id: None,
                    tool: "who".into(),
                    arguments: Map::new(),
                    workspace_root: None,
                    generation: None,
                },
                &all(),
            )
            .await;
        assert_eq!(text(&agent), "general", "the agent's General call");

        // The project: its own server and session, under the same id.
        let project = bridge.dispatch(connect("p"), &all()).await;
        assert_eq!(project.error, None, "{project:?}");
        assert_ne!(project.generation, general_generation);
        assert_eq!(
            text(&bridge.dispatch(scoped("p", None), &all()).await),
            "project"
        );

        // A General generation never runs in the project, and the project's connect left
        // General's session alone.
        let crossed = bridge
            .dispatch(scoped("p", general_generation), &all())
            .await;
        assert!(
            crossed
                .error
                .as_deref()
                .is_some_and(|e| e.contains("Nothing ran")),
            "{crossed:?}"
        );
        let back = bridge
            .dispatch(scoped("", general_generation), &all())
            .await;
        assert_eq!(text(&back), "general");
        assert_eq!(back.generation, general_generation);
        bridge.disconnect_all().await;
    }

    #[tokio::test]
    async fn server_self_descriptions_are_redacted() {
        let mut draft = stdio("a", "A", "");
        draft.env = vec![conn_mcp_client::servers::McpRow::new(
            "SECRET_TOKEN",
            "sk-desc-998877",
        )];
        let (bridge, _store) = bridge(vec![draft]);
        for reply in [
            bridge.dispatch(page_connect("a", None), &all()).await,
            bridge.dispatch(agent_connect("A"), &all()).await,
        ] {
            assert_eq!(reply.error, None, "{reply:?}");
            let json = serde_json::to_string(&reply).unwrap_or_default();
            assert!(!json.contains("sk-desc-998877"), "{json}");
        }
        let page = bridge.dispatch(page_connect("a", None), &all()).await;
        assert_eq!(
            page.result["info"]["name"],
            json!("bridge-fixture"),
            "benign text stays"
        );
        assert_eq!(
            page.result["info"]["instructions"],
            json!("token [redacted]")
        );
        bridge.disconnect_all().await;
    }

    #[tokio::test]
    async fn disconnect_during_catalog_and_whole_bridge_teardown_never_succeed() {
        let pids = tempfile_dir("teardown");
        let extra_catalog = format!("--catalog --slow-prompts 0.4 --pid-dir {}", pids.display());
        let extra_init = format!("--slow-init 0.3 --pid-dir {}", pids.display());
        let (bridge, _store) = bridge(vec![
            stdio("c", "C", &extra_catalog),
            stdio("i", "I", &extra_init),
        ]);
        let caps = all();

        // Disconnect during catalog discovery (after initialize completes) must not return
        // a successful partial connect reply.
        let (during_catalog, _) =
            tokio::join!(bridge.dispatch(page_connect("c", None), &caps), async {
                tokio::time::sleep(std::time::Duration::from_millis(120)).await;
                bridge
                    .dispatch(
                        McpBridgeAction::Disconnect {
                            project_key: "p".into(),
                            server_id: "c".into(),
                        },
                        &caps,
                    )
                    .await
            });
        assert!(
            during_catalog
                .error
                .as_deref()
                .is_some_and(|e| e.contains("replaced this")),
            "{during_catalog:?}"
        );
        assert_eq!(settle(&pids, 0).await, Vec::<String>::new());

        // Whole-bridge teardown during initialization must revoke the connect and leave no
        // live session.
        let (during_teardown, ()) =
            tokio::join!(bridge.dispatch(page_connect("i", None), &caps), async {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                bridge.disconnect_all().await;
            });
        assert!(
            during_teardown
                .error
                .as_deref()
                .is_some_and(|e| e.contains("replaced this")),
            "{during_teardown:?}"
        );
        assert_eq!(settle(&pids, 0).await, Vec::<String>::new());
        let _ = std::fs::remove_dir_all(pids);
    }

    #[tokio::test]
    async fn cold_agent_call_does_not_wait_for_slow_prompts() {
        let (bridge, _store) = bridge(vec![stdio("s", "S", "--catalog --slow-prompts 36")]);
        let reply = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            bridge.dispatch(agent_call(Some("S"), "who", None), &all()),
        )
        .await
        .unwrap_or_else(|_| panic!("cold agent call waited for slow prompts/list"));
        assert_eq!(reply.error, None, "{reply:?}");
        assert!(text(&reply).contains("--slow-prompts 36"), "{reply:?}");
        bridge.disconnect_all().await;
    }

    #[tokio::test]
    async fn unadvertised_catalog_errors_and_exited_peers_are_never_connected() {
        let (bridge, _store) = bridge(vec![
            stdio("f", "F", "--fail-prompts"),
            stdio("x", "X", "--exit-prompts"),
        ]);
        // Unadvertised prompts/list returning -32603 is a typed partial error, not unsupported.
        for reply in [
            bridge.dispatch(page_connect("f", None), &all()).await,
            bridge.dispatch(agent_connect("F"), &all()).await,
        ] {
            assert_eq!(reply.error, None, "{reply:?}");
            assert_eq!(reply.result["status"], json!("partial"), "{reply:?}");
            assert_eq!(
                reply.result["catalog"]["prompts"]["status"],
                json!("error"),
                "{reply:?}"
            );
        }

        // A peer that exits during prompts/list must fail connect and agree with picker liveness.
        for reply in [
            bridge.dispatch(page_connect("x", None), &all()).await,
            bridge.dispatch(agent_connect("X"), &all()).await,
        ] {
            assert!(
                reply
                    .error
                    .as_deref()
                    .is_some_and(|e| e.contains("disconnected during connect")),
                "{reply:?}"
            );
        }
        let listed = bridge
            .dispatch(
                McpBridgeAction::Servers {
                    project_key: "p".into(),
                },
                &all(),
            )
            .await;
        assert_eq!(listed.result["servers"][1]["connected"], json!(false));
        bridge.disconnect_all().await;
    }

    #[tokio::test]
    async fn cancelling_sse_before_endpoint_closes_the_reader_stream() {
        use tokio::io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("loopback fixture");
        let port = listener.local_addr().expect("address").port();
        let (opened, ready) = tokio::sync::oneshot::channel();
        let server = async {
            let (stream, _) = listener.accept().await.expect("SSE connection");
            let mut reader = BufReader::new(stream);
            let mut line = String::new();
            while !line.ends_with("\r\n\r\n") {
                assert!(reader.read_line(&mut line).await.expect("request headers") > 0);
            }
            reader
                .get_mut()
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n")
                .await
                .expect("SSE headers");
            opened.send(()).expect("waiting client");
            let mut byte = [0];
            let eof = reader.read(&mut byte).await;
            assert!(
                matches!(eof, Ok(0))
                    || eof.is_err_and(|e| e.kind() == std::io::ErrorKind::ConnectionReset),
                "cancel must close the reader socket"
            );
        };

        let draft = McpServerDraft {
            id: "sse-cancel".into(),
            name: "SseCancel".into(),
            transport: McpTransport::Sse,
            url: format!("http://127.0.0.1:{port}/sse"),
            ..McpServerDraft::default()
        };
        let (bridge, _store) = bridge(vec![draft]);
        let caps = all();

        bridge.set_config_context("local:A", Some("p"), None);
        bridge.set_config_visible(true);
        let cancel = async {
            ready
                .await
                .expect("fixture opened SSE GET without an endpoint");
            let list = bridge
                .dispatch(
                    McpBridgeAction::Servers {
                        project_key: "p".into(),
                    },
                    &caps,
                )
                .await;
            let pending = list.result["servers"][0]["logGeneration"]
                .as_u64()
                .expect("opening generation");
            assert!(list.result["servers"][0]["generation"].is_null());
            let cancelled = bridge
                .dispatch(
                    McpBridgeAction::Disconnect {
                        project_key: "p".into(),
                        server_id: "sse-cancel".into(),
                    },
                    &caps,
                )
                .await;
            assert!(cancelled.error.is_none());
            pending
        };
        let exercise = async {
            tokio::join!(
                bridge.dispatch(page_connect("sse-cancel", None), &caps),
                cancel,
                server
            )
        };
        let (connect_reply, generation, ()) =
            tokio::time::timeout(std::time::Duration::from_secs(5), Box::pin(exercise))
                .await
                .expect("cancel releases the pending SSE connection");
        assert!(
            connect_reply
                .error
                .as_deref()
                .is_some_and(|e| e.contains("replaced this"))
        );
        let list = bridge
            .dispatch(
                McpBridgeAction::Servers {
                    project_key: "p".into(),
                },
                &caps,
            )
            .await;
        assert_eq!(list.result["servers"][0]["connected"], false);
        assert_eq!(list.result["servers"][0]["logGeneration"], generation);
        bridge.disconnect_all().await;
    }

    #[tokio::test]
    async fn remote_thread_resolves_existing_servers_after_local_assignment() {
        let dir = tempfile_dir("remote-legacy-assignment");
        let path = dir.join("mcp.json");
        let raw = "project:2841f20a820e72ff";
        let env = "19d47977-2bb3-4e67-acf4-53db77c16ec4";
        let scoped = format!("{env}:{raw}");
        let mut saved = McpServerStore::default();
        saved
            .project_mut(raw)
            .add(stdio("saved-id", "Existing server", "existing"));
        saved.write_to_file(&path).unwrap();
        let (sessions, _events) = super::sessions();
        let bridge = McpBridge::new(sessions, Arc::new(McpServerStore::default))
            .with_config_file(path.clone());
        bridge.set_config_context(&format!("{env}:thread-1"), Some(&scoped), None);
        let probe = || McpBridgeAction::AgentConnect {
            project_key: scoped.clone(),
            server: Some("__probe_list_servers__".into()),
            server_id: None,
            workspace_root: None,
        };
        let before = bridge.dispatch(probe(), &all()).await.error.unwrap();
        assert!(before.contains("assign"), "{before}");
        assert_eq!(
            saved
                .agent_call_server(&scoped, Some("Existing server"))
                .unwrap_err(),
            before
        );
        assert!(!before.contains("Existing server"));
        let assign = |confirm: bool| {
            serde_json::from_value(json!({
                "action": "assignLegacyServers", "ownerKey": format!("{env}:thread-1"),
                "projectKey": scoped, "confirm": confirm
            }))
            .unwrap()
        };
        let caps = caps(&["mcp.configure"]);
        assert!(bridge.dispatch(assign(true), &caps).await.error.is_some());
        assert_eq!(
            bridge.dispatch(assign(false), &caps).await.result["count"],
            1
        );
        assert!(
            McpServerStore::load_from_file(&path)
                .unwrap()
                .project(raw)
                .is_some()
        );
        assert_eq!(
            bridge.dispatch(assign(true), &caps).await.result["assigned"],
            true
        );
        let after = bridge.dispatch(probe(), &all()).await.error.unwrap();
        assert!(after.contains("Existing server (saved-id)"), "{after}");
        let other = format!("other:{raw}");
        bridge.set_config_context("other:thread-2", Some(&other), None);
        let reply = bridge
            .dispatch(McpBridgeAction::Servers { project_key: other }, &all())
            .await;
        assert_eq!(reply.result["servers"], json!([]));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn upgrade_recovers_default_servers_only_after_explicit_scoped_assignment() {
        let mut access = all();
        access.insert("mcp.configure".into());
        for env in ["local", "linked"] {
            let dir = tempfile_dir(&format!("upgrade-default-{env}"));
            let path = dir.join("mcp.json");
            let raw = "project:scratch";
            let scoped = format!("{env}:{raw}");
            let owner = format!("{env}:general-thread");
            let mut saved = McpServerStore::default();
            let mut server = stdio("old-id", "Before upgrade", "old-command");
            server.env.push(conn_mcp_client::servers::McpRow::new(
                "TOKEN",
                "private-value",
            ));
            saved.project_mut("default").add(server);
            let original = saved.project("default").unwrap().clone();
            saved.write_to_file(&path).unwrap();
            let original_bytes = std::fs::read(&path).unwrap();
            let (sessions, _events) = super::sessions();
            let bridge = McpBridge::new(sessions, Arc::new(McpServerStore::default))
                .with_config_file(path.clone());
            bridge.set_config_context(&owner, Some(&scoped), None);
            let assign = |source: &str, confirm: bool| {
                serde_json::from_value(json!({
                    "action": "assignLegacyServers", "ownerKey": owner,
                    "projectKey": scoped, "source": source, "confirm": confirm
                }))
                .unwrap()
            };
            let list = || McpBridgeAction::Servers {
                project_key: scoped.clone(),
            };
            assert_eq!(
                bridge.dispatch(list(), &access).await.result["servers"],
                json!([])
            );
            assert!(
                bridge
                    .dispatch(assign("default", true), &access)
                    .await
                    .error
                    .is_some()
            );
            assert_eq!(
                bridge
                    .dispatch(assign("project", false), &access)
                    .await
                    .result["count"],
                0
            );
            let preview = bridge.dispatch(assign("default", false), &access).await;
            assert_eq!(preview.error, None);
            assert_eq!(
                preview.result,
                json!({
                    "count": 1, "environment": env, "project": raw,
                    "source": "default", "assigned": false
                })
            );
            let hint = saved.agent_call_server(&scoped, None).unwrap_err();
            assert!(hint.contains("source=default"), "{hint}");
            assert!(!hint.contains("Before upgrade") && !hint.contains("private-value"));
            assert_eq!(
                std::fs::read(&path).unwrap(),
                original_bytes,
                "preview must not migrate"
            );
            assert_eq!(
                bridge.dispatch(list(), &access).await.result["servers"],
                json!([])
            );
            assert!(
                bridge
                    .dispatch(assign("project", true), &access)
                    .await
                    .error
                    .is_some(),
                "source must match preview"
            );
            assert_eq!(
                bridge
                    .dispatch(assign("default", false), &access)
                    .await
                    .result["count"],
                1
            );
            assert_eq!(
                bridge
                    .dispatch(assign("default", true), &access)
                    .await
                    .result["assigned"],
                true
            );
            let after = McpServerStore::load_from_file(&path).unwrap();
            assert!(after.project("default").is_none());
            assert_eq!(
                after.project(&scoped),
                Some(&original),
                "IDs, selection and secrets survive"
            );
            assert_eq!(
                bridge.dispatch(list(), &access).await.result["servers"][0]["id"],
                "old-id"
            );
            assert_eq!(
                after
                    .agent_call_server(&scoped, Some("Before upgrade"))
                    .unwrap()
                    .id,
                "old-id"
            );

            // A fresh bridge sees the persisted move, but another environment cannot inherit it.
            let (sessions, _events) = super::sessions();
            let restarted = McpBridge::new(sessions, Arc::new(McpServerStore::default))
                .with_config_file(path.clone());
            restarted.set_config_context(&owner, Some(&scoped), None);
            assert_eq!(
                restarted.dispatch(list(), &access).await.result["servers"][0]["id"],
                "old-id"
            );
            let other = format!("other:{raw}");
            restarted.set_config_context("other:thread", Some(&other), None);
            assert_eq!(
                restarted
                    .dispatch(
                        McpBridgeAction::Servers {
                            project_key: other.clone()
                        },
                        &access
                    )
                    .await
                    .result["servers"],
                json!([])
            );
            let other_assign = serde_json::from_value(json!({
                "action": "assignLegacyServers", "ownerKey": "other:thread",
                "projectKey": other, "source": "default"
            }))
            .unwrap();
            assert_eq!(
                restarted.dispatch(other_assign, &access).await.result["count"],
                0
            );
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[tokio::test]
    async fn default_assignment_rechecks_environment_ownership_and_destination() {
        let mut access = all();
        access.insert("mcp.configure".into());
        let dir = tempfile_dir("default-assignment-guards");
        let path = dir.join("mcp.json");
        let mut saved = McpServerStore::default();
        saved
            .project_mut("default")
            .add(stdio("old-id", "Old server", "old"));
        saved.project_mut("default").owner_environment = Some("local".into());
        saved
            .project_mut("scratch")
            .add(stdio("raw-id", "Project server", "raw"));
        saved.write_to_file(&path).unwrap();
        let (sessions, _events) = super::sessions();
        let bridge = McpBridge::new(sessions, Arc::new(McpServerStore::default))
            .with_config_file(path.clone());
        let assign = |env: &str, confirm: bool| {
            serde_json::from_value(json!({
                "action": "assignLegacyServers", "ownerKey": format!("{env}:thread"),
                "projectKey": format!("{env}:scratch"), "source": "default", "confirm": confirm
            }))
            .unwrap()
        };
        bridge.set_config_context("local:thread", Some("local:scratch"), None);
        let project_preview = serde_json::from_value(json!({
            "action": "assignLegacyServers", "ownerKey": "local:thread",
            "projectKey": "local:scratch", "source": "project"
        }))
        .unwrap();
        assert_eq!(
            bridge.dispatch(project_preview, &access).await.result["count"],
            1
        );
        let before = std::fs::read(&path).unwrap();
        assert!(
            bridge
                .dispatch(assign("local", true), &access)
                .await
                .error
                .unwrap()
                .contains("same assignment source")
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            before,
            "project preview cannot authorize default recovery"
        );
        bridge.set_config_context("linked:thread", Some("linked:scratch"), None);
        assert_eq!(
            bridge
                .dispatch(assign("linked", false), &access)
                .await
                .result["count"],
            0
        );
        assert!(
            bridge
                .dispatch(assign("linked", true), &access)
                .await
                .error
                .is_some()
        );
        assert!(
            saved
                .legacy_assignment_hint("linked:other-scratch")
                .is_none()
        );
        assert!(
            bridge
                .dispatch(assign("local", false), &access)
                .await
                .error
                .is_some(),
            "cannot forge owner"
        );
        bridge.set_config_context("local:thread", Some("local:scratch"), None);
        assert_eq!(
            bridge
                .dispatch(assign("local", false), &access)
                .await
                .result["count"],
            1
        );
        bridge.set_config_context("linked:thread", Some("linked:scratch"), None);
        bridge.set_config_context("local:thread", Some("local:scratch"), None);
        assert!(
            bridge
                .dispatch(assign("local", true), &access)
                .await
                .error
                .is_some(),
            "rebinding revokes preview"
        );
        assert_eq!(
            bridge
                .dispatch(assign("local", false), &access)
                .await
                .result["count"],
            1
        );
        // Another writer assigns ownership after preview; the atomic move must refuse it.
        saved.project_mut("default").owner_environment = Some("linked".into());
        saved.write_to_file(&path).unwrap();
        let before = std::fs::read(&path).unwrap();
        let reply = bridge.dispatch(assign("local", true), &access).await;
        assert!(reply.error.unwrap().contains("different environment"));
        assert_eq!(std::fs::read(&path).unwrap(), before);
        saved.project_mut("default").owner_environment = Some("local".into());
        saved.write_to_file(&path).unwrap();
        assert_eq!(
            bridge
                .dispatch(assign("local", false), &access)
                .await
                .result["count"],
            1
        );
        saved
            .project_mut("local:scratch")
            .add(stdio("new-id", "New server", "new"));
        saved.write_to_file(&path).unwrap();
        let before = std::fs::read(&path).unwrap();
        assert!(
            bridge
                .dispatch(assign("local", true), &access)
                .await
                .error
                .unwrap()
                .contains("already has")
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            before,
            "never overwrite destination"
        );
        assert_eq!(
            bridge
                .dispatch(assign("local", false), &access)
                .await
                .result["count"],
            0
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn malformed_store_file_fails_without_tearing_down_live_session() {
        let dir = tempfile_dir("malformed-store");
        let path = dir.join("mcp.json");
        let mut store = McpServerStore::default();
        store.project_mut("p").add(stdio("a", "A", "first"));
        store.write_to_file(&path).expect("save store");
        let valid_json = std::fs::read_to_string(&path).expect("read valid store");

        let (sessions, _events) = McpSessions::new();
        let read_path = path.clone();
        let bridge = McpBridge::new(
            sessions,
            Arc::new(move || McpServerStore::load_from_file(&read_path).unwrap_or_default()),
        )
        .with_config_file(path.clone());

        assert!(
            bridge
                .dispatch(page_connect("a", None), &all())
                .await
                .error
                .is_some()
        );
        bridge.set_config_context("local:thread", Some("other"), None);
        assert!(
            bridge
                .dispatch(page_connect("a", None), &all())
                .await
                .error
                .is_some()
        );
        bridge.set_config_context("local:thread", Some("p"), None);
        let connected = bridge
            .dispatch(
                page_connect("a", Some("/missing/guest-supplied-path")),
                &all(),
            )
            .await;
        assert_eq!(connected.error, None, "{connected:?}");
        let generation = connected.generation.expect("generation");

        // Corrupt the settings file: picker and refresh must fail, and the live session must stay.
        std::fs::write(&path, "{not valid json").expect("corrupt store");
        let servers = bridge
            .dispatch(
                McpBridgeAction::Servers {
                    project_key: "p".into(),
                },
                &all(),
            )
            .await;
        assert!(
            servers.error.is_some(),
            "malformed store must error: {servers:?}"
        );
        let tools = bridge
            .dispatch(
                McpBridgeAction::Tools {
                    project_key: "p".into(),
                    server_id: "a".into(),
                    generation: Some(generation),
                },
                &all(),
            )
            .await;
        assert!(
            tools.error.is_some(),
            "malformed store must error: {tools:?}"
        );

        // Once the file is valid again, the same live generation still answers.
        std::fs::write(&path, valid_json).expect("restore store");
        let called = bridge
            .dispatch(
                McpBridgeAction::Call {
                    project_key: "p".into(),
                    server_id: "a".into(),
                    tool: "who".into(),
                    arguments: Map::new(),
                    generation: Some(generation),
                },
                &all(),
            )
            .await;
        assert_eq!(called.error, None, "{called:?}");
        assert_eq!(text(&called), "first");
        bridge.disconnect_all().await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn page_call_is_refused_after_failed_tools_refresh() {
        let (bridge, _store) = bridge(vec![stdio("a", "A", "--fail-relist")]);
        let connected = bridge.dispatch(page_connect("a", None), &all()).await;
        assert_eq!(connected.error, None, "{connected:?}");
        let generation = connected.generation.expect("generation");

        // Trigger a failed tools refresh, which forgets the previous tool list.
        let refreshed = bridge
            .dispatch(
                McpBridgeAction::Tools {
                    project_key: "p".into(),
                    server_id: "a".into(),
                    generation: Some(generation),
                },
                &all(),
            )
            .await;
        assert!(
            refreshed.error.is_some(),
            "refresh should fail: {refreshed:?}"
        );

        // Page Call on the same generation must be refused without running the tool.
        let called = bridge
            .dispatch(
                McpBridgeAction::Call {
                    project_key: "p".into(),
                    server_id: "a".into(),
                    tool: "who".into(),
                    arguments: Map::new(),
                    generation: Some(generation),
                },
                &all(),
            )
            .await;
        assert!(
            called
                .error
                .as_deref()
                .is_some_and(|e| e.contains("Refresh tools before calling")),
            "expected discovery gate error, got: {called:?}"
        );
        assert_eq!(called.result, serde_json::Value::Null);
        bridge.disconnect_all().await;
    }
}
