//! Session replays: a stand-in SDK host (`testdata/stub-host.mjs`) plays the SDK updates T3's
//! adapter tests feed its runner (`packages/provider-cursor/src/server/adapter.test.ts`), and
//! the session's events and the commands it sent are compared with what T3's adapter emits
//! and sends for the same input.

use std::path::{Path, PathBuf};
use std::time::Duration;

use conn_contract::{from_json, to_json};
use conn_provider::{
    EnsureThreadInput, InterruptInput, OpenSessionInput, Provider, ProviderEvent, Session,
    TurnInput, TurnMessage,
};
use conn_provider_support::sdk_host::HelperCommand;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::{CursorConfig, CursorProvider, Texts, cursor_host};

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn scratch(name: &str) -> Scratch {
    let dir =
        std::env::temp_dir().join(format!("conn-cursor-replay-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    Scratch(dir)
}

fn node_available() -> bool {
    std::process::Command::new("node")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

const NOW: &str = "2026-12-08T00:00:00.000Z";

fn texts() -> Texts {
    Texts {
        orchestration: "\n\n## Conn orchestration\n\nRules.\n".into(),
        device: "## Conn devices\n\nUse them.".into(),
    }
}

fn provider(dir: &Path, fixture: Value) -> CursorProvider {
    let fixture_path = dir.join("fixture.json");
    std::fs::write(&fixture_path, fixture.to_string()).unwrap();
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/stub-host.mjs");
    let helper = cursor_host(HelperCommand {
        program: "node".into(),
        args: vec![
            script.to_string_lossy().into_owned(),
            fixture_path.to_string_lossy().into_owned(),
            dir.join("host.log").to_string_lossy().into_owned(),
        ],
    });
    let entry = json!({
        "driver": "cursor", "enabled": true,
        "environment": [{"name": "CURSOR_API_KEY", "value": "test-key", "sensitive": true}],
    });
    CursorProvider::for_instance(
        "cursor".into(),
        CursorConfig {
            helper: HelperCommand::from_path("/unused"),
            attachments_dir: None,
            texts: texts(),
            status_probe: false,
        },
        Some(&entry),
        &helper,
    )
}

/// The commands the session sent to the host.
fn host_log(dir: &Path) -> Vec<Value> {
    std::fs::read_to_string(dir.join("host.log"))
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn sends(dir: &Path) -> Vec<Value> {
    host_log(dir)
        .into_iter()
        .filter(|c| c["t"] == "call" && c["method"] == "send")
        .map(|c| c["args"][0].clone())
        .collect()
}

fn policy(mode: &str) -> conn_provider::RuntimePolicy {
    from_json(json!({"runtimeMode": mode, "interactionMode": "default", "cwd": "/tmp/cursor-ws"}))
        .unwrap()
}

fn selection() -> conn_contract::ModelSelection {
    from_json(json!({"instanceId": "cursor", "model": "composer-2.5"})).unwrap()
}

fn mcp() -> Vec<conn_provider::McpServer> {
    vec![conn_provider::McpServer {
        name: "conn".into(),
        url: "http://127.0.0.1:43123/mcp".into(),
        headers: vec![(
            "Authorization".into(),
            "Bearer synthetic-cursor-token".into(),
        )],
        device_tools: false,
    }]
}

async fn open(
    provider: &CursorProvider,
    servers: Vec<conn_provider::McpServer>,
) -> (Box<dyn Session>, mpsc::Receiver<ProviderEvent>) {
    let opened = provider
        .open_session(OpenSessionInput {
            thread_id: "thread-1".into(),
            provider_session_id: "cursor-session".into(),
            model_selection: selection(),
            runtime_policy: policy("full-access"),
            resume_from_session: None,
            mcp_servers: servers,
            host: None,
        })
        .await
        .unwrap();
    (opened.session, opened.events)
}

fn app_thread() -> conn_contract::AppThread {
    from_json(json!({
        "createdBy": "user", "creationSource": "web", "id": "thread-1", "projectId": "p1",
        "title": "Cursor lifecycle", "providerInstanceId": "cursor",
        "modelSelection": {"instanceId": "cursor", "model": "composer-2.5"},
        "runtimeMode": "full-access", "interactionMode": "default", "branch": null,
        "worktreePath": null, "activeProviderThreadId": null,
        "lineage": {"parentThreadId": null, "relationshipToParent": null, "rootThreadId": "thread-1"},
        "forkedFrom": null, "createdAt": NOW, "updatedAt": NOW, "archivedAt": null,
    }))
    .unwrap()
}

fn turn(thread: &conn_contract::ProviderThread, ordinal: u32, text: &str) -> TurnInput {
    TurnInput {
        app_thread: app_thread(),
        thread_id: "thread-1".into(),
        run_id: format!("run-{ordinal}").into(),
        run_ordinal: ordinal,
        native_thread_has_turns: Some(ordinal > 1),
        provider_turn_ordinal: ordinal,
        restart_continuation_of_run_id: None,
        attempt_id: format!("attempt-{ordinal}").into(),
        root_node_id: format!("root-{ordinal}").into(),
        provider_thread: thread.clone(),
        message: TurnMessage::user(format!("message-{ordinal}").into(), text.into(), vec![]),
        model_selection: selection(),
        runtime_policy: policy("full-access"),
        app_context: vec![],
    }
}

async fn ensure(session: &dyn Session) -> conn_contract::ProviderThread {
    session
        .ensure_thread(EnsureThreadInput {
            thread_id: "thread-1".into(),
            title: None,
            model_selection: selection(),
            runtime_policy: policy("full-access"),
            existing_provider_thread: None,
        })
        .await
        .unwrap()
}

/// Events up to and with the next terminal, as JSON.
async fn until_terminal(events: &mut mpsc::Receiver<ProviderEvent>) -> Vec<Value> {
    let mut out = Vec::new();
    loop {
        let event = tokio::time::timeout(Duration::from_secs(20), events.recv())
            .await
            .expect("a terminal within 20 s")
            .expect("the event stream stays open");
        let value = serde_json::to_value(&event).unwrap();
        let done = value["type"] == "turn.terminal";
        out.push(value);
        if done {
            return out;
        }
    }
}

fn last<'a>(events: &'a [Value], kind: &str, pick: impl Fn(&Value) -> bool) -> Option<&'a Value> {
    events.iter().rev().find(|e| e["type"] == kind && pick(e))
}

fn task_tool(model: Option<&str>) -> Value {
    let mut args = json!({"description": "Review", "prompt": "Review the code.", "subagentType": {"kind": "unspecified"}, "agentId": "cursor-task-agent", "mode": "unspecified"});
    if let Some(model) = model {
        args["model"] = json!(model);
    }
    json!({"type": "task", "args": args})
}

/// T3's "projects Cursor tasks and unfinished tools", for each run status.
fn lifecycle_fixture(status: &str, model: Option<&str>) -> Value {
    let task = |kind: &str| json!({"type": kind, "modelCallId": "model-call", "callId": "task-call", "toolCall": task_tool(model)});
    let read = |kind: &str, call: &str, path: &str, result: Option<Value>| {
        let mut tool = json!({"type": "read", "args": {"path": path}});
        if let Some(result) = result {
            tool["result"] = result;
        }
        json!({"type": kind, "modelCallId": "native-model-call", "callId": call, "toolCall": tool})
    };
    json!({
        "agentId": "native-cursor-lifecycle",
        "runs": [{
            "runId": "native-cursor-run",
            // Recorded tasks stream partial args before start, then end without completion.
            "early": [task("partial-tool-call"), task("tool-call-started")],
            "updates": [
                read("tool-call-started", "read-secret", "secret.txt", None),
                read("tool-call-started", "read-open", "open.txt", None),
                read("tool-call-completed", "read-open", "open.txt", Some(json!({"status": "success", "value": {"fileSize": 3, "content": "ok\n", "totalLines": 1}}))),
                {"type": "tool-call-completed", "modelCallId": "native-model-call", "callId": "shell-exit-1", "toolCall": {
                    "type": "shell", "args": {"command": "vp test"},
                    "result": {"status": "success", "value": {"exitCode": 1, "signal": "", "stdout": "", "stderr": "1 failed", "executionTime": 1}},
                }},
            ],
            "result": {"id": "native-cursor-run", "requestId": "native-request", "status": status, "model": {"id": "composer-2.5"}, "durationMs": 1},
        }],
    })
}

#[tokio::test(flavor = "current_thread")]
async fn tasks_and_unfinished_tools_follow_t3_for_each_run_status() {
    if !node_available() {
        eprintln!("skipped: no node");
        return;
    }
    for (status, model, subagent, unfinished) in [
        ("finished", None, "idle", "interrupted"),
        (
            "cancelled",
            Some("claude-opus-4-6"),
            "cancelled",
            "cancelled",
        ),
        ("error", Some("custom-fable"), "failed", "failed"),
    ] {
        let dir = scratch(&format!("lifecycle-{status}"));
        let provider = provider(&dir.0, lifecycle_fixture(status, model));
        let (session, mut events) = open(&provider, mcp()).await;
        let thread = ensure(session.as_ref()).await;
        assert_eq!(
            to_json(&thread)["nativeMetadata"]["cursorStoreCwd"],
            "/tmp/cursor-ws"
        );
        assert_eq!(
            thread.id.as_str(),
            "provider-thread:provider:cursor:native-thread:native-cursor-lifecycle"
        );
        session
            .start_turn(turn(&thread, 1, "Review the code."))
            .await
            .unwrap();
        let events = until_terminal(&mut events).await;

        let subagents: Vec<&Value> = events
            .iter()
            .filter(|e| e["type"] == "subagent.updated")
            .collect();
        assert_eq!(subagents[0]["subagent"]["status"], "running", "{status}");
        assert_eq!(subagents[0]["subagent"]["model"], json!(model), "{status}");
        let final_subagent = &subagents.last().unwrap()["subagent"];
        assert_eq!(final_subagent["status"], subagent, "{status}");
        assert!(!final_subagent["completedAt"].is_null());

        let read = |title: &str| {
            last(&events, "turn_item.updated", |e| {
                e["turnItem"]["title"] == title
            })
            .unwrap()["turnItem"]
                .clone()
        };
        assert_eq!(read("Read secret.txt")["status"], unfinished, "{status}");
        assert!(read("Read secret.txt").get("output").is_none());
        assert_eq!(read("Read open.txt")["status"], "completed");
        assert_eq!(
            read("Read open.txt")["output"],
            json!({"fileSize": 3, "content": "ok\n", "totalLines": 1})
        );
        let node = |native: &str| {
            last(&events, "node.updated", |e| {
                e["node"]["kind"] == "tool_call" && e["node"]["nativeItemRef"]["nativeId"] == native
            })
            .unwrap()["node"]["status"]
                .clone()
        };
        assert_eq!(node("read-secret"), unfinished, "{status}");
        assert_eq!(node("read-open"), "completed");
        assert_eq!(node("shell-exit-1"), "failed");

        let terminal = events.last().unwrap();
        let expected = match status {
            "finished" => "completed",
            "cancelled" => "cancelled",
            _ => "failed",
        };
        assert_eq!(terminal["status"], expected);
        // The child thread exists, with the task's prompt as its user message.
        assert!(
            events
                .iter()
                .any(|e| e["type"] == "app_thread.created" && e["appThread"]["title"] == "Review")
        );

        // What reached the SDK: the agent options and the run's send options.
        let open = host_log(&dir.0)
            .into_iter()
            .find(|c| c["t"] == "open")
            .unwrap();
        assert_eq!(open["driver"], "cursor");
        assert_eq!(open["operation"], "create");
        assert_eq!(
            open["options"],
            json!({
                "model": {"id": "composer-2.5"}, "name": "T3 Code thread-1", "mode": "agent", "apiKey": "test-key",
                "local": {"cwd": "/tmp/cursor-ws", "autoReview": false, "settingSources": ["project", "user", "team", "mdm", "plugins"], "sandboxOptions": {"enabled": false}, "enableAgentRetries": true},
            })
        );
        let send = &sends(&dir.0)[0];
        assert_eq!(
            send["options"]["mcpServers"],
            json!({"conn": {"type": "http", "url": "http://127.0.0.1:43123/mcp", "headers": {"Authorization": "Bearer synthetic-cursor-token"}}})
        );
        assert_eq!(send["summarize"], false);
        assert_eq!(send["resume"], false);
        assert_eq!(send["listenBackgroundShells"], true);
        session.close().await;
    }
}

/// T3's "fails standalone SDK transport diagnostics and compacts with SDK summarize".
#[tokio::test(flavor = "current_thread")]
async fn a_transport_dump_fails_the_turn_and_compress_summarizes() {
    if !node_available() {
        return;
    }
    let dir = scratch("transport");
    let provider = provider(
        &dir.0,
        json!({
            "agentId": "agent-t",
            "runs": [
                {"runId": "r1", "updates": [
                    {"type": "text-delta", "text": "Error: ConnectError: [unavailable] read ECONNRESET"},
                    {"type": "turn-ended"},
                ], "result": {"id": "r1", "status": "finished"}},
                {"runId": "r2", "updates": [{"type": "summary-completed"}], "result": {"id": "r2", "status": "finished", "result": "Summary text"}},
            ],
        }),
    );
    let (session, mut events) = open(&provider, vec![]).await;
    let thread = ensure(session.as_ref()).await;
    session.start_turn(turn(&thread, 1, "hello")).await.unwrap();
    let first = until_terminal(&mut events).await;
    let terminal = first.last().unwrap();
    assert_eq!(terminal["status"], "failed");
    assert_eq!(terminal["failure"]["class"], "transport_error");
    assert_eq!(
        terminal["failure"]["message"],
        "Error: ConnectError: [unavailable] read ECONNRESET"
    );

    session
        .start_turn(turn(&thread, 2, "/compress"))
        .await
        .unwrap();
    let second = until_terminal(&mut events).await;
    assert_eq!(second.last().unwrap()["status"], "completed");
    // A summarize run's result is the summary, not an answer.
    assert!(!second.iter().any(|e| e["type"] == "message.updated"));
    let sends = sends(&dir.0);
    assert_eq!(sends[1]["summarize"], true);
    assert_eq!(sends[1]["message"], "/compress");
    session.close().await;
}

/// T3's "sends T3 instructions to each Cursor conversation that lacks them": the first turn
/// carries the orchestration text, the background-wait text and the runtime notes; the next
/// turn on the same conversation carries none of them.
#[tokio::test(flavor = "current_thread")]
async fn instructions_go_once_per_conversation() {
    if !node_available() {
        return;
    }
    let dir = scratch("instructions");
    let done = |id: &str| json!({"runId": id, "updates": [{"type": "text-delta", "text": "ok"}, {"type": "turn-ended", "usage": {"inputTokens": 10, "outputTokens": 2, "cacheReadTokens": 4, "cacheWriteTokens": 1}}], "result": {"id": id, "status": "finished"}});
    let provider = provider(
        &dir.0,
        json!({"agentId": "agent-i", "runs": [done("r1"), done("r2")], "contextUsage": {"usedTokens": 1200, "maxTokens": 200000}}),
    );
    let (session, mut events) = open(&provider, mcp()).await;
    let thread = ensure(session.as_ref()).await;
    session.start_turn(turn(&thread, 1, "first")).await.unwrap();
    let first = until_terminal(&mut events).await;
    session
        .start_turn(turn(&thread, 2, "second"))
        .await
        .unwrap();
    until_terminal(&mut events).await;
    let sends = sends(&dir.0);
    let first_text = sends[0]["message"].as_str().unwrap();
    assert!(first_text.starts_with("<conn_orchestration_instructions>## Conn orchestration\n\nRules.\n\nTo wait for a background shell"));
    assert!(first_text.contains("</conn_orchestration_instructions>\n\n<user_request>\nfirst\n</user_request>\n\n<runtime_info>"));
    assert!(first_text.contains("through the Cursor harness, as composer-2.5."));
    assert_eq!(sends[1]["message"], "second");

    // Usage: the billed totals and the checkpoint's context fill.
    let turn = last(&first, "provider_turn.updated", |e| {
        e["providerTurn"]["status"] == "completed"
    })
    .unwrap();
    assert_eq!(
        turn["providerTurn"]["turnTokenUsage"],
        json!({
            "usageScope": "main_agent", "usageStatus": "complete", "inputTokens": 10,
            "cachedInputTokens": 4, "cacheCreationTokens": 1, "outputTokens": 2, "hasSubagents": false,
        })
    );
    assert_eq!(turn["providerTurn"]["tokenUsage"]["usedTokens"], 1200);
    assert_eq!(turn["providerTurn"]["tokenUsage"]["maxTokens"], 200000);
    assert_eq!(turn["providerTurn"]["nativeTurnRef"]["nativeId"], "r1");
    let message = last(&first, "message.updated", |_| true).unwrap();
    assert_eq!(message["message"]["text"], "ok");
    assert_eq!(message["message"]["streaming"], false);
    session.close().await;
}

/// T3's "carries a dropped prompt forward": a Stop before the run checkpointed ends the turn
/// interrupted, and the next message carries the stopped request.
#[tokio::test(flavor = "current_thread")]
async fn a_stopped_unsaved_request_is_carried_forward() {
    if !node_available() {
        return;
    }
    let dir = scratch("interrupt");
    let provider = provider(
        &dir.0,
        json!({
            "agentId": "agent-s",
            "runs": [
                {"runId": "r1", "updates": [{"type": "thinking-delta", "text": "Thinking"}], "checkpointed": false},
                {"runId": "r2", "updates": [{"type": "text-delta", "text": "done"}], "result": {"id": "r2", "status": "finished"}},
            ],
        }),
    );
    let (session, mut events) = open(&provider, vec![]).await;
    let thread = ensure(session.as_ref()).await;
    session
        .start_turn(turn(&thread, 1, "Build the thing"))
        .await
        .unwrap();
    // Wait for the reasoning row, then Stop.
    loop {
        let event = serde_json::to_value(events.recv().await.unwrap()).unwrap();
        if event["type"] == "turn_item.updated" && event["turnItem"]["type"] == "reasoning" {
            break;
        }
    }
    session
        .interrupt_turn(InterruptInput {
            provider_thread: thread.clone(),
            provider_turn_id: "provider-turn:provider:cursor:native-turn:r1".into(),
        })
        .await
        .unwrap();
    let stopped = until_terminal(&mut events).await;
    assert_eq!(stopped.last().unwrap()["status"], "interrupted");
    let reasoning = last(&stopped, "turn_item.updated", |e| {
        e["turnItem"]["type"] == "reasoning"
    })
    .unwrap();
    assert_eq!(reasoning["turnItem"]["status"], "completed");
    assert!(
        host_log(&dir.0)
            .iter()
            .any(|c| c["method"] == "cancel" && c["args"] == json!(["r1"]))
    );

    session
        .start_turn(turn(&thread, 2, "Keep going"))
        .await
        .unwrap();
    until_terminal(&mut events).await;
    let sends = sends(&dir.0);
    let text = sends[1]["message"].as_str().unwrap();
    assert!(text.starts_with("Your previous turn was interrupted and is missing from your history. Some of its work may already be done. Its request was:\n\nBuild the thing\n\nThe new message, which may continue or change that request:\n\nKeep going"));
    session.close().await;
}

/// A restart continuation of a checkpointed run resumes natively: no message, `resume: true`.
#[tokio::test(flavor = "current_thread")]
async fn a_restart_continuation_resumes_a_checkpointed_run() {
    if !node_available() {
        return;
    }
    let dir = scratch("resume");
    let provider = provider(
        &dir.0,
        json!({
            "agentId": "agent-r",
            "runs": [
                {"runId": "r1", "updates": [], "result": {"id": "r1", "status": "finished"}, "checkpointed": true},
                {"runId": "r2", "updates": [{"type": "text-delta", "text": "resumed"}], "result": {"id": "r2", "status": "finished"}},
            ],
        }),
    );
    let (session, mut events) = open(&provider, vec![]).await;
    let thread = ensure(session.as_ref()).await;
    session.start_turn(turn(&thread, 1, "go")).await.unwrap();
    until_terminal(&mut events).await;
    let mut continuation = turn(&thread, 2, "go");
    continuation.restart_continuation_of_run_id = Some("run-1".into());
    session.start_turn(continuation).await.unwrap();
    let events = until_terminal(&mut events).await;
    assert_eq!(events.last().unwrap()["status"], "completed");
    let sends = sends(&dir.0);
    assert_eq!(sends[1]["resume"], true);
    assert_eq!(sends[1]["message"], "");
    session.close().await;
}

/// T3's MCP team-policy retry: the SDK names the blocked servers, the run starts again without
/// them, and the turn shows T3's notice.
#[tokio::test(flavor = "current_thread")]
async fn blocked_mcp_servers_are_dropped_with_a_notice() {
    if !node_available() {
        return;
    }
    let dir = scratch("blocked");
    let provider = provider(
        &dir.0,
        json!({
            "agentId": "agent-b",
            "runs": [
                {"runId": "r0", "sendError": {"name": "UnknownAgentError", "message": "blocked", "cause": {"name": "InlineMcpServersBlockedError", "message": "blocked", "servers": ["conn"]}}},
                {"runId": "r1", "updates": [{"type": "text-delta", "text": "ok"}], "result": {"id": "r1", "status": "finished"}},
            ],
        }),
    );
    let (session, mut events) = open(&provider, mcp()).await;
    let thread = ensure(session.as_ref()).await;
    session.start_turn(turn(&thread, 1, "hi")).await.unwrap();
    let events = until_terminal(&mut events).await;
    let notice = last(&events, "turn_item.updated", |e| {
        e["turnItem"]["type"] == "system_notice"
    })
    .unwrap();
    assert!(
        notice["turnItem"]["message"]
            .as_str()
            .unwrap()
            .starts_with("Your Grok Build team's MCP policy blocks Conn's MCP server")
    );
    let sends = sends(&dir.0);
    assert!(sends[0]["options"]["mcpServers"].is_object());
    assert!(sends[1]["options"].get("mcpServers").is_none());
    // Without the conn server, no orchestration text goes either.
    assert!(
        sends[1]["message"]
            .as_str()
            .unwrap()
            .starts_with("hi\n\n<runtime_info>")
    );
    session.close().await;
}

/// An agent the SDK cannot open fails the thread's start with the SDK's reason.
#[tokio::test(flavor = "current_thread")]
async fn an_open_failure_names_the_sdk_error() {
    if !node_available() {
        return;
    }
    let dir = scratch("open-error");
    let provider = provider(
        &dir.0,
        json!({
            "agentId": "agent-x", "runs": [],
            "openError": {"name": "ConfigurationError", "message": "Cannot use this model: x", "sdkErrorKind": "ConfigurationError", "method": "agent.create"},
        }),
    );
    let (session, _events) = open(&provider, vec![]).await;
    let error = session
        .ensure_thread(EnsureThreadInput {
            thread_id: "thread-1".into(),
            title: None,
            model_selection: selection(),
            runtime_policy: policy("auto"),
            existing_provider_thread: None,
        })
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("Grok Build cannot run the model \"composer-2.5\""),
        "{error}"
    );
    session.close().await;
}

/// Status with no key: T3's unauthenticated entry; opening a session says the same.
#[tokio::test(flavor = "current_thread")]
async fn no_key_means_no_session() {
    let helper = cursor_host(HelperCommand::from_path("/nonexistent"));
    let provider = CursorProvider::for_instance(
        "cursor".into(),
        CursorConfig {
            helper: HelperCommand::from_path("/unused"),
            attachments_dir: None,
            texts: texts(),
            status_probe: true,
        },
        Some(&json!({"driver": "cursor", "enabled": true})),
        &helper,
    );
    provider
        .refresh_status(Some(json!({"driver": "cursor", "enabled": true})))
        .await;
    let entry = provider.server_provider_entry(NOW).unwrap();
    // The sealed test environment holds no CURSOR_API_KEY.
    assert_eq!(entry["auth"]["status"], "unauthenticated");
    let error = provider
        .open_session(OpenSessionInput {
            thread_id: "t".into(),
            provider_session_id: "s".into(),
            model_selection: selection(),
            runtime_policy: policy("auto"),
            resume_from_session: None,
            mcp_servers: vec![],
            host: None,
        })
        .await
        .unwrap_err();
    assert!(error.to_string().contains("CURSOR_API_KEY"));
}

/// T3's background shells: a shell the run left running is listed on the provider thread, and
/// its exit after the run wakes the thread with T3's detail and notice.
#[tokio::test(flavor = "current_thread")]
async fn a_background_shell_outlives_its_run_and_wakes_the_thread() {
    if !node_available() {
        return;
    }
    let dir = scratch("shells");
    let provider = provider(
        &dir.0,
        json!({
            "agentId": "agent-sh",
            "runs": [{
                "runId": "r1",
                "updates": [{"type": "text-delta", "text": "started the build"}],
                "shellsBefore": [{"type": "started", "id": "7", "pid": 4242, "command": "make build"}],
                "result": {"id": "r1", "status": "finished"},
                "shellsAfter": [{"type": "ended", "id": "7", "pid": 4242, "command": "make build", "stopped": false, "exitCode": 0, "outputPath": "/tmp/out-7"}],
            }],
        }),
    );
    let (session, mut events) = open(&provider, mcp()).await;
    let thread = ensure(session.as_ref()).await;
    session
        .start_turn(turn(&thread, 1, "build it"))
        .await
        .unwrap();
    let turn_events = until_terminal(&mut events).await;
    let listed = turn_events
        .iter()
        .filter(|e| e["type"] == "provider_thread.updated")
        .find(|e| {
            e["providerThread"]["pendingBackgroundTasks"]
                .as_array()
                .is_some_and(|t| !t.is_empty())
        })
        .expect("the shell is listed");
    assert_eq!(
        listed["providerThread"]["pendingBackgroundTasks"][0],
        json!({"taskId": "7", "kind": "command", "command": "make build", "description": "make build"})
    );
    assert!(session.has_pending_background_work());
    // `conn_background_wait` names the shell by its pid.
    let matched = session
        .await_background_tasks(conn_provider::AwaitBackgroundTasksInput {
            provider_thread: thread.clone(),
            task_ids: vec!["4242".into()],
            awaited: true,
        })
        .await
        .unwrap();
    assert_eq!(matched, vec!["4242".to_owned()]);
    let wake = loop {
        let event = tokio::time::timeout(Duration::from_secs(10), events.recv())
            .await
            .unwrap()
            .unwrap();
        if let ProviderEvent::ContinuationRequested(request) = event {
            break request;
        }
    };
    assert_eq!(
        wake.detail.as_deref(),
        Some("Background command completed (exit 0): make build\n\nOutput: /tmp/out-7")
    );
    assert_eq!(wake.delivery.as_deref(), Some("message_text"));
    assert_eq!(wake.notification.as_ref().unwrap()["detail"], "make build");
    assert!(!session.has_pending_background_work());
    session.close().await;
}
