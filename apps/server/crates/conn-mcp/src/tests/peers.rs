//! Linked environments as `/mcp` serves them, on a stand-in for the server's peer links: what a
//! forwarded call carries, the link tools, and the fence for a peer link's own work.

use std::sync::Mutex;

use conn_engine::BoxFuture;

use super::*;
use crate::{LinkInfo, PeerCall, PeerFailure, PeerSender, Peers};

#[derive(Default)]
struct StandIn {
    enabled: bool,
    calls: Mutex<Vec<PeerCall>>,
    read: Mutex<Option<Value>>,
    /// Waits on run `first` end at `release`, and report run `second` as the thread's answer.
    overlap: bool,
    /// Every call answers `thread_not_found`; from the second call on, only after `release`.
    gone: bool,
    /// With `gone`, the first call waits at the barrier too.
    hold_first: bool,
    /// A server from before `delegate_task_launch`: it has no such tool.
    no_delegate_launch: bool,
    gone_calls: std::sync::atomic::AtomicUsize,
    /// Notified when a call reaches the barrier.
    waiting: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

impl Peers for StandIn {
    fn enabled(&self) -> bool {
        self.enabled
    }

    fn list(&self) -> BoxFuture<'_, Result<Vec<Value>, String>> {
        Box::pin(async {
            Ok(vec![json!({
                "environmentId": "env-peer", "label": "Peer", "urls": ["http://127.0.0.1:1"],
                "access": "auto", "linkedAt": "2026-11-19T00:00:00.000Z",
                "expiresAt": "2026-12-19T00:00:00.000Z", "lastReachedAt": null,
                "lastError": null, "status": "reachable",
            })])
        })
    }

    fn get(&self, environment_id: &str) -> BoxFuture<'_, Result<Option<LinkInfo>, String>> {
        let known = environment_id == "env-peer";
        Box::pin(async move {
            Ok(known.then(|| LinkInfo {
                label: "Peer".into(),
                access: "auto".into(),
                expired: false,
            }))
        })
    }

    fn unlink(&self, environment_id: &str) -> BoxFuture<'_, Result<bool, String>> {
        let known = environment_id == "env-peer";
        Box::pin(async move { Ok(known) })
    }

    fn call(&self, call: PeerCall) -> BoxFuture<'_, Result<Value, PeerFailure>> {
        if self.gone {
            // The follower's read of what the thread waits on fails at once and is not counted.
            if call.tool == "conn_thread_read" {
                return Box::pin(async {
                    Err(PeerFailure {
                        code: "thread_not_found".into(),
                        message: "Thread gone".into(),
                    })
                });
            }
            let call = self
                .gone_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            return Box::pin(async move {
                if call > 0 || self.hold_first {
                    self.waiting.notify_one();
                    self.release.notified().await;
                }
                Err(PeerFailure {
                    code: "thread_not_found".into(),
                    message: "Thread gone".into(),
                })
            });
        }
        if self.overlap {
            return Box::pin(async move {
                match call.tool.as_str() {
                    // The wait on `first` holds at the barrier and names the newer `second`
                    // as the thread's answer; the wait on `second` ends with it.
                    "conn_thread_wait" if call.arguments["runId"] == "first" => {
                        self.waiting.notify_one();
                        self.release.notified().await;
                        Ok(
                            json!({"threadId":"shared","runId":"first","status":"completed",
                            "timedOut":false,"resultRun":{"runId":"second","status":"completed"}}),
                        )
                    }
                    "conn_thread_wait" => {
                        assert_eq!(call.arguments["runId"], "second");
                        Ok(
                            json!({"threadId":"shared","runId":"second","status":"completed",
                            "timedOut":false,"resultRun":{"runId":"second","status":"completed"}}),
                        )
                    }
                    "conn_thread_read" => Ok(json!({"recentRuns":[], "items":[
                        {"itemId":"i1","type":"assistant_message","runId":"first","text":"First report"},
                        {"itemId":"i2","type":"assistant_message","runId":"second","text":"Second report"}
                    ], "hasMore":false})),
                    tool => panic!("Unexpected peer call {tool}"),
                }
            });
        }
        let read = crate::lock(&self.read).clone();
        crate::lock(&self.calls).push(call.clone());
        Box::pin(async move {
            match call.tool.as_str() {
                crate::remote_tasks::DELEGATE_LAUNCH if self.no_delegate_launch => {
                    Err(PeerFailure {
                        code: "invalid_request".into(),
                        message: format!("Tool '{}' not found", call.tool),
                    })
                }
                "conn_thread_read" | "conn_thread_accept_attachment" => {
                    Ok(read.unwrap_or_else(|| remote_read("first")))
                }
                "conn_thread_wait" if read.is_some() => {
                    self.waiting.notify_one();
                    self.release.notified().await;
                    let read = read.unwrap();
                    let run = call
                        .arguments
                        .get("runId")
                        .unwrap_or(&read["thread"]["latestRunId"]);
                    Ok(
                        json!({"threadId": "thread-4225", "runId": run, "status": "completed",
                        "timedOut": false, "resultRun": {"runId": run, "status": "completed"}}),
                    )
                }
                "conn_thread_send" if read.is_some() => Ok(json!({
                    "threadId": "thread-4225", "messageId": "message-second",
                    "runId": "second", "delivery": "started", "status": "starting",
                })),
                "conn_pending_request" => Ok(json!({"sequence": 1})),
                _ => Ok(json!({"threads": [], "total": 0})),
            }
        })
    }
}

fn remote_read(run: &str) -> Value {
    json!({
        "thread": {
            "threadId": "thread-4225", "title": "Remote spike", "activeRunId": run,
            "latestRunId": run, "providerInstanceId": "peer-codex", "model": "gpt-6-astra",
        },
        "recentRuns": [{"runId": run, "status": "running"}, {"runId": "old", "status": "completed"}],
        "items": [
            {"itemId": "i1", "type": "assistant_message", "runId": "first", "text": "First report"},
            {"itemId": "i2", "type": "assistant_message", "runId": "second", "text": "Second report"},
        ],
        "hasMore": false,
    })
}

fn linked(access: &'static str) -> Caller {
    Caller::Client(ClientCaller {
        session_id: "link-session".into(),
        max_runtime_mode: (access != "read-only").then_some(access),
        label: "T3 Code · other".into(),
        linked: true,
        narrowed: None,
        sender_thread: None,
        scopes: None,
        orbit_held: false,
    })
}

#[tokio::test(flavor = "current_thread")]
async fn forwards_with_the_callers_limits_and_a_scoped_retry_key() {
    let peers = Arc::new(StandIn {
        enabled: true,
        ..StandIn::default()
    });
    let f = fixture_full(
        "peers-forward",
        None,
        FakeProvider::new("claudeAgent"),
        Some(peers.clone()),
    );
    let mut swamp = Client::open(&f.service, client(true)).await;
    swamp
        .request(
            "tools/call",
            json!({"name": "conn_thread_wait", "arguments": {
                "environmentId": "env-peer", "threadId": "t", "timeoutMs": 999_999,
            }}),
        )
        .await;
    swamp
        .request(
            "tools/call",
            json!({"name": "conn_thread_send", "arguments": {
                "environmentId": "env-peer", "threadId": "t", "message": "hi",
                "clientRequestId": "k",
            }}),
        )
        .await;
    let calls = crate::lock(&peers.calls).clone();
    assert_eq!(calls.len(), 2, "both calls went to the peer");
    let (wait, send) = (&calls[0], &calls[1]);
    assert_eq!(wait.environment_id, "env-peer");
    assert!(
        !wait.arguments.contains_key("environmentId"),
        "the target never reaches the peer"
    );
    assert_eq!(wait.arguments["timeoutMs"], 45_000, "a wait is cut to 45 s");
    assert_eq!(wait.limits.runtime_mode, "full-access");
    assert_eq!(wait.limits.interaction_mode, "default");
    assert!(wait.sender.is_none(), "an outside client sends no thread");
    let key = send.arguments["clientRequestId"].as_str().unwrap();
    assert!(
        key.starts_with("fwd:") && key.len() == 68,
        "the retry key is scoped to its caller: {key}"
    );
    // A mode above the link's access is refused here, with the link named.
    let (code, message) = swamp
        .failure(
            "conn_thread_launch",
            json!({"environmentId": "env-peer", "projectId": "p", "title": "x", "runtimeMode": "full-access"}),
        )
        .await;
    assert_eq!(code, "runtime_mode_escalation_denied");
    assert!(
        message.contains("\"Peer\" was linked with auto access"),
        "{message}"
    );
    assert_eq!(
        crate::lock(&peers.calls).len(),
        2,
        "the refused launch never left"
    );
    // This environment's own id stays here.
    swamp
        .ok(
            "conn_environment_read",
            json!({"environmentId": "env-test"}),
        )
        .await;
    assert_eq!(crate::lock(&peers.calls).len(), 2);
    let links = swamp.ok("conn_environment_links", json!({})).await;
    assert_eq!(links["environmentId"], "env-test");
    assert_eq!(links["links"][0]["status"], "reachable");
    let unlinked = swamp
        .ok(
            "conn_environment_unlink",
            json!({"environmentId": "env-peer"}),
        )
        .await;
    assert_eq!(
        unlinked,
        json!({"environmentId": "env-peer", "removed": true})
    );
}

#[tokio::test(flavor = "current_thread")]
async fn removed_link_tool_is_never_listed_or_callable() {
    for enabled in [false, true] {
        let peers = Arc::new(StandIn {
            enabled,
            ..StandIn::default()
        });
        let f = fixture_full(
            "peers-removed-link",
            None,
            FakeProvider::new("claudeAgent"),
            Some(peers.clone()),
        );
        let mut client = Client::open(&f.service, client(true)).await;
        let list = client.request("tools/list", json!({})).await;
        let names: Vec<&str> = list["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|tool| tool["name"].as_str())
            .collect();
        assert_eq!(names.contains(&"conn_environment_links"), enabled);
        assert!(!names.contains(&"conn_environment_link"));
        for arguments in [json!({}), json!({"environmentId": "env-peer"})] {
            let reply = client
                .request(
                    "tools/call",
                    json!({"name": "conn_environment_link", "arguments": arguments}),
                )
                .await;
            assert_eq!(reply["error"]["code"], -32602, "{reply}");
        }
        assert!(crate::lock(&peers.calls).is_empty());
    }
}

#[tokio::test(flavor = "current_thread")]
async fn links_off_hides_the_link_tools_and_keeps_calls_here() {
    let f = fixture_full(
        "peers-off",
        None,
        FakeProvider::new("claudeAgent"),
        Some(Arc::new(StandIn::default())),
    );
    let mut swamp = Client::open(&f.service, client(true)).await;
    let list = swamp.request("tools/list", json!({})).await;
    let names: Vec<&str> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert!(!names.contains(&"conn_environment_links"));
    assert!(names.contains(&"conn_environment_preferences_update"));
    let reply = swamp
        .request(
            "tools/call",
            json!({"name": "conn_environment_links", "arguments": {}}),
        )
        .await;
    assert_eq!(reply["error"]["code"], -32602, "a hidden tool is not found");
    let (code, message) = swamp
        .failure("conn_thread_list", json!({"environmentId": "env-peer"}))
        .await;
    assert_eq!(code, "capability_denied");
    assert!(message.starts_with("Linked environments is off on this machine"));
}

#[tokio::test(flavor = "current_thread")]
async fn a_peer_links_work_stays_within_its_link() {
    let peers = Arc::new(StandIn {
        enabled: true,
        ..StandIn::default()
    });
    let f = fixture_full(
        "peers-fence",
        None,
        FakeProvider::new("claudeAgent"),
        Some(peers),
    );
    let mut swamp = Client::open(&f.service, client(true)).await;
    let own = launch_as_swamp(&mut swamp, "own", "hang", "auto", "default").await;
    let mut link = Client::open(&f.service, linked("auto")).await;
    let started = link
        .ok(
            "conn_thread_launch",
            json!({"projectId": project_id(), "title": "linked", "message": "hang",
                "modelSelection": {"instanceId": "claudeAgent", "model": "claude-haiku-5-5"}}),
        )
        .await;
    // The steer below goes into this turn: before its provider turn runs, a steer is refused.
    super::until_provider_turn(&f, started["threadId"].as_str().unwrap()).await;
    let projection = f
        .service
        .config
        .engine
        .get_thread_projection(conn_contract::ThreadId::from(
            started["threadId"].as_str().unwrap(),
        ))
        .await
        .unwrap();
    assert_eq!(
        projection["thread"]["linkOrigin"],
        json!({"sessionId": "link-session", "label": "T3 Code · other", "access": "auto"}),
        "the thread carries its link"
    );
    let (code, message) = link
        .failure(
            "conn_thread_send",
            json!({"threadId": own, "message": "x", "mode": "queue"}),
        )
        .await;
    assert_eq!(code, "capability_denied");
    assert!(message.contains("it may change only threads that link started"));
    link.ok(
        "conn_thread_send",
        json!({"threadId": started["threadId"], "message": "x", "mode": "queue"}),
    )
    .await;
    // A linked agent's send names its thread there (`T3-Sender-Thread`), as `linkedSender`.
    let sender = PeerSender {
        environment_id: "env-peer".into(),
        thread_id: "thread-there".into(),
        title: "Planner".into(),
    };
    let Caller::Client(mut named) = linked("auto") else {
        unreachable!()
    };
    named.sender_thread = Some(sender);
    let mut named = Client::open(&f.service, Caller::Client(named)).await;
    let sent = named
        .ok(
            "conn_thread_send",
            json!({"threadId": started["threadId"], "message": "from there", "mode": "steer"}),
        )
        .await;
    let projection = f
        .service
        .config
        .engine
        .get_thread_projection(conn_contract::ThreadId::from(
            started["threadId"].as_str().unwrap(),
        ))
        .await
        .unwrap();
    let message = projection["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["text"] == "from there")
        .unwrap_or_else(|| panic!("{sent} {:#}", projection["messages"]));
    let linked_sender =
        json!({"environmentId": "env-peer", "threadId": "thread-there", "title": "Planner"});
    assert_eq!(message["linkedSender"], linked_sender, "{sent}");
    assert!(message.get("senderThreadId").is_none());
    let item = projection["turnItems"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["messageId"] == message["id"])
        .unwrap_or_else(|| panic!("{sent} {:#}", projection["turnItems"]));
    assert_eq!(item["linkedSender"], linked_sender);
    let (code, message) = link.failure("conn_environment_links", json!({})).await;
    assert_eq!(code, "capability_denied");
    assert!(
        message.contains("it cannot use this environment's links"),
        "{message}"
    );
    let (code, _) = link
        .failure(
            "conn_environment_unlink",
            json!({"environmentId": "env-peer"}),
        )
        .await;
    assert_eq!(code, "capability_denied");
    // A full-access link is not fenced.
    let mut full = Client::open(&f.service, linked("full-access")).await;
    full.ok(
        "conn_thread_send",
        json!({"threadId": own, "message": "x", "mode": "queue"}),
    )
    .await;
}

/// Use the credentials the engine actually handed each provider session on this server.
#[tokio::test(flavor = "current_thread")]
async fn desktop_tools_are_only_available_to_main_threads_on_a_linked_server() {
    let host = Arc::new(super::CredentialHost::default());
    let fake = FakeProvider::new("claudeAgent");
    let servers = fake.mcp_servers.clone();
    let f = fixture_full(
        "peers-desktop-access",
        Some(host.clone()),
        fake,
        Some(Arc::new(StandIn {
            enabled: true,
            ..Default::default()
        })),
    );
    host.0.set(f.service.clone()).ok().unwrap();
    let provider_caller = |id: &str| {
        let servers = crate::lock(&servers);
        let auth = &servers[0].headers[0].1;
        let caller = f
            .service
            .resolve_thread_token(auth.strip_prefix("Bearer ").unwrap())
            .unwrap();
        assert_eq!(caller.thread_id, id);
        Caller::Thread(caller)
    };
    let mut link = Client::open(&f.service, linked("full-access")).await;
    let main_id = launch_as_swamp(&mut link, "Main", "hang", "full-access", "default").await;
    until_provider_turn(&f, &main_id).await;
    let mut main = Client::open(&f.service, provider_caller(&main_id)).await;
    let desktop_tools = [
        "panel_open",
        "panel_list_tools",
        "panel_call_tool",
        "panel_set_route",
        "preview_run",
        "preview_act",
        "conn_preview_list",
        "conn_preview_close",
        "files_selection",
        "files_reveal",
        "files_definition",
        "database_query",
        "mcp_connect",
        "mcp_call",
        "device_list",
        "device_open",
        "device_screenshot",
        "device_close",
        "html_render",
        "request_secret",
        "request_credentials",
        "fill_credential",
    ];
    let listed = main.request("tools/list", json!({})).await;
    for name in desktop_tools {
        assert!(
            listed["result"]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["name"] == name),
            "{name}"
        );
    }
    let broker = f.panels.as_ref().unwrap();
    let mut desktop = broker.subscribe().unwrap();
    let (result, ()) = tokio::join!(main.ok("panel_open", json!({"panel":"files"})), async {
        let request = desktop.recv().await.unwrap();
        assert_eq!(request.thread_id, main_id);
        broker.respond(
            from_json(json!({"requestId":request.request_id,"ok":true,"deviceName":"Mac"}))
                .unwrap(),
        );
    });
    assert_eq!(result["shownOn"], "Mac");

    let local = main.ok("delegate_task", json!({"task":"hang"})).await;
    let local_id = local["childThreadId"].as_str().unwrap();
    until_provider_turn(&f, local_id).await;
    let local = provider_caller(local_id);
    let remote = link.ok("conn_thread_launch", json!({
        "projectId":project_id(), "title":"From peer", "message":"hang",
        "delegatedFrom":{"environmentId":"env-peer", "threadId":"parent-there", "title":"Parent"},
        "modelSelection":{"instanceId":"claudeAgent","model":"claude-haiku-5-5"},
    })).await;
    let remote_id = remote["threadId"].as_str().unwrap();
    until_provider_turn(&f, remote_id).await;

    for caller in [local, provider_caller(remote_id)] {
        let mut child = Client::open(&f.service, caller).await;
        let listed = child.request("tools/list", json!({})).await;
        let tools = listed["result"]["tools"].as_array().unwrap();
        for name in desktop_tools {
            assert!(!tools.iter().any(|t| t["name"] == name), "{name}");
            let (_, message) = rpc_error(&mut child, name, json!({})).await;
            assert_eq!(
                message,
                "Only main threads can use the Conn Desktop. Ask your parent agent to do this.",
                "{name}"
            );
        }
        for name in ["preview_click", "panel_bogus"] {
            let (code, message) = rpc_error(&mut child, name, json!({})).await;
            assert_eq!(code, -32602, "{name}");
            assert_eq!(message, format!("Tool '{name}' not found"), "{name}");
        }
        let search = child
            .ok("tool_search", json!({"query":"device_screenshot"}))
            .await;
        assert_eq!(search["tools"], json!([]));
        assert!(tools.iter().any(|t| t["name"] == "conn_environment_read"));
        // html_preview captures with server-side headless Chrome; html_render displays in Conn.
        assert!(tools.iter().any(|t| t["name"] == "html_preview"));
        assert!(tools.iter().any(|t| t["name"] == "save_test_login"));
        child.ok("conn_environment_read", json!({})).await;
    }
    assert!(desktop.try_recv().is_err());
    f.service.config.engine.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn attach_subagent_on_target_restricts_the_live_token_and_future_runs() {
    let host = Arc::new(super::CredentialHost::default());
    let fake = FakeProvider::new("claudeAgent");
    let servers = fake.mcp_servers.clone();
    let f = fixture_full("attach-live-token", Some(host.clone()), fake, None);
    host.0.set(f.service.clone()).ok().unwrap();
    let mut owner = Client::open(&f.service, client(true)).await;
    let id = launch_as_swamp(&mut owner, "Running", "hang", "full-access", "default").await;
    until_provider_turn(&f, &id).await;
    let bearer = || {
        crate::lock(&servers)[0].headers[0]
            .1
            .strip_prefix("Bearer ")
            .unwrap()
            .to_owned()
    };
    let original = bearer();
    assert!(crate::lock(&servers)[0].device_tools);
    assert!(f.service.resolve_thread_token(&original).unwrap().device);
    let resolve = |token: &str| Caller::Thread(f.service.resolve_thread_token(token).unwrap());
    let mut agent = Client::open(&f.service, resolve(&original)).await;
    let listed = agent.request("tools/list", json!({})).await;
    assert!(
        listed["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == "device_open")
    );

    let accept = "conn_thread_accept_attachment";
    let args = json!({"threadId":format!("thread_{id}")});
    not_offered(&mut agent, accept, args.clone()).await;
    let peer = |access, parent: &str| {
        let Caller::Client(mut c) = linked(access) else {
            unreachable!()
        };
        c.sender_thread = Some(PeerSender {
            environment_id: "env-peer".into(),
            thread_id: parent.into(),
            title: "Parent".into(),
        });
        Caller::Client(c)
    };
    let mut reader = Client::open(&f.service, peer("read-only", "parent")).await;
    assert_eq!(
        reader.failure(accept, args.clone()).await.0,
        "capability_denied"
    );
    let mut parent = Client::open(&f.service, peer("full-access", "parent")).await;
    for _ in 0..2 {
        assert_eq!(
            parent.ok(accept, args.clone()).await["thread"]["threadId"],
            id
        );
    }
    let mut other = Client::open(&f.service, peer("full-access", "other")).await;
    assert_eq!(
        other.failure(accept, args).await.1,
        "The thread already has a different parent."
    );
    let projection = f
        .service
        .config
        .engine
        .get_thread_projection(id.as_str().into())
        .await
        .unwrap();
    assert_eq!(
        projection["thread"]["delegatedFrom"],
        json!({"environmentId":"env-peer", "threadId":"parent", "title":"Parent"})
    );
    assert_eq!(projection["runs"].as_array().unwrap().len(), 1);
    // The HTTP route resolves the same bearer on each request in this MCP session.
    agent.caller = resolve(&original);
    assert!(matches!(&agent.caller, Caller::Thread(c) if c.subagent && !c.device));
    let denied = "Only main threads can use the Conn Desktop. Ask your parent agent to do this.";
    assert_eq!(
        rpc_error(&mut agent, "device_open", json!({})).await.1,
        denied
    );
    agent.ok("conn_environment_read", json!({})).await;

    owner
        .ok("conn_thread_interrupt", json!({"threadId":id}))
        .await;
    owner
        .ok("conn_thread_wait", json!({"threadId":id,"timeoutMs":5000}))
        .await;
    owner
        .ok("conn_thread_send", json!({"threadId":id,"message":"hang"}))
        .await;
    until_provider_turn(&f, &id).await;
    let next = bearer();
    assert!(!crate::lock(&servers)[0].device_tools);
    assert!(next != original, "the next run opens a child session");
    let mut next = Client::open(&f.service, resolve(&next)).await;
    assert_eq!(
        rpc_error(&mut next, "device_open", json!({})).await.1,
        denied
    );
    f.service.config.engine.shutdown().await;
}

/// Only a remote `delegate_task` names a parent there: a launch an agent forwards loses the
/// `delegatedFrom` it passed, so its thread is a top-level one; the task's launch keeps it.
/// Here an agent's launch keeps it only when it names the agent's own thread.
#[tokio::test(flavor = "current_thread")]
async fn only_a_remote_task_names_its_parent_there() {
    let peers = Arc::new(StandIn {
        enabled: true,
        ..StandIn::default()
    });
    let f = fixture_full(
        "peers-remote-parent",
        None,
        FakeProvider::new("claudeAgent"),
        Some(peers.clone()),
    );
    let mut swamp = Client::open(&f.service, client(true)).await;
    let parent = launch_as_swamp(&mut swamp, "Parent", "hang", "auto", "default").await;
    until_provider_turn(&f, &parent).await;
    let mut agent = Client::open(&f.service, agent_of(&f, &parent)).await;
    // The stand-in answers a launch with no thread, so only what was sent matters here.
    agent
        .request(
            "tools/call",
            json!({"name": "conn_thread_launch", "arguments": {
                "environmentId": "env-peer", "projectId": "p", "title": "own",
                "delegatedFrom": {"environmentId": "env-test", "threadId": parent, "title": "P"},
            }}),
        )
        .await;
    agent
        .request(
            "tools/call",
            json!({"name": "delegate_task", "arguments":
                {"task": "there", "target": {"environmentId": "env-peer", "projectId": "p"}}}),
        )
        .await;
    let launches: Vec<(String, Value)> = crate::lock(&peers.calls)
        .iter()
        .filter(|call| call.tool.ends_with("launch"))
        .map(|call| (call.tool.clone(), Value::Object(call.arguments.clone())))
        .collect();
    assert_eq!(launches.len(), 2, "{launches:?}");
    assert_eq!(launches[0].0, "conn_thread_launch");
    assert!(
        launches[0].1.get("delegatedFrom").is_none(),
        "an agent's launch is top-level"
    );
    // The task launches its child with the delegate tool, which keeps the parent there.
    assert_eq!(launches[1].0, crate::remote_tasks::DELEGATE_LAUNCH);
    assert_eq!(launches[1].1["delegatedFrom"]["threadId"], parent.as_str());

    // Here: the peer call a remote task makes keeps its parent; an agent in a thread that link
    // started (its `linkOrigin` inherited) launches a top-level thread here.
    let from = json!({"environmentId": "env-peer", "threadId": "parent-there", "title": "P"});
    let model = json!({"instanceId": "claudeAgent", "model": "claude-haiku-5-5"});
    let mut link = Client::open(&f.service, linked("full-access")).await;
    let task = link
        .ok(
            "conn_thread_launch",
            json!({"projectId": project_id(), "title": "task", "message": "hang",
                "delegatedFrom": from, "modelSelection": model}),
        )
        .await;
    let task = task["threadId"].as_str().unwrap().to_owned();
    assert_eq!(delegated_from(&f, &task).await["threadId"], "parent-there");
    until_provider_turn(&f, &task).await;
    let mut there = Client::open(&f.service, agent_of(&f, &task)).await;
    let own = there
        .ok(
            "conn_thread_launch",
            json!({"projectId": project_id(), "title": "own", "delegatedFrom": from,
                "modelSelection": model}),
        )
        .await;
    assert!(
        delegated_from(&f, own["threadId"].as_str().unwrap())
            .await
            .is_null(),
        "an agent's own launch is top-level"
    );

    // An agent that names its own thread here as the parent launches its subagent; a launch
    // naming another thread here stays top-level.
    let launch_from = |thread: &str| {
        json!({"projectId": project_id(), "title": "sub", "modelSelection": model,
            "delegatedFrom": {"environmentId": "env-test", "threadId": thread, "title": "P"}})
    };
    let sub = agent
        .ok("conn_thread_launch", launch_from(parent.as_str()))
        .await;
    assert_eq!(
        delegated_from(&f, sub["threadId"].as_str().unwrap()).await["threadId"],
        parent.as_str()
    );
    let other = agent.ok("conn_thread_launch", launch_from(&task)).await;
    assert!(
        delegated_from(&f, other["threadId"].as_str().unwrap())
            .await
            .is_null(),
        "only the calling thread can be the parent"
    );

    let mut foreign = launch_from(&parent);
    foreign["delegatedFrom"]["environmentId"] = json!("env-peer");
    let other = agent.ok("conn_thread_launch", foreign).await;
    assert!(
        delegated_from(&f, other["threadId"].as_str().unwrap())
            .await
            .is_null(),
        "the calling thread id in another environment is not the parent"
    );
    let unlinked = swamp.ok("conn_thread_launch", launch_from(&parent)).await;
    assert!(
        delegated_from(&f, unlinked["threadId"].as_str().unwrap())
            .await
            .is_null(),
        "an unlinked client cannot name a parent"
    );
    // Another environment's Orbit held session names the parent there, as a link's client
    // does. An ordinary device session that may operate cannot: its scopes are no provenance.
    let operating = |orbit_held: bool| {
        Caller::Client(ClientCaller {
            session_id: format!("native-{orbit_held}"),
            max_runtime_mode: Some("full-access"),
            scopes: Some(vec![
                "orchestration:read".into(),
                "orchestration:operate".into(),
            ]),
            orbit_held,
            ..ClientCaller::default()
        })
    };
    for orbit_held in [true, false] {
        let mut native = Client::open(&f.service, operating(orbit_held)).await;
        let task = native
            .ok(
                "conn_thread_launch",
                json!({"projectId": project_id(), "title": "native task", "delegatedFrom": from,
                    "modelSelection": model}),
            )
            .await;
        let named = delegated_from(&f, task["threadId"].as_str().unwrap()).await;
        if orbit_held {
            assert_eq!(named["threadId"], "parent-there");
        } else {
            assert!(named.is_null(), "a device session named a parent: {named}");
        }
    }
}

/// `delegate_task_launch` is how another environment's `delegate_task` starts its child here.
/// Every client that may start threads keeps the parent there: a peer link, an Orbit held
/// session, and the one-time-token session Orbit pairs for another Node. An agent here, a
/// read-only client (for its access), a parent here, or a parent other than the sender thread
/// is refused, and the tool is never listed.
#[tokio::test(flavor = "current_thread")]
async fn a_delegate_launch_keeps_the_parent_there() {
    let launch = crate::remote_tasks::DELEGATE_LAUNCH;
    let f = fixture("delegate-launch");
    let from = json!({"environmentId": "env-peer", "threadId": "parent-there", "title": "P"});
    let model = json!({"instanceId": "claudeAgent", "model": "claude-haiku-5-5"});
    let args = |from: &Value| {
        json!({"projectId": project_id(), "title": "task", "delegatedFrom": from,
            "modelSelection": model})
    };
    let sender = Some(conn_mcp_sender("env-peer", "parent-there"));
    let native = |orbit_held: bool| ClientCaller {
        session_id: format!("native-{orbit_held}"),
        max_runtime_mode: Some("full-access"),
        scopes: Some(vec![
            "orchestration:read".into(),
            "orchestration:operate".into(),
        ]),
        orbit_held,
        ..ClientCaller::default()
    };
    let Caller::Client(mut link) = linked("auto") else {
        unreachable!()
    };
    link.sender_thread = sender.clone();
    let mut held = native(true);
    held.sender_thread = sender;
    for (name, caller) in [
        ("peer link", link),
        ("orbit held", held),
        ("one-time-token", native(false)),
    ] {
        let mut c = Client::open(&f.service, Caller::Client(caller)).await;
        let listed = c.request("tools/list", json!({})).await;
        assert!(
            !listed.to_string().contains(launch),
            "{name}: the tool is listed"
        );
        let task = c.ok(launch, args(&from)).await;
        assert_eq!(
            delegated_from(&f, task["threadId"].as_str().unwrap()).await,
            from,
            "{name}"
        );
        // The same session's user launch stays top-level, unless it is a link's.
        let own = c.ok("conn_thread_launch", args(&from)).await;
        let own = delegated_from(&f, own["threadId"].as_str().unwrap()).await;
        assert_eq!(own.is_null(), name == "one-time-token", "{name}: {own}");
    }

    let mut device = Client::open(&f.service, Caller::Client(native(false))).await;
    for bad in [
        json!({"environmentId": "env-test", "threadId": "parent-here", "title": "P"}),
        json!({"environmentId": "env-peer", "threadId": " ", "title": "P"}),
        json!({"environmentId": "env-peer", "threadId": "t"}),
    ] {
        let (code, _) = device.failure(launch, args(&bad)).await;
        assert_eq!(code, "invalid_request", "{bad}");
    }
    let Caller::Client(mut other) = linked("full-access") else {
        unreachable!()
    };
    other.sender_thread = Some(conn_mcp_sender("env-peer", "another-thread"));
    let (code, message) = Client::open(&f.service, Caller::Client(other))
        .await
        .failure(launch, args(&from))
        .await;
    assert_eq!(code, "invalid_request");
    assert!(message.contains("calling thread"), "{message}");

    let mut swamp = Client::open(&f.service, client(true)).await;
    let parent = launch_as_swamp(&mut swamp, "Parent", "hang", "auto", "default").await;
    until_provider_turn(&f, &parent).await;
    let reply = Client::open(&f.service, agent_of(&f, &parent))
        .await
        .request(
            "tools/call",
            json!({"name": launch, "arguments": args(&from)}),
        )
        .await;
    assert_eq!(
        reply["error"]["message"],
        format!("Tool '{launch}' not found"),
        "{reply}"
    );
    // A read-only client is refused for its access, not told the tool is missing: the sender
    // reads "not found" as a server to update.
    let mut reader = Client::open(&f.service, client(false)).await;
    let listed = reader.request("tools/list", json!({})).await;
    assert!(!listed.to_string().contains(launch), "the tool is listed");
    let (code, message) = reader.failure(launch, args(&from)).await;
    assert_eq!(code, "capability_denied", "{message}");
    assert!(!message.contains("not found"), "{message}");
}

fn conn_mcp_sender(environment: &str, thread: &str) -> crate::peers::PeerSender {
    crate::peers::PeerSender {
        environment_id: environment.into(),
        thread_id: thread.into(),
        title: "P".into(),
    }
}

/// A linked server from before `delegate_task_launch` cannot mark the child as a subagent, so
/// `delegate_task` is refused with an upgrade message: it never falls back to a top-level
/// launch there, and nothing is recorded here.
#[tokio::test(flavor = "current_thread")]
async fn a_server_too_old_for_the_marker_refuses_the_task() {
    let peers = Arc::new(StandIn {
        enabled: true,
        no_delegate_launch: true,
        ..StandIn::default()
    });
    let f = fixture_full(
        "peers-old-delegate",
        None,
        FakeProvider::new("claudeAgent"),
        Some(peers.clone()),
    );
    let mut swamp = Client::open(&f.service, client(true)).await;
    let parent = launch_as_swamp(&mut swamp, "Parent", "hang", "auto", "default").await;
    until_provider_turn(&f, &parent).await;
    let mut agent = Client::open(&f.service, agent_of(&f, &parent)).await;
    let (code, message) = agent
        .failure(
            "delegate_task",
            json!({"task": "there", "target": {"environmentId": "env-peer", "projectId": "p"}}),
        )
        .await;
    assert_eq!(code, "capability_denied");
    assert!(message.contains("Update Conn on Peer"), "{message}");
    let tools: Vec<String> = crate::lock(&peers.calls)
        .iter()
        .map(|call| call.tool.clone())
        .collect();
    assert_eq!(tools, [crate::remote_tasks::DELEGATE_LAUNCH], "{tools:?}");
    let projection = f
        .service
        .config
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

#[tokio::test(flavor = "current_thread")]
async fn malformed_delegated_from_does_not_break_launch_snapshots() {
    let f = fixture("malformed-delegated-from");
    let mut swamp = Client::open(&f.service, client(true)).await;
    let parent = launch_as_swamp(&mut swamp, "Parent", "hang", "auto", "default").await;
    until_provider_turn(&f, &parent).await;
    let mut agent = Client::open(&f.service, agent_of(&f, &parent)).await;
    let mut link = Client::open(&f.service, linked("full-access")).await;
    for caller in [&mut agent, &mut link] {
        for title in [
            None,
            Some(json!(42)),
            Some(json!(null)),
            Some(json!("Parent")),
        ] {
            let mut from = json!({"environmentId": "env-test", "threadId": parent, "extra": true});
            if let Some(title) = &title {
                from["title"] = title.clone();
            }
            let launched = caller
                .ok(
                    "conn_thread_launch",
                    json!({
                        "projectId": project_id(), "title": "Child", "delegatedFrom": from,
                        "modelSelection": {"instanceId": "claudeAgent", "model": "claude-haiku-5-5"}
                    }),
                )
                .await;
            let child = launched["threadId"].as_str().unwrap();
            let engine = &f.service.config.engine;
            let mut shell = engine
                .subscribe_shell(from_json(json!({})).unwrap())
                .await
                .unwrap();
            let snapshot: conn_contract::ShellStreamItem = shell.recv().await.unwrap().unwrap();
            assert_eq!(conn_contract::to_json(&snapshot)["kind"], "snapshot");
            let mut thread = engine
                .subscribe_thread(from_json(json!({"threadId": child})).unwrap())
                .await
                .unwrap();
            assert!(thread.recv().await.unwrap().is_ok());
            let expected = if title.as_ref().is_some_and(Value::is_string) {
                json!({"environmentId": "env-test", "threadId": parent, "title": "Parent"})
            } else {
                Value::Null
            };
            assert_eq!(delegated_from(&f, child).await, expected);
        }
    }
}

/// The `delegatedFrom` the engine holds for `thread`.
async fn delegated_from(f: &Fixture, thread: &str) -> Value {
    f.service
        .config
        .engine
        .get_thread_projection(conn_contract::ThreadId::from(thread))
        .await
        .unwrap()["thread"]["delegatedFrom"]
        .clone()
}

/// A native bearer session keeps its scopes on `/mcp`: `orchestration:operate` alone is not
/// enough to change settings or links.
#[tokio::test(flavor = "current_thread")]
async fn a_native_session_needs_the_scopes_settings_and_links_need() {
    let f = fixture_full(
        "peers-scopes",
        None,
        FakeProvider::new("claudeAgent"),
        Some(Arc::new(StandIn {
            enabled: true,
            ..StandIn::default()
        })),
    );
    let operate_only = Caller::Client(ClientCaller {
        session_id: "device".into(),
        max_runtime_mode: Some("full-access"),
        scopes: Some(vec![
            "orchestration:read".into(),
            "orchestration:operate".into(),
        ]),
        ..ClientCaller::default()
    });
    let mut device = Client::open(&f.service, operate_only).await;
    for (tool, args, scope) in [
        (
            "conn_environment_preferences_update",
            json!({"newWorktreesStartFromOrigin": false}),
            "settings:write",
        ),
        (
            "conn_environment_unlink",
            json!({"environmentId": "env-peer"}),
            "access:write",
        ),
        ("conn_environment_links", json!({}), "access:read"),
    ] {
        let (code, message) = device.failure(tool, args).await;
        assert_eq!(code, "capability_denied", "{tool}");
        assert!(message.contains(scope), "{tool}: {message}");
    }
    let granted = Caller::Client(ClientCaller {
        session_id: "admin".into(),
        max_runtime_mode: Some("full-access"),
        scopes: Some(
            [
                "orchestration:read",
                "orchestration:operate",
                "access:read",
                "access:write",
            ]
            .map(String::from)
            .to_vec(),
        ),
        ..ClientCaller::default()
    });
    let mut admin = Client::open(&f.service, granted).await;
    admin
        .ok(
            "conn_environment_unlink",
            json!({"environmentId": "env-peer"}),
        )
        .await;
    admin.ok("conn_environment_links", json!({})).await;
}

/// The fence fails closed: when the calling thread cannot be read, the caller is not taken for
/// one that acts for no link.
#[tokio::test(flavor = "current_thread")]
async fn a_failed_thread_read_does_not_open_the_fence() {
    let f = fixture("peers-fence-closed");
    let caller = Caller::Thread(ThreadCaller {
        thread_id: "thread:missing".into(),
        provider_session_id: "p".into(),
        provider_instance_id: "claudeAgent".into(),
        preview: false,
        device: false,
        subagent: false,
    });
    let cx = crate::tools::Cx {
        service: &f.service,
        caller: &caller,
        origin: None,
    };
    assert!(
        cx.link_origin().await.is_err(),
        "an unread thread is not \"no link\""
    );
    assert!(cx.fencing_link().await.is_err());
    assert!(cx.assert_not_linked("change this").await.is_err());
}

/// A native session without `settings:write` cannot change preferences on a linked
/// environment either: refused here, and nothing reaches the peer.
#[tokio::test(flavor = "current_thread")]
async fn a_native_sessions_scopes_hold_for_a_linked_environment() {
    let peers = Arc::new(StandIn {
        enabled: true,
        ..StandIn::default()
    });
    let f = fixture_full(
        "peers-scopes-remote",
        None,
        FakeProvider::new("claudeAgent"),
        Some(peers.clone()),
    );
    let operate_only = Caller::Client(ClientCaller {
        session_id: "device".into(),
        max_runtime_mode: Some("full-access"),
        scopes: Some(vec![
            "orchestration:read".into(),
            "orchestration:operate".into(),
        ]),
        ..ClientCaller::default()
    });
    let mut device = Client::open(&f.service, operate_only).await;
    let (code, message) = device
        .failure(
            "conn_environment_preferences_update",
            json!({"environmentId": "env-peer", "newWorktreesStartFromOrigin": false}),
        )
        .await;
    assert_eq!(code, "capability_denied");
    assert!(message.contains("settings:write"), "{message}");
    assert!(
        crate::lock(&peers.calls).is_empty(),
        "nothing went to the peer"
    );
}

/// Records a remote task of `parent` on the shared thread there, for run `run`.
async fn remote_task(f: &Fixture, parent: &str, run: &str) -> String {
    let engine = &f.service.config.engine;
    let projection = engine.get_thread_projection(parent.into()).await.unwrap();
    let owner = &projection["runs"][0];
    engine.remote_task(json!({
        "type":"delegated_task.remote.request","commandId":run,"threadId":parent,
        "parentThreadId":parent,"parentRunId":owner["id"],"parentNodeId":owner["rootNodeId"],
        "task":run,"modelSelection":owner["modelSelection"],"driver":"remote",
        "remoteChild":{"threadId":"shared","environmentId":"env-peer","label":"Peer","runId":run},
        "completionWake":"always"
    })).await.unwrap();
    format!("node:delegated-task:{run}")
}

/// What the parent store holds for `task`, read on a fresh connection: the task as last
/// recorded, how often it went from no result to a result, and the wake messages naming it.
fn stored_task(f: &Fixture, parent: &str, task: &str) -> (Value, usize, usize) {
    let db = rusqlite::Connection::open(f.dir.join("engine.sqlite")).unwrap();
    let mut rows = db
        .prepare(
            "SELECT json_extract(event, '$.payload') FROM events
             WHERE thread_id = ?1 AND type = 'subagent.updated'
               AND json_extract(event, '$.payload.id') = ?2 ORDER BY seq",
        )
        .unwrap();
    let rows: Vec<Value> = rows
        .query_map([parent, task], |row| row.get::<_, String>(0))
        .unwrap()
        .map(|row| serde_json::from_str(&row.unwrap()).unwrap())
        .collect();
    let results = rows
        .windows(2)
        .filter(|pair| pair[0]["result"].is_null() && pair[1]["result"].is_string())
        .count();
    let wakes: usize = usize::try_from(
        db.query_row(
            "SELECT count(DISTINCT json_extract(event, '$.payload.id')) FROM events
             WHERE thread_id = ?1 AND type = 'message.updated'
               AND instr(json_extract(event, '$.payload.text'), ?2) > 0",
            [parent, &format!("Delegated task {task} ")],
            |row| row.get::<_, i64>(0),
        )
        .unwrap(),
    )
    .unwrap();
    (rows.last().cloned().unwrap_or(Value::Null), results, wakes)
}

/// `RemoteDelegation.test.ts`, "a follow-up there ends with its own reply, not one queued
/// behind it": a follow-up recorded on the same thread there, before or during this task's
/// wait, keeps its answer from this task.
#[tokio::test(flavor = "current_thread")]
async fn a_follow_up_recorded_during_the_wait_keeps_its_reply() {
    for during in [true, false] {
        let peer = Arc::new(StandIn {
            enabled: true,
            overlap: true,
            ..Default::default()
        });
        let f = fixture_full(
            &format!("overlap-{during}"),
            None,
            FakeProvider::new("claudeAgent"),
            Some(peer.clone()),
        );
        let mut client = Client::open(&f.service, client(true)).await;
        let parent = launch_as_swamp(&mut client, "Parent", "hang", "full-access", "default").await;
        until_provider_turn(&f, &parent).await;
        let original = remote_task(&f, &parent, "original").await;
        f.service.config.engine.remote_task(json!({
            "type":"delegated_task.remote.complete","commandId":"original-ended","threadId":parent,
            "parentThreadId":parent,"taskId":original,"status":"completed","result":"Original report",
            "stoppedThere":"ran-out"
        })).await.unwrap();
        let first = remote_task(&f, &parent, "first").await;
        let second = "node:delegated-task:second".to_owned();
        if !during {
            remote_task(&f, &parent, "second").await;
        }
        let follow = f.service.follow_for_test(&parent, &first);
        let record = async {
            peer.waiting.notified().await;
            if during {
                remote_task(&f, &parent, "second").await;
            }
            peer.release.notify_one();
        };
        tokio::join!(follow, record);
        // The follow-up's own follower ends with its own run.
        f.service.follow_for_test(&parent, &second).await;
        for (task, run, report) in [
            (&first, "first", "First report"),
            (&second, "second", "Second report"),
        ] {
            let (row, results, _) = stored_task(&f, &parent, task);
            assert_eq!(row["remoteChild"]["runId"], run, "during: {during}");
            assert_eq!(row["result"], report, "{task}, during: {during}");
            assert_eq!(results, 1, "{task}, during: {during}");
        }
    }
}

/// `RemoteDelegation.test.ts`, "fifth audit retries a refused completion after a transient
/// local write failure": the follower that met a final refusal there keeps trying to record
/// it here, and records it once.
#[tokio::test(flavor = "current_thread")]
async fn a_final_refusal_is_recorded_after_a_failed_local_write() {
    let peer = Arc::new(StandIn {
        enabled: true,
        gone: true,
        ..Default::default()
    });
    let f = fixture_full(
        "refusal-write",
        None,
        FakeProvider::new("claudeAgent"),
        Some(peer.clone()),
    );
    let mut client = Client::open(&f.service, client(true)).await;
    let parent = launch_as_swamp(&mut client, "Parent", "hang", "full-access", "default").await;
    until_provider_turn(&f, &parent).await;
    let task = remote_task(&f, &parent, "first").await;
    let db = rusqlite::Connection::open(f.dir.join("engine.sqlite")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER refuse_result BEFORE INSERT ON events
           WHEN NEW.type = 'subagent.updated'
           BEGIN SELECT RAISE(ABORT, 'fixture write failure'); END;",
    )
    .unwrap();
    // The back-off between attempts runs on the paused clock.
    tokio::time::pause();
    let mut follow = std::pin::pin!(f.service.follow_for_test(&parent, &task));
    // A second call there means the first completion failed here and the follower went on.
    let retried = tokio::select! {
        () = &mut follow => false,
        () = peer.waiting.notified() => true,
    };
    db.execute_batch("DROP TRIGGER refuse_result").unwrap();
    if retried {
        peer.release.notify_one();
        follow.await;
    }
    let engine = &f.service.config.engine;
    assert!(engine.open_remote_tasks(10).await.unwrap().is_empty());
    let (row, results, wakes) = stored_task(&f, &parent, &task);
    assert_eq!(row["status"], "failed");
    assert!(
        row["result"].as_str().unwrap().contains("Thread gone"),
        "{row}"
    );
    assert_eq!(results, 1, "one result was recorded");
    assert_eq!(wakes, 1);
}

/// `RemoteDelegation.ts` `followGaveUp`: after repeated failures here the follower still
/// fails the task, retrying that last write with back-off until the store takes it.
#[tokio::test(flavor = "current_thread")]
async fn a_follower_past_its_defect_limit_still_records_the_task_once() {
    let peer = Arc::new(StandIn {
        enabled: true,
        gone: true,
        ..Default::default()
    });
    let f = fixture_full(
        "give-up-write",
        None,
        FakeProvider::new("claudeAgent"),
        Some(peer.clone()),
    );
    let mut client = Client::open(&f.service, client(true)).await;
    let parent = launch_as_swamp(&mut client, "Parent", "hang", "full-access", "default").await;
    until_provider_turn(&f, &parent).await;
    let task = remote_task(&f, &parent, "first").await;
    // Every read and write of the parent's rows fails until the table comes back.
    let db = rusqlite::Connection::open(f.dir.join("engine.sqlite")).unwrap();
    db.execute_batch("ALTER TABLE entities RENAME TO entities_away")
        .unwrap();
    tokio::time::pause();
    let mut follow = std::pin::pin!(f.service.follow_for_test(&parent, &task));
    let ended_while_broken = tokio::select! {
        () = &mut follow => true,
        () = tokio::time::sleep(std::time::Duration::from_secs(3600)) => false,
    };
    db.execute_batch("ALTER TABLE entities_away RENAME TO entities")
        .unwrap();
    if !ended_while_broken {
        follow.await;
    }
    let engine = &f.service.config.engine;
    assert!(engine.open_remote_tasks(10).await.unwrap().is_empty());
    let (row, results, wakes) = stored_task(&f, &parent, &task);
    assert_eq!(row["status"], "failed");
    assert!(
        row["result"]
            .as_str()
            .unwrap()
            .contains("failed repeatedly"),
        "{row}"
    );
    assert_eq!(results, 1);
    assert_eq!(wakes, 1);
}

/// `RemoteDelegation.ts`: followers run in a scope the server closes at shutdown. A follower
/// waiting out its back-off stops with the server and writes nothing afterwards, even once the
/// store works again; the task stays open for the next start.
#[tokio::test(flavor = "current_thread")]
async fn shutdown_stops_a_follower_in_its_back_off() {
    let peer = Arc::new(StandIn {
        enabled: true,
        gone: true,
        ..Default::default()
    });
    let f = fixture_full(
        "follower-shutdown",
        None,
        FakeProvider::new("claudeAgent"),
        Some(peer.clone()),
    );
    let mut client = Client::open(&f.service, client(true)).await;
    let parent = launch_as_swamp(&mut client, "Parent", "hang", "full-access", "default").await;
    until_provider_turn(&f, &parent).await;
    let task = remote_task(&f, &parent, "first").await;
    let db = rusqlite::Connection::open(f.dir.join("engine.sqlite")).unwrap();
    db.execute_batch("ALTER TABLE entities RENAME TO entities_away")
        .unwrap();
    tokio::time::pause();
    f.service.follow_remote_task(&parent, &task);
    // Past the defect limit, the follower waits out its back-off.
    tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
    f.service.stop_remote_tasks().await;
    db.execute_batch("ALTER TABLE entities_away RENAME TO entities")
        .unwrap();
    tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
    let (row, results, wakes) = stored_task(&f, &parent, &task);
    assert!(row["result"].is_null(), "{row}");
    assert_eq!((results, wakes), (0, 0));
    let engine = &f.service.config.engine;
    assert_eq!(
        engine.open_remote_tasks(10).await.unwrap(),
        vec![(parent.clone(), task.clone())]
    );
    // A follower asked for after the stop never starts.
    f.service.follow_remote_task(&parent, &task);
    tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
    assert_eq!(stored_task(&f, &parent, &task).1, 0);
}

/// A completion already handed to the engine when the server stops is not dropped half way:
/// the stop waits until it committed, so the task keeps its one result and its parent's wake.
#[tokio::test(flavor = "current_thread")]
async fn shutdown_drains_a_completion_already_submitted() {
    let peer = Arc::new(StandIn {
        enabled: true,
        gone: true,
        hold_first: true,
        ..Default::default()
    });
    let f = fixture_full(
        "follower-drain",
        None,
        FakeProvider::new("claudeAgent"),
        Some(peer.clone()),
    );
    let mut client = Client::open(&f.service, client(true)).await;
    let parent = launch_as_swamp(&mut client, "Parent", "hang", "full-access", "default").await;
    until_provider_turn(&f, &parent).await;
    let task = remote_task(&f, &parent, "first").await;
    let hold = Arc::new(crate::remote_tasks::WriteHold::default());
    *crate::lock(&f.service.remote.hold) = Some(hold.clone());
    f.service.follow_remote_task(&parent, &task);
    peer.waiting.notified().await;
    peer.release.notify_one();
    // The follower has handed its completion over; the engine has not taken it yet.
    hold.entered.notified().await;
    let mut stop = std::pin::pin!(f.service.stop_remote_tasks());
    let pending =
        std::future::poll_fn(|cx| std::task::Poll::Ready(stop.as_mut().poll(cx).is_pending()))
            .await;
    assert!(pending, "the stop waits for the write it was handed");
    hold.release.notify_one();
    stop.await;
    let (row, results, wakes) = stored_task(&f, &parent, &task);
    assert!(!row["result"].is_null(), "{row}");
    assert_eq!((results, wakes), (1, 1));
}

#[tokio::test(flavor = "current_thread")]
async fn attach_subagent_registers_existing_remote_thread_and_is_idempotent() {
    let peers = Arc::new(StandIn {
        enabled: true,
        read: Mutex::new(Some(remote_read("first"))),
        ..StandIn::default()
    });
    let f = fixture_full(
        "peers-attach-subagent",
        None,
        FakeProvider::new("claudeAgent"),
        Some(peers.clone()),
    );
    let mut swamp = Client::open(&f.service, client(true)).await;
    let parent = launch_as_swamp(&mut swamp, "Parent", "hang", "auto", "default").await;
    until_provider_turn(&f, &parent).await;
    let caller = agent_of(&f, &parent);
    let mut agent = Client::open(&f.service, caller.clone()).await;
    let mut concurrent = Client::open(&f.service, caller).await;

    // Rejects the local environment id.
    let local_err = agent
        .request(
            "tools/call",
            json!({
                "name": "attach_subagent",
                "arguments": {
                    "environmentId": f.service.config.environment_id,
                    "threadId": "thread-local",
                },
            }),
        )
        .await;
    assert_eq!(local_err["result"]["isError"], true, "{local_err}");

    // Attaches an existing remote thread without launching a new one.
    let args = json!({"environmentId": "env-peer", "threadId": "thread-4225"});
    let (first, replay) = tokio::join!(
        agent.ok("attach_subagent", args.clone()),
        concurrent.ok("attach_subagent", args),
    );
    assert_eq!(first["taskId"], replay["taskId"]);
    let task_id = first["taskId"].as_str().expect("taskId").to_owned();
    assert_eq!(first["remoteChild"]["threadId"], "thread-4225");
    assert_eq!(first["remoteChild"]["environmentId"], "env-peer");

    // Re-attaching the same open remote thread is idempotent.
    let second = agent
        .ok(
            "attach_subagent",
            json!({
                "environmentId": "env-peer",
                "threadId": "thread-4225",
            }),
        )
        .await;
    assert_eq!(second["taskId"], task_id);

    {
        let calls = crate::lock(&peers.calls);
        assert!(
            calls
                .iter()
                .filter(|call| call.tool == "conn_thread_accept_attachment"
                    && call
                        .sender
                        .as_ref()
                        .is_some_and(|sender| sender.thread_id == parent))
                .count()
                == 3,
            "each attach confirms the parent on the remote server, including retries"
        );
        assert!(
            !calls.iter().any(|call| call.tool == "conn_thread_launch"),
            "never launches a new thread"
        );
    }

    let all_rows = f
        .service
        .config
        .engine
        .subagent_rows(&parent)
        .await
        .unwrap();
    let rows: Vec<&Value> = all_rows
        .iter()
        .filter(|row| row["remoteChild"]["threadId"] == "thread-4225")
        .collect();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["title"], "Remote spike");
    assert_eq!(rows[0]["remoteChild"]["runId"], "first");
    assert_eq!(rows[0]["providerInstanceId"], "peer-codex");
    assert_eq!(rows[0]["model"], "gpt-6-astra");
    let normalized = agent
        .ok(
            "attach_subagent",
            json!({
                "environmentId": "env-peer", "threadId": "short-id", "clientRequestId": "different",
            }),
        )
        .await;
    assert_eq!(normalized["taskId"], task_id);
    assert_eq!(
        f.service
            .config
            .engine
            .subagent_rows(&parent)
            .await
            .unwrap()
            .len(),
        1
    );
    peers.release.notify_waiters();
    f.service.stop_remote_tasks().await;
}

async fn attachment_fixture(name: &str, read: Value) -> (Fixture, Arc<StandIn>, String) {
    let peers = Arc::new(StandIn {
        enabled: true,
        read: Mutex::new(Some(read)),
        ..StandIn::default()
    });
    let f = fixture_full(
        name,
        None,
        FakeProvider::new("claudeAgent"),
        Some(peers.clone()),
    );
    let mut swamp = Client::open(&f.service, client(true)).await;
    let parent = launch_as_swamp(&mut swamp, "Parent", "hang", "auto", "default").await;
    until_provider_turn(&f, &parent).await;
    (f, peers, parent)
}

async fn finish_attachment(f: &Fixture, peers: &StandIn, parent: &str, task: &str) {
    tokio::time::timeout(Duration::from_secs(5), peers.waiting.notified())
        .await
        .unwrap();
    let caller = agent_of(f, parent);
    let cx = tools::Cx {
        service: &f.service,
        caller: &caller,
        origin: None,
    };
    peers.release.notify_one();
    assert!(
        !crate::remote_tasks::wait_for_result(&cx, parent, task, Duration::from_secs(5))
            .await
            .unwrap(),
        "the follower must finish"
    );
    let (row, results, wakes) = stored_task(f, parent, task);
    assert_eq!(row["status"], "completed", "{row}");
    assert_eq!(
        (results, wakes),
        (1, 1),
        "one completion and one parent wake"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn attach_subagent_records_a_new_task_for_a_later_run() {
    let (f, peers, parent) = attachment_fixture("attach-later-run", remote_read("first")).await;
    let mut agent = Client::open(&f.service, agent_of(&f, &parent)).await;
    let args = json!({"environmentId": "env-peer", "threadId": "thread-4225"});
    let first = agent.ok("attach_subagent", args.clone()).await;
    finish_attachment(&f, &peers, &parent, first["taskId"].as_str().unwrap()).await;
    *crate::lock(&peers.read) = Some(remote_read("second"));
    let second = agent.ok("attach_subagent", args.clone()).await;
    assert_ne!(first["taskId"], second["taskId"]);
    assert_eq!(
        stored_task(&f, &parent, second["taskId"].as_str().unwrap()).0["remoteChild"]["runId"],
        "second"
    );
    let replay = agent.ok("attach_subagent", args).await;
    assert_eq!(replay["taskId"], second["taskId"]);
    finish_attachment(&f, &peers, &parent, second["taskId"].as_str().unwrap()).await;
    assert_eq!(
        f.service
            .config
            .engine
            .subagent_rows(&parent)
            .await
            .unwrap()
            .len(),
        2
    );
    f.service.stop_remote_tasks().await;
}

#[tokio::test(flavor = "current_thread")]
async fn attach_subagent_completion_wakes_parent_and_send_records_a_follow_up() {
    for idle in [false, true] {
        let mut read = remote_read("first");
        if idle {
            read["thread"]["activeRunId"] = Value::Null;
            read["recentRuns"][0]["status"] = json!("completed");
        }
        let (f, peers, parent) =
            attachment_fixture(&format!("attach-follow-up-{idle}"), read).await;
        let mut agent = Client::open(&f.service, agent_of(&f, &parent)).await;
        let first = agent
            .ok(
                "attach_subagent",
                json!({
                    "environmentId": "env-peer", "threadId": "thread-4225",
                }),
            )
            .await;
        assert_eq!(
            stored_task(&f, &parent, first["taskId"].as_str().unwrap()).0["remoteChild"]["runId"]
                .is_null(),
            idle
        );
        finish_attachment(&f, &peers, &parent, first["taskId"].as_str().unwrap()).await;
        assert_eq!(
            stored_task(&f, &parent, first["taskId"].as_str().unwrap()).0["result"],
            "First report"
        );
        {
            let calls = crate::lock(&peers.calls);
            let wait = calls
                .iter()
                .find(|call| call.tool == "conn_thread_wait")
                .unwrap();
            assert_eq!(wait.arguments.contains_key("runId"), !idle);
        }
        *crate::lock(&peers.read) = Some(remote_read("second"));
        let sent = agent
            .ok(
                "conn_thread_send",
                json!({
                    "environmentId": "env-peer", "threadId": "thread-4225", "message": "Continue",
                }),
            )
            .await;
        let task = sent["taskId"]
            .as_str()
            .expect("send records a follow-up task");
        assert_ne!(sent["taskId"], first["taskId"]);
        finish_attachment(&f, &peers, &parent, task).await;
        let row = stored_task(&f, &parent, task).0;
        assert_eq!(row["remoteChild"]["runId"], "second");
        assert_eq!(row["providerInstanceId"], "peer-codex");
        assert_eq!(row["model"], "gpt-6-astra");
        assert_eq!(row["result"], "Second report");
        assert_eq!(
            f.service
                .config
                .engine
                .subagent_rows(&parent)
                .await
                .unwrap()
                .len(),
            2
        );
        f.service.stop_remote_tasks().await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn attach_subagent_idle_reattachment_has_a_fresh_key_and_metadata_fallbacks() {
    let mut read = remote_read("first");
    read["thread"]["activeRunId"] = Value::Null;
    read["thread"]["title"] = json!(" ");
    read["thread"]["providerInstanceId"] = json!("");
    read["thread"]["model"] = Value::Null;
    let (f, peers, parent) = attachment_fixture("attach-idle-key", read).await;
    let mut agent = Client::open(&f.service, agent_of(&f, &parent)).await;
    let args = json!({"environmentId": "env-peer", "threadId": "thread-4225"});
    let first = agent.ok("attach_subagent", args.clone()).await;
    finish_attachment(&f, &peers, &parent, first["taskId"].as_str().unwrap()).await;
    let row = stored_task(&f, &parent, first["taskId"].as_str().unwrap()).0;
    assert_eq!(row["title"], "thread-4225");
    assert_eq!(row["providerInstanceId"], "remote");
    assert_eq!(row["model"], "remote");
    let second = agent.ok("attach_subagent", args).await;
    assert_ne!(second["taskId"], first["taskId"]);
    f.service.stop_remote_tasks().await;
}

#[tokio::test(flavor = "current_thread")]
async fn attach_subagent_does_not_hide_write_failure_behind_a_finished_task() {
    let (f, peers, parent) = attachment_fixture("attach-write-failure", remote_read("first")).await;
    let mut agent = Client::open(&f.service, agent_of(&f, &parent)).await;
    let args = json!({"environmentId": "env-peer", "threadId": "thread-4225"});
    let first = agent.ok("attach_subagent", args.clone()).await;
    finish_attachment(&f, &peers, &parent, first["taskId"].as_str().unwrap()).await;
    *crate::lock(&peers.read) = Some(remote_read("second"));
    let db = rusqlite::Connection::open(f.dir.join("engine.sqlite")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER refuse_attachment BEFORE INSERT ON events
        WHEN NEW.type = 'subagent.updated'
        BEGIN SELECT RAISE(ABORT, 'fixture write failure'); END;",
    )
    .unwrap();
    let (code, _) = agent.failure("attach_subagent", args).await;
    assert_eq!(code, "orchestration_error");
    assert_eq!(
        f.service
            .config
            .engine
            .subagent_rows(&parent)
            .await
            .unwrap()
            .len(),
        1
    );
    db.execute_batch("DROP TRIGGER refuse_attachment").unwrap();
    f.service.stop_remote_tasks().await;
}

#[tokio::test(flavor = "current_thread")]
async fn attach_subagent_is_hidden_from_outside_clients_and_links_off_refuse_remote_threads() {
    for enabled in [false, true] {
        let f = fixture_full(
            &format!("attach-visible-{enabled}"),
            None,
            FakeProvider::new("claudeAgent"),
            Some(Arc::new(StandIn {
                enabled,
                ..StandIn::default()
            })),
        );
        let args = json!({"environmentId": "env-peer", "threadId": "thread-4225"});
        let mut outside = Client::open(&f.service, client(true)).await;
        let list = outside.request("tools/list", json!({})).await;
        assert!(
            !list["result"]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| matches!(
                    tool["name"].as_str(),
                    Some("attach_subagent" | "detach_subagent")
                ))
        );
        not_offered(&mut outside, "attach_subagent", args.clone()).await;
        not_offered(&mut outside, "detach_subagent", json!({"threadId": "t"})).await;
        let parent = launch_as_swamp(&mut outside, "Parent", "hang", "auto", "default").await;
        until_provider_turn(&f, &parent).await;
        let mut agent = Client::open(&f.service, agent_of(&f, &parent)).await;
        let list = agent.request("tools/list", json!({})).await;
        // Offered with links off too: it adopts threads on this server.
        assert!(
            list["result"]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|tool| tool["name"] == "attach_subagent")
        );
        if !enabled {
            let (code, message) = agent.failure("attach_subagent", args).await;
            assert_eq!(code, "capability_denied", "{message}");
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn attach_subagent_refuses_fenced_callers_even_with_an_open_attachment() {
    for existing in [false, true] {
        let peers = Arc::new(StandIn {
            enabled: true,
            ..StandIn::default()
        });
        let f = fixture_full(
            &format!("attach-fenced-{existing}"),
            None,
            FakeProvider::new("claudeAgent"),
            Some(peers.clone()),
        );
        let mut link = Client::open(&f.service, linked("auto")).await;
        let started = link
            .ok(
                "conn_thread_launch",
                json!({
                    "projectId": project_id(), "title": "Linked", "message": "hang",
                    "modelSelection": {"instanceId": "claudeAgent", "model": "claude-haiku-5-5"},
                }),
            )
            .await;
        let parent = started["threadId"].as_str().unwrap();
        until_provider_turn(&f, parent).await;
        if existing {
            remote_task(&f, parent, "first").await;
        }
        let mut agent = Client::open(&f.service, agent_of(&f, parent)).await;
        let (code, message) = agent
            .failure(
                "attach_subagent",
                json!({
                    "environmentId": "env-peer", "threadId": "shared",
                }),
            )
            .await;
        assert_eq!(code, "capability_denied");
        assert!(
            message.contains("use this environment's links"),
            "{message}"
        );
        assert!(crate::lock(&peers.calls).is_empty());
    }
}

#[tokio::test(flavor = "current_thread")]
async fn attach_subagent_propagates_a_missing_remote_thread() {
    let peers = Arc::new(StandIn {
        enabled: true,
        gone: true,
        ..StandIn::default()
    });
    let f = fixture_full(
        "attach-missing",
        None,
        FakeProvider::new("claudeAgent"),
        Some(peers),
    );
    let mut swamp = Client::open(&f.service, client(true)).await;
    let parent = launch_as_swamp(&mut swamp, "Parent", "hang", "auto", "default").await;
    until_provider_turn(&f, &parent).await;
    let mut agent = Client::open(&f.service, agent_of(&f, &parent)).await;
    let (code, message) = agent
        .failure(
            "attach_subagent",
            json!({
                "environmentId": "env-peer", "threadId": "missing",
            }),
        )
        .await;
    assert_eq!(code, "thread_not_found");
    assert!(message.starts_with("Thread gone"), "{message}");
    assert!(
        f.service
            .config
            .engine
            .subagent_rows(&parent)
            .await
            .unwrap()
            .is_empty()
    );
}

/// The parent's messages that wake it for a request of its remote task `task`, and the
/// status of each one's queued run.
async fn remote_request_wakes(f: &Fixture, parent: &str, task: &str) -> Vec<(Value, Value)> {
    let projection = f
        .service
        .config
        .engine
        .get_thread_projection(parent.into())
        .await
        .unwrap();
    let prefix = format!("message:delegated-task-remote-request:{parent}:{task}:");
    projection["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["id"].as_str().is_some_and(|id| id.starts_with(&prefix)))
        .map(|m| {
            let run = projection["runs"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["userMessageId"] == m["id"])
                .map_or(Value::Null, |r| r["status"].clone());
            (m.clone(), run)
        })
        .collect()
}

async fn report_pending(f: &Fixture, parent: &str, task: &str, id: &str, request: Value) {
    f.service
        .config
        .engine
        .remote_task(json!({
            "type": "delegated_task.remote.pending", "commandId": id, "threadId": parent,
            "parentThreadId": parent, "taskId": task, "request": request,
        }))
        .await
        .unwrap();
}

/// A remote child that asks a question or waits on an approval wakes its parent here once,
/// and `task_status` shows it. The request clearing there cancels the queued wake; the task
/// settling cancels one still queued.
#[tokio::test(flavor = "current_thread")]
async fn a_remote_childs_question_or_approval_wakes_its_parent_once() {
    for kind in ["user_input", "command"] {
        let mut read = remote_read("first");
        read["thread"]["pendingRequests"] = json!([{"requestId": "request-1", "kind": kind}]);
        let (f, peers, parent) = attachment_fixture(&format!("remote-request-{kind}"), read).await;
        let task = remote_task(&f, &parent, "first").await;
        let follow = f.service.follow_for_test(&parent, &task);
        let check = async {
            // The follower records the request before it waits there.
            tokio::time::timeout(Duration::from_secs(5), peers.waiting.notified())
                .await
                .unwrap();
            let (row, _, _) = stored_task(&f, &parent, &task);
            assert_eq!(
                row["remoteChild"]["pendingRequest"],
                json!({"requestId": "request-1", "kind": kind})
            );
            let wakes = remote_request_wakes(&f, &parent, &task).await;
            assert_eq!(wakes.len(), 1, "{kind}");
            assert_eq!(wakes[0].1, "queued");
            let text = wakes[0].0["text"].as_str().unwrap();
            assert!(
                text.contains("[Remote spike](conn://thread/env-peer/shared)")
                    || text.contains("conn://thread/env-peer/shared"),
                "{text}"
            );
            if kind == "user_input" {
                assert!(text.contains("conn_pending_request action read, environmentId env-peer, threadId shared, and requestId request-1."), "{text}");
                assert_eq!(
                    wakes[0].0["notification"]["summary"],
                    "Delegated task \"first\" has a question"
                );
            } else {
                assert!(
                    text.contains("blocked on a command approval in the linked environment Peer"),
                    "{text}"
                );
                assert_eq!(
                    wakes[0].0["notification"]["summary"],
                    "Delegated task \"first\" needs an approval"
                );
            }

            let mut agent = Client::open(&f.service, agent_of(&f, &parent)).await;
            let status = agent.ok("task_status", json!({"taskId": task})).await;
            if kind == "user_input" {
                assert_eq!(status["hasPendingQuestion"], true, "{status}");
                assert!(status["pendingApproval"].is_null(), "{status}");
            } else {
                assert_eq!(status["hasPendingQuestion"], false, "{status}");
                assert_eq!(
                    status["pendingApproval"],
                    json!({"requestId": "request-1", "kind": kind, "runId": "first"})
                );
            }

            // The same request reported again wakes nobody again.
            report_pending(
                &f,
                &parent,
                &task,
                "again",
                json!({"requestId": "request-1", "kind": kind}),
            )
            .await;
            assert_eq!(remote_request_wakes(&f, &parent, &task).await.len(), 1);

            if kind == "user_input" {
                // Answered there: the next step reports no request, which cancels the wake.
                report_pending(&f, &parent, &task, "answered", Value::Null).await;
                let wakes = remote_request_wakes(&f, &parent, &task).await;
                assert_eq!(wakes[0].1, "cancelled");
                let status = agent.ok("task_status", json!({"taskId": task})).await;
                assert_eq!(status["hasPendingQuestion"], false, "{status}");
            }
            peers.release.notify_one();
        };
        tokio::join!(follow, check);
        let (row, results, _) = stored_task(&f, &parent, &task);
        assert_eq!(row["status"], "completed", "{row}");
        assert_eq!(results, 1);
        // Settling cancels a wake still queued.
        let wakes = remote_request_wakes(&f, &parent, &task).await;
        assert_eq!(wakes.len(), 1);
        assert_eq!(wakes[0].1, "cancelled", "{kind}");
        f.service.stop_remote_tasks().await;
    }
}

/// A blocking `delegate_task` wait on a remote task returns when its thread there asks.
#[tokio::test(flavor = "current_thread")]
async fn a_blocking_wait_on_a_remote_task_ends_on_its_question() {
    let (f, _peers, parent) = attachment_fixture("remote-request-wait", remote_read("first")).await;
    let task = remote_task(&f, &parent, "first").await;
    let caller = agent_of(&f, &parent);
    let cx = tools::Cx {
        service: &f.service,
        caller: &caller,
        origin: None,
    };
    let wait = crate::remote_tasks::wait_for_result(&cx, &parent, &task, Duration::from_secs(5));
    let ask = report_pending(
        &f,
        &parent,
        &task,
        "asked",
        json!({"requestId": "request-1", "kind": "user_input"}),
    );
    let (timed_out, ()) = tokio::join!(wait, ask);
    assert!(!timed_out.unwrap(), "the question ends the wait");
}

/// The parent answering its remote child's question through `conn_pending_request` clears it
/// here at once: the queued wake is cancelled and `task_status` shows no question, without
/// waiting for the follower's next step.
#[tokio::test(flavor = "current_thread")]
async fn answering_a_remote_childs_question_cancels_its_wake() {
    let mut read = remote_read("first");
    read["thread"]["pendingRequests"] = json!([{"requestId": "request-1", "kind": "user_input"}]);
    let (f, peers, parent) = attachment_fixture("remote-request-answered", read).await;
    let task = remote_task(&f, &parent, "first").await;
    let follow = f.service.follow_for_test(&parent, &task);
    let check = async {
        tokio::time::timeout(Duration::from_secs(5), peers.waiting.notified())
            .await
            .unwrap();
        let wakes = remote_request_wakes(&f, &parent, &task).await;
        assert_eq!(wakes.len(), 1);
        assert_eq!(wakes[0].1, "queued");

        let mut agent = Client::open(&f.service, agent_of(&f, &parent)).await;
        // Another request id on the same thread leaves the question as it is.
        agent
            .ok(
                "conn_pending_request",
                json!({"action": "respond", "environmentId": "env-peer", "threadId": "shared",
                    "requestId": "request-0", "answers": {"q": "a"}}),
            )
            .await;
        let status = agent.ok("task_status", json!({"taskId": task})).await;
        assert_eq!(status["hasPendingQuestion"], true, "{status}");
        assert_eq!(
            remote_request_wakes(&f, &parent, &task).await[0].1,
            "queued"
        );

        agent
            .ok(
                "conn_pending_request",
                json!({"action": "respond", "environmentId": "env-peer", "threadId": "shared",
                    "requestId": "request-1", "answers": {"q": "a"}}),
            )
            .await;
        assert!(
            crate::lock(&peers.calls)
                .iter()
                .any(|call| call.tool == "conn_pending_request"
                    && call.arguments["requestId"] == "request-1"),
            "the answer goes there"
        );
        let wakes = remote_request_wakes(&f, &parent, &task).await;
        assert_eq!(wakes.len(), 1);
        assert_eq!(wakes[0].1, "cancelled");
        let status = agent.ok("task_status", json!({"taskId": task})).await;
        assert_eq!(status["hasPendingQuestion"], false, "{status}");
        let (row, _, _) = stored_task(&f, &parent, &task);
        assert!(row["remoteChild"]["pendingRequest"].is_null(), "{row}");
        peers.release.notify_one();
    };
    tokio::join!(follow, check);
    f.service.stop_remote_tasks().await;
}
