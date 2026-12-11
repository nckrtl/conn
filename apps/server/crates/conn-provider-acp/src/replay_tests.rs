//! The T3 test kit's ACP transcripts through our whole session, against an in-memory agent
//! that applies T3's replay rules (`replay_agent`), and the events compared with what T3's
//! adapter emitted for the same transcript.
//!
//! `testdata/<flavor>/<fixture>.json` comes from `tools/capture-ts-events.mjs`: the
//! transcript as T3's harness handed it to its replay agent, every adapter call the
//! orchestrator made, and every event. The test replays those calls in order: each waits until
//! the agent and the session are idle, as the orchestrator waits for the events that cause
//! it. Streamed text is held until its segment closes (`flush_interval: None`), as T3's paused
//! test clock holds it.
//!
//! Normalized before comparing (both sides): timestamps become `<now>` (T3's test clock and
//! ours differ); the random uuid in runtime request and plan ids becomes `<uuid>`.
//!
//! `testdata/<flavor>/expected-failures.txt` lists the fixtures that cannot pass yet, with the
//! reason. The test fails when a listed fixture passes or an unlisted one fails.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use conn_contract::from_json;
use conn_provider::{
    EnsureThreadInput, InterruptInput, ProviderEvent, RuntimeRequestResponse, Session,
};
use conn_provider_support::ids::FixedEnv;
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc};

use crate::flavor::Flavor;
use crate::replay_agent::{self, Script};
use crate::session::{self, AcpSession, Config};

fn read_golden(flavor: &str, name: &str) -> Value {
    let path = format!(
        "{}/testdata/{flavor}/{name}.json",
        env!("CARGO_MANIFEST_DIR")
    );
    serde_json::from_str(&std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}")))
        .unwrap_or_else(|e| panic!("{path}: {e}"))
}

fn fixtures(flavor: &str) -> Vec<String> {
    let dir = format!("{}/testdata/{flavor}", env!("CARGO_MANIFEST_DIR"));
    let mut names: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().to_str().map(str::to_owned))
        .filter_map(|n| n.strip_suffix(".json").map(str::to_owned))
        .collect();
    names.sort();
    names
}

fn expected_failures(flavor: &str) -> BTreeMap<String, String> {
    let path = format!(
        "{}/testdata/{flavor}/expected-failures.txt",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.trim().is_empty() && !l.starts_with('#'))
        .map(|l| match l.split_once(' ') {
            Some((name, reason)) => (name.to_owned(), reason.trim().to_owned()),
            None => (l.to_owned(), String::new()),
        })
        .collect()
}

pub(crate) struct Run {
    pub events: Vec<Value>,
    pub script: Arc<Mutex<Script>>,
    pub errors: Vec<String>,
    pub snapshots: Vec<conn_provider::ThreadSnapshot>,
    pub confirmed_exits: Vec<(conn_provider::NativeCommandEvidence, Value)>,
}

/// T3's `release_replay_gate` after `finish_held_run`: a gate opens once its run ended.
fn release_gates(
    gates: &[(String, u64)],
    script: &Arc<Mutex<Script>>,
    events: &Arc<Mutex<Vec<Value>>>,
) {
    for (label, after_run) in gates {
        let ended = crate::lock(events).iter().any(|e| {
            e["type"] == "turn.terminal"
                && e["runOrdinal"].as_u64().is_some_and(|r| r >= *after_run)
        });
        if ended {
            crate::lock(script).release(label);
        }
    }
}

/// Waits until neither the agent's cursor nor the event count moves for a while.
async fn idle(
    gates: &[(String, u64)],
    script: &Arc<Mutex<Script>>,
    events: &Arc<Mutex<Vec<Value>>>,
) {
    let mut last = (usize::MAX, usize::MAX);
    let mut still = 0;
    for _ in 0..2_000 {
        tokio::time::sleep(Duration::from_millis(2)).await;
        release_gates(gates, script, events);
        let now = (crate::lock(script).cursor, crate::lock(events).len());
        if now == last {
            still += 1;
            if still >= 5 {
                return;
            }
        } else {
            still = 0;
            last = now;
        }
    }
}

async fn wait_event(
    events: &Arc<Mutex<Vec<Value>>>,
    changed: &Notify,
    matches: impl Fn(&[Value]) -> bool,
) {
    loop {
        let notified = changed.notified();
        if matches(&crate::lock(events)) {
            return;
        }
        notified.await;
    }
}

pub(crate) async fn replay(flavor: &'static Flavor, golden: &Value) -> Run {
    let calls = golden["calls"].as_array().cloned().unwrap_or_default();
    let open = calls
        .iter()
        .find(|c| c["method"] == "openSession")
        .cloned()
        .unwrap_or(Value::Null);
    let policy = &open["input"]["runtimePolicy"];
    let workspace = policy["cwd"].as_str().unwrap_or("/workspace").to_owned();
    let entries = golden["transcripts"][0]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let script = Script::new(entries, &workspace);
    // `gates`: the labels the fixture holds, each until a run ended.
    let gates: Vec<(String, u64)> = golden["gates"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|g| Some((g["label"].as_str()?.to_owned(), g["afterRun"].as_u64()?)))
        .collect();
    crate::lock(&script).gates = gates.iter().map(|(label, _)| label.clone()).collect();
    let spawn_script = script.clone();
    let spawner: session::Spawner = Arc::new(move || {
        let (writer, events) = replay_agent::spawn(spawn_script.clone());
        Ok(session::Spawned {
            profile_mcp_log: None,
            writer: writer.into(),
            events,
            stop: Box::new(|_| Box::pin(async {})),
        })
    });
    let config = Config {
        flush_interval: None,
        finalize_debounce: Duration::from_millis(5),
        #[cfg(feature = "fixture-replay")]
        deferred_finalize_gate: None,
        flavor,
        instance_id: open["input"]["modelSelection"]["instanceId"]
            .as_str()
            .unwrap_or(flavor.driver)
            .to_owned(),
        provider_session_id: open["input"]["providerSessionId"]
            .as_str()
            .unwrap_or("s")
            .to_owned(),
        cwd: workspace.clone(),
        policy: policy.clone(),
        runtime_mode: policy["runtimeMode"]
            .as_str()
            .unwrap_or("full-access")
            .to_owned(),
        effort: crate::grok::selection_effort(&open["input"]["modelSelection"]),
        model: open["input"]["modelSelection"]["model"]
            .as_str()
            .unwrap_or("")
            .to_owned(),
        mcp_servers: serde_json::from_value(golden["mcpServers"].clone()).unwrap_or_default(),
        client_version: "0.0.0".into(),
        self_command: "/conn-server".into(),
        attachments_dir: golden["attachmentsDir"]
            .as_str()
            .map(std::path::PathBuf::from),
        auth_method: None,
        profile: golden["profile"].as_str().map(std::path::PathBuf::from),
        app_data: golden["appData"]
            .as_str()
            .map(std::path::PathBuf::from)
            .or_else(|| {
                golden["profile"]
                    .as_str()
                    .map(|p| std::path::Path::new(p).join("antigravity-acp"))
            }),
        skill_cli: None,
        default_model: None,
        observer: None,
        tool_results: None,
    };
    let (tx, mut rx) = mpsc::channel::<ProviderEvent>(session::EVENT_CAPACITY);
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    let changed = Arc::new(Notify::new());
    let signal = changed.clone();
    let confirmed = Arc::new(Mutex::new(Vec::new()));
    let exits = confirmed.clone();
    tokio::spawn(async move {
        while let Some(event) = rx.recv().await {
            if let ProviderEvent::NativeCommandExit {
                turn_item,
                evidence,
            } = &event
            {
                crate::lock(&exits).push((*evidence, conn_contract::to_json(turn_item)));
            }
            crate::lock(&sink).push(serde_json::to_value(&event).unwrap());
            signal.notify_one();
        }
    });
    let mut errors = Vec::new();
    let mut snapshots = Vec::new();
    let session = match AcpSession::open(config, spawner, Box::new(FixedEnv::default()), tx).await {
        Ok((session, _)) => session,
        Err(error) => {
            errors.push(format!("open: {error}"));
            return Run {
                events: Vec::new(),
                snapshots,
                confirmed_exits: Vec::new(),
                script,
                errors,
            };
        }
    };
    let mut pending_seen = 0usize;
    let mut continuations_expected = 0usize;
    for call in &calls {
        if !matches!(
            call["method"].as_str(),
            Some("startTurn" | "respondToRuntimeRequest" | "close")
        ) {
            idle(&gates, &script, &events).await;
        }
        let input = &call["input"];
        match call["method"].as_str().unwrap_or("") {
            "ensureThread" => {
                let result = session
                    .ensure_thread(EnsureThreadInput {
                        thread_id: from_json(input["threadId"].clone()).unwrap(),
                        title: input["title"].as_str().map(str::to_owned),
                        model_selection: from_json(input["modelSelection"].clone()).unwrap(),
                        runtime_policy: from_json(input["runtimePolicy"].clone()).unwrap(),
                        existing_provider_thread: None,
                    })
                    .await;
                if let Err(e) = result {
                    errors.push(format!("ensureThread: {e}"));
                }
            }
            "readThreadSnapshot" => {
                if let Some(supported) = input["expectedCapability"].as_bool() {
                    let caps = session.negotiated_capabilities(json!({})).await;
                    assert_eq!(caps["threads"]["canReadThreadSnapshot"], supported);
                    assert_eq!(
                        caps["checkpointing"]["providerCanReadConversationSnapshot"],
                        supported
                    );
                }
                match session
                    .read_thread_snapshot(from_json(input["providerThread"].clone()).unwrap())
                    .await
                {
                    Ok(snapshot) => snapshots.push(snapshot),
                    Err(error) => errors.push(format!("readThreadSnapshot: {error}")),
                }
            }
            "resumeThread" => {
                match session
                    .resume_thread(conn_provider::ResumeThreadInput {
                        provider_thread: from_json(input["providerThread"].clone()).unwrap(),
                        thread_id: None,
                        model_selection: None,
                        runtime_policy: None,
                    })
                    .await
                {
                    Ok(thread) => assert_eq!(
                        conn_contract::to_json(&thread)["nativeThreadRef"],
                        input["providerThread"]["nativeThreadRef"]
                    ),
                    Err(e) => errors.push(format!("resumeThread: {e}")),
                }
            }
            "stopSettledWork" => {
                assert!(
                    !session.has_turn().await,
                    "only the native background command is running"
                );
                assert!(session.has_pending_background_work());
                let turn = crate::testing::turn_input(input);
                let id = crate::lock(&events)
                    .iter()
                    .find_map(|e| e["providerTurn"]["id"].as_str().map(str::to_owned))
                    .unwrap();
                session
                    .stop_background_work(InterruptInput {
                        provider_thread: turn.provider_thread,
                        provider_turn_id: id.as_str().into(),
                    })
                    .await
                    .unwrap();
                assert!(!session.has_pending_background_work());
            }
            "checkActive" => assert!(
                session.has_turn().await,
                "foreground command must hold the turn"
            ),
            "advanceTime" => {
                tokio::time::advance(Duration::from_secs(input["seconds"].as_u64().unwrap())).await;
                tokio::task::yield_now().await;
            }
            "forkThread" => {
                let request = conn_provider::ForkThreadInput {
                    source_provider_thread: from_json(input["sourceProviderThread"].clone())
                        .unwrap(),
                    source_provider_turns: vec![],
                    provider_turn_id: None,
                    target_thread_id: input["targetThreadId"].as_str().unwrap().into(),
                    owner_node_id: None,
                    model_selection: None,
                    runtime_policy: None,
                };
                match session.fork_thread(request).await {
                    Ok(thread) => {
                        let thread = conn_contract::to_json(&thread);
                        assert_eq!(thread["nativeThreadRef"]["nativeId"], "forked");
                        assert_eq!(
                            thread["forkedFrom"]["providerThreadId"],
                            input["sourceProviderThread"]["id"]
                        );
                    }
                    Err(e) => errors.push(format!("fork: {e}")),
                }
            }
            "steerTurn" => {
                let turn = crate::testing::turn_input(input);
                let id = crate::lock(&events)
                    .iter()
                    .find_map(|e| e["providerTurn"]["id"].as_str().map(str::to_owned));
                if let Some(id) = id {
                    let steer = conn_provider::SteerInput {
                        provider_turn_id: id.as_str().into(),
                        thread_id: turn.thread_id,
                        run_id: turn.run_id,
                        provider_thread: turn.provider_thread,
                        message: turn.message,
                        model_selection: Some(turn.model_selection),
                        app_context: turn.app_context,
                    };
                    if let Err(e) = session.steer_turn(steer).await {
                        errors.push(format!("steerTurn: {e}"));
                    }
                } else {
                    errors.push("no running turn to steer".into())
                }
            }
            "startTurn" => {
                if session.has_turn().await {
                    wait_event(&events, &changed, |events| {
                        events.iter().any(|e| {
                            e["type"] == "turn.terminal"
                                && e["runOrdinal"].as_u64()
                                    == input["runOrdinal"].as_u64().map(|n| n - 1)
                        })
                    })
                    .await;
                }
                if input["message"]["createdBy"] == "agent"
                    && input["message"]["creationSource"] == "provider"
                {
                    continuations_expected += 1;
                }
                if let Err(e) = session.start_turn(crate::testing::turn_input(input)).await {
                    errors.push(format!("startTurn: {e}"));
                }
            }
            // T3's orchestrator sends `/compact` through `compactThread`, which starts the turn
            // with the text `/compact`; ours sends the message through `start_turn`.
            "compactThread" => {
                let mut input = input.clone();
                input["message"]["text"] = json!("/compact");
                if let Err(e) = session.start_turn(crate::testing::turn_input(&input)).await {
                    errors.push(format!("compactThread: {e}"));
                }
            }
            "respondToRuntimeRequest" => {
                wait_event(&events, &changed, |events| {
                    events
                        .iter()
                        .filter(|e| {
                            e["type"] == "runtime_request.updated"
                                && e["runtimeRequest"]["status"] == "pending"
                        })
                        .count()
                        > pending_seen
                })
                .await;
                // Our request ids carry our own uuid: answer the requests in the order they came.
                let ids: Vec<String> = crate::lock(&events)
                    .iter()
                    .filter(|e| {
                        e["type"] == "runtime_request.updated"
                            && e["runtimeRequest"]["status"] == "pending"
                    })
                    .filter_map(|e| e["runtimeRequest"]["id"].as_str().map(str::to_owned))
                    .collect();
                let Some(id) = ids.get(pending_seen).cloned() else {
                    errors.push("respondToRuntimeRequest: no pending request".into());
                    continue;
                };
                pending_seen += 1;
                let result = session
                    .respond_to_runtime_request(RuntimeRequestResponse {
                        request_id: id.as_str().into(),
                        decision: from_json(input["decision"].clone()).ok(),
                        feedback: None,
                        answers: from_json(input["answers"].clone()).ok(),
                    })
                    .await;
                if let Err(e) = result {
                    errors.push(format!("respond: {e}"));
                }
            }
            "interruptTurn" => {
                let result = session
                    .interrupt_turn(InterruptInput {
                        provider_thread: from_json(input["providerThread"].clone()).unwrap(),
                        provider_turn_id: from_json(input["providerTurnId"].clone()).unwrap(),
                    })
                    .await;
                if let Err(e) = result {
                    errors.push(format!("interrupt: {e}"));
                }
            }
            // The engine's `abandon_turn_start` (a Stop before the agent took the turn).
            "abandonTurnStart" => {
                session
                    .abandon_turn_start(conn_provider::AbandonTurnStartInput {
                        thread_id: from_json(input["threadId"].clone()).unwrap(),
                        run_id: from_json(input["runId"].clone()).unwrap(),
                    })
                    .await;
            }
            "close" => {
                if session.has_turn().await {
                    let ordinal = calls.iter().filter(|c| c["method"] == "startTurn").count();
                    wait_event(&events, &changed, |events| {
                        events
                            .iter()
                            .filter(|e| e["type"] == "turn.terminal")
                            .count()
                            == ordinal
                    })
                    .await;
                }
                session.close().await;
            }
            "openSession" | "getModelContextWindow" => {}
            other => errors.push(format!("call {other} is not replayed")),
        }
    }
    idle(&gates, &script, &events).await;
    // The fixture's scope closes the adapter session at the end (T3 records no call for it).
    if !calls.iter().any(|c| c["method"] == "close") {
        session.close().await;
        idle(&gates, &script, &events).await;
    }
    // Nothing of a finished turn stays behind.
    if session.has_turn().await
        || session.pending_requests().await != 0
        || !session.background_state_empty().await
    {
        errors.push("state left after the last turn".into());
    }
    let events = crate::lock(&events).clone();
    // T3 offers a continuation through its own service, not the event stream: each
    // provider continuation turn of the recording must follow one request of ours.
    let requested = events
        .iter()
        .filter(|e| e["type"] == "continuation.requested")
        .count();
    if requested != continuations_expected {
        errors.push(format!(
            "{requested} continuation requests, {continuations_expected} continuation turns"
        ));
    }
    Run {
        events,
        snapshots,
        confirmed_exits: crate::lock(&confirmed).clone(),
        script,
        errors,
    }
}

/// Both sides through the contract types, then the documented normalizations.
pub(crate) fn normalize(event: &Value) -> Value {
    let mut value = match serde_json::from_value::<ProviderEvent>(event.clone()) {
        Ok(typed) => serde_json::to_value(typed).unwrap(),
        Err(e) => json!({"undecodable": e.to_string(), "event": event}),
    };
    scrub(&mut value);
    value
}

fn scrub(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (key, v) in map.iter_mut() {
                if let Value::String(s) = v {
                    if key.ends_with("At") && s.starts_with("1970-") {
                        *s = "<now>".into();
                    } else if (s.starts_with("runtime-request:") || s.starts_with("plan:"))
                        && s.len() > 37
                    {
                        s.replace_range(s.len() - 36.., "<uuid>");
                    } else if (s.starts_with("node:runtime-request:")
                        || s.starts_with("turn-item:runtime-request:"))
                        && let Some(at) = s.rfind("%3A")
                    {
                        s.replace_range(at + 3.., "<uuid>");
                    }
                }
                scrub(v);
            }
        }
        Value::Array(items) => items.iter_mut().for_each(scrub),
        _ => {}
    }
}

/// The first difference between two event lists, or `None`.
pub(crate) fn compare(ours: &[Value], theirs: &[Value]) -> Option<String> {
    let ours: Vec<Value> = ours
        .iter()
        .filter(|e| e["type"] != "continuation.requested")
        .map(normalize)
        .collect();
    let theirs: Vec<Value> = theirs.iter().map(normalize).collect();
    for (i, (a, b)) in ours.iter().zip(&theirs).enumerate() {
        if a != b {
            return Some(format!("event {i} differs:\n  ours   {a}\n  theirs {b}"));
        }
    }
    if ours.len() != theirs.len() {
        let extra = if ours.len() > theirs.len() {
            format!(
                "ours has more: {}",
                ours.get(theirs.len()).unwrap_or(&Value::Null)
            )
        } else {
            format!(
                "theirs has more: {}",
                theirs.get(ours.len()).unwrap_or(&Value::Null)
            )
        };
        return Some(format!(
            "{} events here, {} from T3; {extra}",
            ours.len(),
            theirs.len()
        ));
    }
    None
}

/// Replays one fixture; `Err` holds why it does not pass.
pub(crate) async fn check_fixture(flavor: &'static Flavor, name: &str) -> Result<(), String> {
    let golden = read_golden(flavor.driver, name);
    let run = replay(flavor, &golden).await;
    let mut problems = run.errors.clone();
    {
        let script = crate::lock(&run.script);
        if let Some(failure) = &script.failure {
            problems.push(format!("frames: {failure}"));
        } else if !script.complete() {
            problems.push(format!(
                "frames: stopped at entry {} of {}: {}",
                script.cursor,
                script.entries.len(),
                script
                    .entries
                    .get(script.cursor)
                    .map(|e| e.to_string())
                    .unwrap_or_default()
            ));
        }
    }
    let theirs = golden["events"].as_array().cloned().unwrap_or_default();
    if let Ok(dir) = std::env::var("ACP_DUMP") {
        let ours: Vec<Value> = run.events.iter().map(normalize).collect();
        let theirs: Vec<Value> = theirs.iter().map(normalize).collect();
        let _ = std::fs::write(
            format!("{dir}/{name}.ours.json"),
            serde_json::to_string_pretty(&ours).unwrap(),
        );
        let _ = std::fs::write(
            format!("{dir}/{name}.theirs.json"),
            serde_json::to_string_pretty(&theirs).unwrap(),
        );
    }
    if let Some(difference) = compare(&run.events, &theirs) {
        problems.push(format!("events: {difference}"));
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems.join("\n"))
    }
}

async fn check_flavor(flavor: &'static Flavor) {
    let expected = expected_failures(flavor.driver);
    let mut report = Vec::new();
    let mut unexpected = Vec::new();
    for name in fixtures(flavor.driver) {
        let outcome = check_fixture(flavor, &name).await;
        let listed = expected.contains_key(&name);
        match (&outcome, listed) {
            (Ok(()), false) => report.push(format!("pass {name}")),
            (Err(_), true) => report.push(format!("expected failure {name}")),
            (Ok(()), true) => unexpected.push(format!(
                "{name} passes now: take it off expected-failures.txt"
            )),
            (Err(why), false) => unexpected.push(format!("{name} fails:\n{why}")),
        }
    }
    for name in expected.keys() {
        if !fixtures(flavor.driver).contains(name) {
            unexpected.push(format!("{name} is listed but has no golden file"));
        }
    }
    eprintln!("{}", report.join("\n"));
    assert!(unexpected.is_empty(), "{}", unexpected.join("\n\n"));
}

#[tokio::test(flavor = "current_thread")]
async fn grok_transcripts_replay_as_in_t3() {
    check_flavor(&crate::flavor::GROK).await;
}

/// One fixture with its full report: `ACP_FIXTURE=simple cargo test -p conn-provider-acp one_fixture -- --nocapture`.
#[tokio::test(flavor = "current_thread")]
async fn one_fixture() {
    let Ok(name) = std::env::var("ACP_FIXTURE") else {
        return;
    };
    let flavor = &crate::flavor::GROK;
    match check_fixture(flavor, &name).await {
        Ok(()) => eprintln!("{name}: pass"),
        Err(why) => panic!("{name}:\n{why}"),
    }
}

/// 200 turns, each with streamed text, a tool call and an approval, through one session: no
/// turn, request, pending reply or tool state is left behind.
#[tokio::test(flavor = "current_thread")]
async fn state_stays_bounded_over_many_turns() {
    let golden = read_golden("grok", "tool_call_read_only_on_request");
    let entries = golden["transcripts"][0].as_array().cloned().unwrap();
    // The handshake from the recording, then one scripted turn per round.
    let prompt_at = entries
        .iter()
        .position(|e| e["frame"]["method"] == "session/prompt")
        .unwrap();
    let mut script: Vec<Value> = entries[..prompt_at].to_vec();
    let session = "00000000-0000-4000-8000-000000000001";
    let rounds = 200;
    for round in 1..=rounds {
        let update = |u: Value| json!({"type": "emit_inbound", "frame": {"kind": "notification", "method": "session/update", "params": {"sessionId": session, "update": u}}});
        script.push(json!({"type": "expect_outbound", "frame": {"kind": "request", "method": "session/prompt", "params": "<any>"}}));
        script.push(update(json!({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": "thinking"}})));
        script.push(update(json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": format!("turn {round}")}})));
        script.push(update(json!({"sessionUpdate": "tool_call", "toolCallId": format!("t{round}"), "title": "Write", "kind": "edit", "rawInput": {"file_path": "/w/a"}})));
        script.push(json!({"type": "emit_inbound", "frame": {"kind": "request", "method": "session/request_permission", "params": {"sessionId": session, "toolCall": {"toolCallId": format!("t{round}"), "kind": "edit"}, "options": [{"optionId": "allow-once", "kind": "allow_once", "name": "Allow"}]}}}));
        script.push(json!({"type": "expect_outbound", "frame": {"kind": "response", "method": "session/request_permission", "result": {"outcome": {"outcome": "selected", "optionId": "allow-once"}}}}));
        script.push(update(json!({"sessionUpdate": "tool_call_update", "toolCallId": format!("t{round}"), "status": "completed"})));
        script.push(json!({"type": "emit_inbound", "frame": {"kind": "response", "method": "session/prompt", "result": {"stopReason": "end_turn"}}}));
    }
    script.push(json!({"type": "expect_outbound", "frame": {"kind": "request", "method": "session/close", "params": {"sessionId": session}}}));
    script.push(json!({"type": "emit_inbound", "frame": {"kind": "response", "method": "session/close", "result": {}}}));
    let open = golden["calls"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["method"] == "openSession")
        .unwrap()
        .clone();
    let start = golden["calls"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["method"] == "startTurn")
        .unwrap()
        .clone();
    let mut calls = vec![
        open,
        golden["calls"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["method"] == "ensureThread")
            .unwrap()
            .clone(),
    ];
    for round in 1..=rounds {
        let mut turn = start.clone();
        turn["input"]["providerTurnOrdinal"] = json!(round);
        turn["input"]["runOrdinal"] = json!(round);
        turn["input"]["runtimePolicy"] =
            json!({"runtimeMode": "approval-required", "interactionMode": "default", "cwd": "/w"});
        calls.push(turn);
        calls.push(json!({"method": "respondToRuntimeRequest", "input": {"decision": "accept"}}));
    }
    calls.push(json!({"method": "close"}));
    let golden = json!({"calls": calls, "transcripts": [script], "events": []});
    let run = replay(&crate::flavor::GROK, &golden).await;
    assert!(run.errors.is_empty(), "{:?}", run.errors);
    let script = crate::lock(&run.script);
    assert!(
        script.complete(),
        "stopped at {}: {:?}",
        script.cursor,
        script.failure
    );
    let terminals = run
        .events
        .iter()
        .filter(|e| e["type"] == "turn.terminal")
        .count();
    assert_eq!(terminals, rounds, "every turn ended");
}

/// Stop before the agent took the turn: the engine abandons the run's start, and the start
/// fails without sending `session/prompt`, as T3's interrupted `startTurn` sends none. The
/// session stays usable: the next run's turn runs.
#[tokio::test(flavor = "current_thread")]
async fn an_abandoned_start_sends_no_prompt() {
    let golden = read_golden("grok", "tool_call_read_only_on_request");
    let entries = golden["transcripts"][0].as_array().cloned().unwrap();
    let prompt_at = entries
        .iter()
        .position(|e| e["frame"]["method"] == "session/prompt")
        .unwrap();
    let mut script: Vec<Value> = entries[..prompt_at].to_vec();
    script.push(json!({"type": "expect_outbound", "frame": {"kind": "request", "method": "session/prompt", "params": "<any>"}}));
    script.push(json!({"type": "emit_inbound", "frame": {"kind": "response", "method": "session/prompt", "result": {"stopReason": "end_turn"}}}));
    let session = "00000000-0000-4000-8000-000000000001";
    script.push(json!({"type": "expect_outbound", "frame": {"kind": "request", "method": "session/close", "params": {"sessionId": session}}}));
    script.push(json!({"type": "emit_inbound", "frame": {"kind": "response", "method": "session/close", "result": {}}}));
    let calls = golden["calls"].as_array().unwrap();
    let find = |method: &str| {
        calls
            .iter()
            .find(|c| c["method"] == method)
            .unwrap()
            .clone()
    };
    let start = find("startTurn");
    let mut second = start.clone();
    second["input"]["runId"] = json!("run-second");
    second["input"]["runOrdinal"] = json!(2);
    second["input"]["providerTurnOrdinal"] = json!(1);
    let abandon = json!({"method": "abandonTurnStart", "input": {
        "threadId": start["input"]["threadId"], "runId": start["input"]["runId"]}});
    let golden = json!({
        "calls": [find("openSession"), find("ensureThread"), abandon, start, second],
        "transcripts": [script],
        "events": [],
    });
    let run = replay(&crate::flavor::GROK, &golden).await;
    assert_eq!(run.errors.len(), 1, "{:?}", run.errors);
    assert!(
        run.errors[0].starts_with("startTurn: ") && run.errors[0].contains("Stop ended the turn"),
        "{:?}",
        run.errors
    );
    let script = crate::lock(&run.script);
    assert!(
        script.complete(),
        "stopped at {}: {:?}",
        script.cursor,
        script.failure
    );
    let terminals = run
        .events
        .iter()
        .filter(|e| e["type"] == "turn.terminal")
        .count();
    assert_eq!(terminals, 1, "only the second run's turn ran");
}

/// The recorded `gemini-3.8-flash` session defaults to Low thinking and offers High. A turn
/// that chose High writes it with `session/set_config_option` before its prompt, as T3's
/// selection loop does (`adapter.ts`, `configSelections`).
fn antigravity_turn_with_thinking_level() -> Value {
    let recording = read_golden("antigravity", "turns");
    let mut entries = recording["entries"].as_array().cloned().unwrap();
    // The recording's sign-in method is its own; this session has none configured.
    for entry in &mut entries {
        if entry["frame"]["method"] == "authenticate" && entry["frame"]["kind"] == "request" {
            entry["frame"]["params"] = json!("<any>");
        }
    }
    let prompt_at = entries
        .iter()
        .position(|e| e["frame"]["method"] == "session/prompt")
        .unwrap();
    let answered_at = entries
        .iter()
        .position(|e| e["frame"]["kind"] == "response" && e["frame"]["method"] == "session/prompt")
        .unwrap();
    let session = "00000000-0000-4000-8000-00000000a6f1";
    let mut script: Vec<Value> = entries[..prompt_at].to_vec();
    script.push(
        json!({"type": "expect_outbound", "frame": {"kind": "request",
        "method": "session/set_config_option",
        "params": {"sessionId": session, "configId": "thought_level", "value": "high"}}}),
    );
    script.push(json!({"type": "emit_inbound", "frame": {"kind": "response",
        "method": "session/set_config_option", "result": {}}}));
    script.extend_from_slice(&entries[prompt_at..=answered_at]);
    script.extend(entries.iter().rev().take(2).rev().cloned());
    let grok = read_golden("grok", "tool_call_read_only_on_request");
    let find = |method: &str| {
        let mut call = grok["calls"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["method"] == method)
            .unwrap()
            .clone();
        let selection = json!({"instanceId": "antigravity", "model": "gemini-3.8-flash"});
        call["input"]["modelSelection"] = selection;
        if method == "startTurn" {
            // The call template is Grok's. Its saved thread must identify the
            // Antigravity conversation established by this recording's session/new.
            let thread = &mut call["input"]["providerThread"];
            thread["driver"] = json!("antigravity");
            thread["providerInstanceId"] = json!("antigravity");
            thread["nativeThreadRef"]["driver"] = json!("antigravity");
            thread["nativeThreadRef"]["nativeId"] = json!(session);

            call["input"]["modelSelection"]["options"] =
                json!([{"id": "thought_level", "value": "high"}]);
        }
        call
    };
    json!({
        "calls": [find("openSession"), find("ensureThread"), find("startTurn")],
        "transcripts": [script],
        "events": [],
    })
}

#[tokio::test]
async fn an_antigravity_turn_applies_the_chosen_thinking_level() {
    let run = replay(
        &crate::antigravity::ANTIGRAVITY,
        &antigravity_turn_with_thinking_level(),
    )
    .await;
    let script = crate::lock(&run.script);
    assert!(
        script.complete(),
        "stopped at {}: {:?} {:?}",
        script.cursor,
        script.failure,
        run.errors
    );
}

/// One Antigravity turn from the recorded session: `commands` are advertised before the
/// prompt, `text` is the message, and `updates` (session updates) answer the prompt before it
/// ends with `end_turn`. With `prompt: false` the script expects no prompt at all.
fn antigravity_one_turn(text: &str, commands: &[&str], updates: Vec<Value>, prompt: bool) -> Value {
    let mut fixture = antigravity_turn_with_thinking_level();
    let recording = read_golden("antigravity", "turns");
    let entries = recording["entries"].as_array().unwrap();
    let session = "00000000-0000-4000-8000-00000000a6f1";
    let mut script: Vec<Value> = entries[..8].to_vec();
    script[2]["frame"]["params"] = json!("<any>");
    let update = |update: Value| {
        json!({"type": "emit_inbound", "frame": {"kind": "notification", "method": "session/update",
            "params": {"sessionId": session, "update": update}}})
    };
    if !commands.is_empty() {
        let commands: Vec<_> = commands
            .iter()
            .map(|c| json!({"name": c, "description": c}))
            .collect();
        script.push(update(
            json!({"sessionUpdate": "available_commands_update", "availableCommands": commands}),
        ));
    }
    if prompt {
        script.push(entries[8].clone());
        script.push(user_echo(&json!(session), &json!(text)));
        script.extend(updates.into_iter().map(update));
        script.push(
            json!({"type": "emit_inbound", "frame": {"kind": "response", "method": "session/prompt",
            "result": {"stopReason": "end_turn"}}}),
        );
    }
    script.extend_from_slice(&entries[22..]);
    fixture["transcripts"] = json!([script]);
    let calls = fixture["calls"].as_array_mut().unwrap();
    calls[2]["input"]["modelSelection"]
        .as_object_mut()
        .unwrap()
        .remove("options");
    calls[2]["input"]["message"]["text"] = json!(text);
    fixture
}

fn prompt_texts(script: &replay_agent::Script) -> Vec<String> {
    script
        .written
        .iter()
        .filter(|f| f["method"] == "session/prompt")
        .flat_map(|f| {
            f["params"]["prompt"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        })
        .filter_map(|b| b["text"].as_str().map(str::to_owned))
        .collect()
}

/// `compactViaAdvertisedCommand`: `/compact` reaches an `agy` that advertises `compact` as
/// exactly `/compact` and completes a compaction; without the command it is refused.
#[tokio::test(start_paused = true)]
async fn antigravity_compacts_only_when_the_runtime_advertises_compact() {
    let run = replay(
        &crate::antigravity::ANTIGRAVITY,
        &antigravity_one_turn("/compact", &["compact"], Vec::new(), true),
    )
    .await;
    {
        let script = crate::lock(&run.script);
        assert!(script.complete(), "{:?} {:?}", script.failure, run.errors);
        assert!(run.errors.is_empty(), "{:?}", run.errors);
        assert_eq!(
            prompt_texts(&script).last().map(String::as_str),
            Some("/compact")
        );
        assert!(
            run.events.iter().any(|e| e["type"] == "turn_item.updated"
                && e["turnItem"]["type"] == "compaction"
                && e["turnItem"]["status"] == "completed"),
            "{:?}",
            run.events
        );
    }
    let run = replay(
        &crate::antigravity::ANTIGRAVITY,
        &antigravity_one_turn("/compact", &["plan"], Vec::new(), false),
    )
    .await;
    let script = crate::lock(&run.script);
    assert!(script.complete(), "{:?} {:?}", script.failure, run.errors);
    assert!(
        run.errors.iter().any(|e| e.starts_with("startTurn:")),
        "{:?}",
        run.errors
    );
}

/// An `agy` that advertises `goal` runs `/goal` natively: the thread shows the goal while the
/// prompt runs and drops it when the prompt ends (`supportsNativeGoals`).
#[tokio::test(start_paused = true)]
async fn antigravity_shows_an_active_goal_while_its_prompt_runs() {
    for (commands, shown) in [(&["goal"][..], true), (&["plan"][..], false)] {
        let run = replay(
            &crate::antigravity::ANTIGRAVITY,
            &antigravity_one_turn("/goal Count to 3", commands, Vec::new(), true),
        )
        .await;
        let script = crate::lock(&run.script);
        assert!(script.complete(), "{:?} {:?}", script.failure, run.errors);
        let goals: Vec<_> = run
            .events
            .iter()
            .filter(|e| e["type"] == "provider_thread.updated")
            .filter_map(|e| e["providerThread"].get("goal").cloned())
            .collect();
        let expected = if shown {
            vec![
                json!({"objective": "Count to 3", "status": "active"}),
                Value::Null,
            ]
        } else {
            Vec::new()
        };
        assert_eq!(goals, expected, "{commands:?}");
    }
}

/// `agy` names the model that answered only in its native transcript; the completed provider
/// turn reports it (`executedModel`).
#[tokio::test(start_paused = true)]
async fn antigravity_reports_the_model_agy_executed() {
    let profile = std::env::temp_dir().join(format!(
        "conn-agy-model-{}",
        conn_provider_support::ids::Env::uuid(&mut conn_provider_support::ids::SystemEnv)
    ));
    let logs = profile
        .join("antigravity-acp/brain/00000000-0000-4000-8000-00000000a6f1/.system_generated/logs");
    std::fs::create_dir_all(&logs).unwrap();
    std::fs::write(
        logs.join("transcript.jsonl"),
        "{\"step_index\":0,\"type\":\"USER_INPUT\"}\n{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-test-high\",\"content\":\"T3 READY\"}\n",
    )
    .unwrap();
    let mut fixture = antigravity_one_turn("Say ready", &[], Vec::new(), true);
    fixture["profile"] = json!(profile.to_str().unwrap());
    let run = replay(&crate::antigravity::ANTIGRAVITY, &fixture).await;
    std::fs::remove_dir_all(&profile).unwrap();
    let script = crate::lock(&run.script);
    assert!(script.complete(), "{:?} {:?}", script.failure, run.errors);
    let completed = run
        .events
        .iter()
        .rfind(|e| {
            e["type"] == "provider_turn.updated" && e["providerTurn"]["status"] == "completed"
        })
        .unwrap();
    assert_eq!(completed["providerTurn"]["model"], "gemini-test-high");
}

/// `agy` reports its `update_steps` checklist only as tool calls: the steps fill the task list,
/// and the call shows no tool row (`makeAntigravityUpdateStepsPlans`).
#[tokio::test(start_paused = true)]
async fn antigravity_update_steps_fills_the_task_list() {
    let steps = |second: &str| {
        json!({"steps": [{"title": "Read the code", "status": "done"},
            {"title": "Write the fix", "status": second}]})
    };
    let updates = vec![
        json!({"sessionUpdate": "tool_call", "toolCallId": "steps-1", "title": "Run update_steps",
            "kind": "other", "status": "pending", "rawInput": steps("in_progress")}),
        json!({"sessionUpdate": "tool_call_update", "toolCallId": "steps-1", "status": "in_progress"}),
        json!({"sessionUpdate": "tool_call_update", "toolCallId": "steps-1", "status": "completed",
            "rawInput": steps("done")}),
        json!({"sessionUpdate": "tool_call", "toolCallId": "ls-1", "title": "ls", "kind": "execute",
            "status": "completed"}),
    ];
    let run = replay(
        &crate::antigravity::ANTIGRAVITY,
        &antigravity_one_turn("Fix it", &[], updates, true),
    )
    .await;
    let script = crate::lock(&run.script);
    assert!(script.complete(), "{:?} {:?}", script.failure, run.errors);
    let plans: Vec<_> = run
        .events
        .iter()
        .filter(|e| e["type"] == "plan.updated")
        .map(|e| {
            let steps = e["plan"]["steps"].as_array().unwrap();
            (
                e["plan"]["kind"].clone(),
                steps
                    .iter()
                    .map(|s| s["status"].clone())
                    .collect::<Vec<_>>(),
            )
        })
        .collect();
    assert_eq!(
        plans,
        [
            (
                json!("todo_list"),
                vec![json!("completed"), json!("running")]
            ),
            (
                json!("todo_list"),
                vec![json!("completed"), json!("completed")]
            ),
        ]
    );
    let tool_text = run
        .events
        .iter()
        .filter(|e| e["type"] == "turn_item.updated")
        .map(|e| e["turnItem"].to_string())
        .collect::<String>();
    assert!(!tool_text.contains("update_steps"), "{tool_text}");
    assert!(
        tool_text.contains("ls-1") || tool_text.contains("\"ls\""),
        "{tool_text}"
    );
}

/// The session names itself T3 Code to every `agy` and refuses one below 1.5.1, which serves
/// only allowlisted editors (`antigravityServesT3Code`).
#[tokio::test]
async fn antigravity_identifies_as_t3_code_and_refuses_agy_1_5_0() {
    for (version, refused) in [("1.5.0", true), ("1.5.11", false)] {
        let mut fixture = antigravity_turn_with_thinking_level();
        let script = fixture["transcripts"][0].as_array_mut().unwrap();
        let client = json!({"name": "t3-code", "version": "<any>"});
        script[0]["frame"]["params"] = json!({"protocolVersion": 2, "info": client,
            "capabilities": "<any>", "clientCapabilities": "<any>", "clientInfo": client});
        script[1]["frame"]["result"]["agentInfo"]["version"] = json!(version);
        if refused {
            script.truncate(2);
        }
        let run = replay(&crate::antigravity::ANTIGRAVITY, &fixture).await;
        let script = crate::lock(&run.script);
        assert!(
            script.complete(),
            "{version}: {:?} {:?}",
            script.failure,
            run.errors
        );
        assert_eq!(
            run.errors
                .iter()
                .any(|e| e.starts_with("open:") && e.contains("not T3 Code")),
            refused,
            "{version}: {:?}",
            run.errors
        );
    }
}

#[tokio::test]
async fn antigravity_reports_a_terminal_network_warning_as_a_failed_turn() {
    const WARNING: &str = "⚠ There was a network issue connecting to the server, please try again.";
    for (prefix, suffix, stop, status) in [
        ("", "", "end_turn", "failed"),
        ("The CLI said: ", "", "end_turn", "completed"),
        ("", " The retry worked.", "end_turn", "completed"),
        ("", "", "cancelled", "cancelled"),
    ] {
        let mut golden = antigravity_turn_with_thinking_level();
        let script = golden["transcripts"][0].as_array_mut().unwrap();
        let position = script
            .iter()
            .position(|entry| {
                entry["frame"]["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
            })
            .unwrap();
        let mut chunk = script[position].clone();
        script[position]["frame"]["params"]["update"]["content"]["text"] =
            json!(format!("{prefix}\n⚠ There was a network issue "));
        chunk["frame"]["params"]["update"]["content"]["text"] = json!(format!(
            "connecting to the server, please try again.\n{suffix}"
        ));
        script.insert(position + 1, chunk);
        script
            .iter_mut()
            .find(|entry| {
                entry["frame"]["kind"] == "response" && entry["frame"]["method"] == "session/prompt"
            })
            .unwrap()["frame"]["result"]["stopReason"] = json!(stop);

        let run = replay(&crate::antigravity::ANTIGRAVITY, &golden).await;
        assert!(run.errors.is_empty(), "{:?}", run.errors);
        assert!(crate::lock(&run.script).complete());
        let terminal = run
            .events
            .iter()
            .find(|event| event["type"] == "turn.terminal")
            .unwrap();
        assert_eq!(terminal["status"], status);
        if status == "failed" {
            assert_eq!(terminal["failure"]["message"], WARNING);
            assert_eq!(terminal["threadDisposition"], "reusable");
        }
        assert!(
            run.events
                .iter()
                .any(|event| event["type"] == "message.updated"
                    && event["message"]["text"] == format!("{prefix}\n{WARNING}\n{suffix}"))
        );
    }
}

#[tokio::test]
async fn antigravity_retries_undelivered_instructions_after_a_trailing_tool_update() {
    let mut golden = antigravity_turn_with_thinking_level();
    let calls = golden["calls"].as_array_mut().unwrap();
    let mut retry = calls.last().unwrap().clone();
    retry["input"]["providerTurnOrdinal"] = json!(2);
    retry["input"]["runOrdinal"] = json!(2);
    retry["input"]["runId"] = json!("retry-run");
    retry["input"]["message"]["text"] = json!("Try again");
    calls.push(retry);

    let script = golden["transcripts"][0].as_array_mut().unwrap();
    let at = script
        .iter()
        .position(|entry| {
            entry["frame"]["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
        })
        .unwrap();
    let original = script[at].clone();
    let session_id = original["frame"]["params"]["sessionId"].clone();
    let update = |body: Value| {
        let mut event = original.clone();
        event["frame"]["params"]["update"] = body;
        event
    };
    let warning = json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text",
        "text": "\n⚠ There was a network issue connecting to the server, please try again.\n"}});
    let tool =
        json!({"sessionUpdate":"tool_call","toolCallId":"read","kind":"read","title":"Read"});
    let done = json!({"sessionUpdate":"tool_call_update","toolCallId":"read","status":"completed"});
    let reply = script[at + 1].clone();
    let retry_prompt = json!({"type": "expect_outbound", "frame": {"kind": "request", "method": "session/prompt",
    "params":{"sessionId":session_id,"prompt":[
        {"type":"text","text":"<any><conn_instructions><any>Try again<any>"},
        {"type":"text","text":"<any><runtime_info><any>"}
    ]}}});
    let select = script
        .iter()
        .position(|entry| entry["frame"]["params"]["configId"] == "thought_level")
        .unwrap();
    let select_request = script[select].clone();
    let select_reply = script[select + 1].clone();
    script.splice(
        at..=at + 1,
        [
            update(tool.clone()),
            update(warning.clone()),
            update(done.clone()),
            reply.clone(),
            select_request,
            select_reply,
            retry_prompt,
            update(tool),
            update(warning),
            update(done),
            original,
            reply,
        ],
    );

    let run = replay(&crate::antigravity::ANTIGRAVITY, &golden).await;
    let script = crate::lock(&run.script);
    assert!(
        script.complete(),
        "entry {}: {:?}, {:?}",
        script.cursor,
        script.failure,
        run.errors
    );
    let statuses: Vec<_> = run
        .events
        .iter()
        .filter(|event| event["type"] == "turn.terminal")
        .map(|event| event["status"].as_str().unwrap())
        .collect();
    assert_eq!(statuses, ["failed", "completed"]);
}

fn wire_request(method: &str, params: Value) -> Value {
    json!({"type":"expect_outbound","label":format!("request:{method}"),"frame":{"kind":"request","method":method,"params":params}})
}
fn user_echo(session: &Value, text: &Value) -> Value {
    json!({"type":"emit_inbound","frame":{"kind":"notification","method":"session/update",
        "params":{"sessionId":session,"update":{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":text}}}}})
}

fn wire_result(method: &str, result: Value) -> Value {
    json!({"type":"emit_inbound","label":format!("response:{method}"),"frame":{"kind":"response","method":method,"result":result}})
}

#[tokio::test]
async fn cold_resume_activates_saved_conversations_before_prompting() {
    for (flavor, mut fixture) in [
        (&crate::flavor::GROK, read_golden("grok", "simple")),
        (
            &crate::antigravity::ANTIGRAVITY,
            antigravity_turn_with_thinking_level(),
        ),
    ] {
        let calls = fixture["calls"].as_array_mut().unwrap();
        let at = calls
            .iter()
            .position(|c| c["method"] == "startTurn")
            .unwrap();
        let thread = &mut calls[at]["input"]["providerThread"];
        thread["nativeThreadRef"]["nativeId"] = json!("saved-session");
        let thread = thread.clone();
        calls.insert(
            at,
            json!({"method":"resumeThread","input":{"providerThread":thread}}),
        );
        let script = fixture["transcripts"][0].as_array_mut().unwrap();
        let init = script
            .iter_mut()
            .find(|r| r["frame"]["method"] == "initialize" && r["frame"]["kind"] == "response")
            .unwrap();
        init["frame"]["result"]["agentCapabilities"]["loadSession"] = json!(true);
        if flavor.resume {
            init["frame"]["result"]["agentCapabilities"]["sessionCapabilities"]["resume"] =
                json!({});
        }
        let new = script
            .iter()
            .position(|r| r["frame"]["method"] == "session/new" && r["frame"]["kind"] == "response")
            .unwrap();
        let setup = script[new]["frame"]["result"].clone();
        let prompt = script
            .iter()
            .position(|r| {
                r["frame"]["method"] == "session/prompt" && r["frame"]["kind"] == "request"
            })
            .unwrap();
        let method = if flavor.resume {
            "session/resume"
        } else {
            "session/load"
        };
        let at = script
            .iter()
            .position(|r| {
                r["frame"]["kind"] == "request"
                    && r["frame"]["params"]["configId"] == "thought_level"
            })
            .unwrap_or(prompt);
        for r in script.iter_mut().skip(at) {
            let f = &mut r["frame"];
            if f["params"].get("sessionId").is_some() {
                f["params"]["sessionId"] = json!("saved-session");
            }
        }
        let mut setup = setup;
        if let Some(options) = setup["configOptions"].as_array_mut()
            && let Some(model) = options.iter_mut().find(|o| o["category"] == "model")
        {
            model["currentValue"] = json!("gemini-3.8-flash");
        }
        script.splice(
            at..at,
            [
                wire_request(method, json!("<any>")),
                wire_result(method, setup),
            ],
        );
        let run = replay(flavor, &fixture).await;
        assert!(run.errors.is_empty(), "{:?}", run.errors);
        let script = crate::lock(&run.script);
        assert!(script.complete(), "{:?}", script.failure);
        for method in [method, "session/prompt"] {
            assert!(
                script
                    .written
                    .iter()
                    .any(|f| f["method"] == method && f["params"]["sessionId"] == "saved-session")
            );
        }
    }
}

/// agy 1.5.23 answers `session/set_config_option` for an unknown session with `-32002`
/// where earlier releases answered `-32602`; the thinking-level write skips either, as T3
/// skips the rejected value, and the turn still runs.
#[tokio::test]
async fn antigravity_thinking_write_skips_invalid_params_and_unknown_session() {
    for code in [-32602, -32002] {
        let mut fixture = antigravity_turn_with_thinking_level();
        let script = fixture["transcripts"][0].as_array_mut().unwrap();
        let write = script
            .iter()
            .position(|r| r["frame"]["params"]["configId"] == "thought_level")
            .unwrap();
        let reply = &mut script[write + 1];
        assert_eq!(reply["frame"]["kind"], "response");
        reply["frame"] = json!({"kind": "response", "method": "session/set_config_option",
            "error": {"code": code, "message": "Session not found"}});
        let run = replay(&crate::antigravity::ANTIGRAVITY, &fixture).await;
        assert!(run.errors.is_empty(), "{code}: {:?}", run.errors);
        let script = crate::lock(&run.script);
        assert!(script.complete(), "{code}: {:?}", script.failure);
    }
}

/// A resume that agy 1.5.23+ refuses with `-32002` (unknown session) fails as
/// `session/resume`, which the engine recovers into a fresh session
/// (`native_session_load_failed`), as it did for the `-32602` of earlier releases.
#[tokio::test]
async fn antigravity_resume_of_an_unknown_session_fails_as_a_recoverable_resume() {
    for code in [-32602, -32002] {
        let mut fixture = antigravity_turn_with_thinking_level();
        let calls = fixture["calls"].as_array_mut().unwrap();
        let at = calls
            .iter()
            .position(|c| c["method"] == "startTurn")
            .unwrap();
        let mut thread = calls[at]["input"]["providerThread"].clone();
        thread["nativeThreadRef"]["nativeId"] = json!("gone-session");
        calls.truncate(at);
        calls.push(json!({"method": "resumeThread", "input": {"providerThread": thread}}));
        let script = fixture["transcripts"][0].as_array_mut().unwrap();
        let init = script
            .iter_mut()
            .find(|r| r["frame"]["method"] == "initialize" && r["frame"]["kind"] == "response")
            .unwrap();
        init["frame"]["result"]["agentCapabilities"]["sessionCapabilities"]["resume"] = json!({});
        let at = script
            .iter()
            .position(|r| r["frame"]["params"]["configId"] == "thought_level")
            .unwrap();
        script.truncate(at);
        script.push(wire_request("session/resume", json!("<any>")));
        script.push(json!({"type": "emit_inbound", "frame": {"kind": "response",
            "method": "session/resume",
            "error": {"code": code, "message": "Session not found: gone-session"}}}));
        let run = replay(&crate::antigravity::ANTIGRAVITY, &fixture).await;
        assert_eq!(run.errors.len(), 1, "{code}: {:?}", run.errors);
        assert!(
            run.errors[0].starts_with("resumeThread: provider session/resume failed: "),
            "{code}: {:?}",
            run.errors
        );
        let script = crate::lock(&run.script);
        assert!(
            script
                .written
                .iter()
                .any(|f| f["method"] == "session/resume"
                    && f["params"]["sessionId"] == "gone-session"),
            "{code}"
        );
    }
}

/// Each Antigravity thread has its own app-data folder, so the fork's process could not load
/// the source's conversation: `fork_thread` is unsupported, and the engine sends portable
/// history instead. No `session/fork` reaches the agent.
#[tokio::test]
async fn antigravity_fork_is_unsupported() {
    let mut fixture = antigravity_turn_with_thinking_level();
    let calls = fixture["calls"].as_array_mut().unwrap();
    let at = calls
        .iter()
        .position(|c| c["method"] == "startTurn")
        .unwrap();
    let source = calls[at]["input"]["providerThread"].clone();
    calls.insert(
        at,
        json!({"method": "forkThread",
            "input": {"sourceProviderThread": source, "targetThreadId": "child"}}),
    );
    let run = replay(&crate::antigravity::ANTIGRAVITY, &fixture).await;
    assert_eq!(run.errors.len(), 1, "{:?}", run.errors);
    assert!(run.errors[0].starts_with("fork: "), "{:?}", run.errors);
    assert!(run.errors[0].contains("fork_thread"), "{:?}", run.errors);
    let script = crate::lock(&run.script);
    assert!(script.complete(), "{:?}", script.failure);
    assert!(!script.written.iter().any(|f| f["method"] == "session/fork"));
}

/// A conversation from before per-thread app-data folders is still in the profile's shared
/// `antigravity-acp/`: the resume copies it, with its brain, into the thread's folder before
/// `session/resume` goes, and leaves the shared copy as it was.
#[tokio::test]
async fn antigravity_resume_copies_a_legacy_conversation_into_the_thread_folder() {
    let profile =
        std::env::temp_dir().join(format!("conn-agy-migrate-{}", conn_support::uuid_v4()));
    let id = "00000000-0000-4000-8000-0000000000aa";
    let legacy = profile.join("antigravity-acp");
    std::fs::create_dir_all(legacy.join("conversations")).unwrap();
    std::fs::write(legacy.join(format!("conversations/{id}.db")), "db").unwrap();
    std::fs::create_dir_all(legacy.join(format!("brain/{id}"))).unwrap();
    std::fs::write(legacy.join(format!("brain/{id}/notes.md")), "n").unwrap();
    let slot = profile.join("threads/0123456789abcdef01234567");
    std::fs::create_dir_all(&slot).unwrap();

    let mut fixture = antigravity_turn_with_thinking_level();
    fixture["profile"] = json!(profile.to_str().unwrap());
    fixture["appData"] = json!(slot.to_str().unwrap());
    let calls = fixture["calls"].as_array_mut().unwrap();
    let at = calls
        .iter()
        .position(|c| c["method"] == "startTurn")
        .unwrap();
    let mut thread = calls[at]["input"]["providerThread"].clone();
    thread["nativeThreadRef"]["nativeId"] = json!(id);
    calls.truncate(at);
    calls.push(json!({"method": "resumeThread", "input": {"providerThread": thread}}));
    let script = fixture["transcripts"][0].as_array_mut().unwrap();
    let init = script
        .iter_mut()
        .find(|r| r["frame"]["method"] == "initialize" && r["frame"]["kind"] == "response")
        .unwrap();
    init["frame"]["result"]["agentCapabilities"]["sessionCapabilities"]["resume"] = json!({});
    let at = script
        .iter()
        .position(|r| r["frame"]["params"]["configId"] == "thought_level")
        .unwrap();
    script.truncate(at);
    script.push(wire_request("session/resume", json!("<any>")));
    script.push(json!({"type": "emit_inbound", "frame": {"kind": "response",
        "method": "session/resume",
        "error": {"code": -32002, "message": "stop here"}}}));
    let run = replay(&crate::antigravity::ANTIGRAVITY, &fixture).await;
    assert_eq!(run.errors.len(), 1, "{:?}", run.errors);
    assert_eq!(
        std::fs::read_to_string(slot.join(format!("conversations/{id}.db"))).unwrap(),
        "db"
    );
    assert!(slot.join(format!("brain/{id}/notes.md")).is_file());
    assert!(legacy.join(format!("conversations/{id}.db")).is_file());
    assert!(legacy.join(format!("brain/{id}/notes.md")).is_file());
    std::fs::remove_dir_all(&profile).unwrap();
}

/// agy 1.5.26 loads client MCP servers lazily unless `session/new` names them in
/// `_meta.antigravity.eagerMcpServers`: the session names Conn's server there. Its entry is
/// the stdio bridge without a bearer even though agy offers HTTP (Conn's divergence from T3:
/// agy resumes other threads' conversations, and their persisted `conn` entries, in-process).
#[tokio::test]
async fn antigravity_1_5_26_session_loads_the_conn_mcp_server_eagerly() {
    let mut fixture = antigravity_turn_with_thinking_level();
    fixture["mcpServers"] = json!([{"name": "conn", "url": "http://127.0.0.1:1/mcp",
        "headers": [["Authorization", "Bearer t"]]}]);
    let script = fixture["transcripts"][0].as_array_mut().unwrap();
    let init = script
        .iter_mut()
        .find(|r| r["frame"]["method"] == "initialize" && r["frame"]["kind"] == "response")
        .unwrap();
    init["frame"]["result"]["agentInfo"]["version"] = json!("1.5.26");
    init["frame"]["result"]["agentCapabilities"]["mcpCapabilities"] = json!({"http": true});
    let new = script
        .iter_mut()
        .find(|r| r["frame"]["method"] == "session/new" && r["frame"]["kind"] == "request")
        .unwrap();
    new["frame"]["params"] = json!("<any>");
    let run = replay(&crate::antigravity::ANTIGRAVITY, &fixture).await;
    assert!(run.errors.is_empty(), "{:?}", run.errors);
    let script = crate::lock(&run.script);
    assert!(script.complete(), "{:?}", script.failure);
    let params = &script
        .written
        .iter()
        .find(|f| f["method"] == "session/new")
        .unwrap()["params"];
    assert_eq!(
        params["_meta"]["antigravity"]["eagerMcpServers"],
        json!(["conn"])
    );
    assert_eq!(
        params["mcpServers"][0]["env"],
        json!([
            {"name": "ELECTRON_RUN_AS_NODE", "value": "1"},
            {"name": "T3_ACP_MCP_ENDPOINT", "value": "http://127.0.0.1:1/mcp"}
        ])
    );
    assert_eq!(params["mcpServers"][0]["args"], json!(["acp-mcp-bridge"]));
    assert!(params["mcpServers"][0].get("type").is_none());
    assert!(!params.to_string().contains("Bearer"), "{params}");
}

#[tokio::test]
async fn antigravity_reports_typed_limits_and_native_usage() {
    for reason in ["max_tokens", "max_turn_requests", "refusal"] {
        let mut fixture = antigravity_turn_with_thinking_level();
        let frame = fixture["transcripts"][0]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|v| v["frame"]["method"] == "session/prompt" && v["frame"]["kind"] == "response")
            .unwrap();
        frame["frame"]["result"] = json!({"stopReason":reason,"usage":{"inputTokens":163,"outputTokens":40,"cachedReadTokens":12,"thoughtTokens":32}});
        let run = replay(&crate::antigravity::ANTIGRAVITY, &fixture).await;
        assert!(run.errors.is_empty(), "{:?}", run.errors);
        let terminal = run
            .events
            .iter()
            .find(|e| e["type"] == "turn.terminal")
            .unwrap();
        assert_eq!(terminal["status"], "failed");
        if reason == "refusal" {
            assert_eq!(terminal["failure"]["class"], "usage_limit");
        }
        let usage = run
            .events
            .iter()
            .find_map(|e| e["providerTurn"].get("turnTokenUsage"))
            .unwrap();
        assert_eq!(usage["inputTokens"], 175);
        assert_eq!(usage["outputTokens"], 40);
        assert_eq!(usage["reasoningTokens"], 32);
        assert_eq!(usage["usageStatus"], "partial");
    }
}

#[tokio::test]
async fn app_context_reaches_the_grok_prompt_as_external_text() {
    let mut fixture = read_golden("grok", "simple");
    let call = fixture["calls"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|c| c["method"] == "startTurn")
        .unwrap();
    call["input"]["appContext"] = json!([{"key":"card","text":"selected value"}]);
    let prompt = fixture["transcripts"][0]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|e| e["frame"]["method"] == "session/prompt" && e["frame"]["kind"] == "request")
        .unwrap();
    prompt["frame"]["params"]["prompt"]
        .as_array_mut()
        .unwrap()
        .insert(
            0,
            json!({"type":"text","text":"<external_card>selected value</external_card>"}),
        );
    let run = replay(&crate::flavor::GROK, &fixture).await;
    assert!(run.errors.is_empty(), "{:?}", run.errors);
    assert!(crate::lock(&run.script).complete());
}

#[tokio::test(start_paused = true)]
async fn active_steers_use_the_native_route_and_keep_the_original_turn() {
    for (is_grok, mut fixture) in [
        (true, read_golden("grok", "simple")),
        (false, antigravity_turn_with_thinking_level()),
    ] {
        fixture["attachmentsDir"] = json!("/test-attachments");
        let calls = fixture["calls"].as_array_mut().unwrap();
        let pos = calls
            .iter()
            .position(|c| c["method"] == "startTurn")
            .unwrap();
        let initial_text = calls[pos]["input"]["message"]["text"].clone();
        let mut steer = calls[pos].clone();
        steer["method"] = json!("steerTurn");
        steer["input"]["message"]["text"] = json!("adjust course");
        steer["input"]["message"]["attachments"] = json!([{"type":"file","id":"archive","name":"reports.zip","mimeType":"application/zip","sizeBytes":5}]);
        let text = "adjust course\n\n[Attached file \"reports.zip\" is saved at: /test-attachments/archive.zip]";
        calls.insert(pos + 1, steer);
        if !is_grok {
            let mut second = calls[pos + 1].clone();
            second["input"]["message"]["messageId"] = json!("second");
            second["input"]["message"]["text"] = json!("one more");
            second["input"]["message"]["attachments"] = json!([]);
            calls.insert(pos + 2, second);
        }
        let script = fixture["transcripts"][0].as_array_mut().unwrap();
        let init = script
            .iter_mut()
            .find(|r| r["frame"]["method"] == "initialize" && r["frame"]["kind"] == "response")
            .unwrap();
        init["frame"]["result"]["agentInfo"]["version"] = json!("1.5.11");
        let prompt = script
            .iter()
            .position(|r| {
                r["frame"]["method"] == "session/prompt" && r["frame"]["kind"] == "request"
            })
            .unwrap();
        let session = script
            .iter()
            .find(|r| r["frame"]["method"] == "session/new" && r["frame"]["kind"] == "response")
            .unwrap()["frame"]["result"]["sessionId"]
            .clone();
        let (method, params, result) = if is_grok {
            (
                "_x.ai/interject",
                json!({"sessionId":session,"text":text}),
                json!({"result":{"status":"queued"}}),
            )
        } else {
            // A failed response to the superseded first prompt is not the new turn outcome.
            (
                "session/prompt",
                json!({"sessionId":session,"prompt":[{"type":"text","text":text}]}),
                json!({"stopReason":"refusal","usage":{"inputTokens":999,"outputTokens":100}}),
            )
        };
        script.splice(prompt+1..prompt+1,[json!({"type":"expect_outbound","frame":{"kind":"request","method":method,"params":params}}),
            json!({"type":"emit_inbound","frame":{"kind":"response","method":method,"result":result}})]);
        if !is_grok {
            // A's user echo admits B before A has finished. A delayed refusal for A
            // cannot settle the turn after B's own correlated response.
            script.splice(prompt + 3..prompt + 3, [
                json!({"type":"emit_inbound","frame":{"kind":"notification","method":"session/update",
                    "params":{"sessionId":session,"update":{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":text}}}}}),
                wire_request(method, json!({"sessionId":session,"prompt":[{"type":"text","text":"one more"}]})),
                wire_result(method, json!({"stopReason":"refusal"})),
            ]);
        }
        if !is_grok {
            script.insert(prompt + 1, user_echo(&session, &initial_text));
        }
        let flavor = if is_grok {
            &crate::flavor::GROK
        } else {
            &crate::antigravity::ANTIGRAVITY
        };
        let run = replay(flavor, &fixture).await;
        assert!(
            run.errors.is_empty(),
            "{:?}; wire: {:?}",
            run.errors,
            crate::lock(&run.script).failure
        );
        let script = crate::lock(&run.script);
        assert!(script.complete(), "{:?}", script.failure);
        let terminals: Vec<_> = run
            .events
            .iter()
            .filter(|e| e["type"] == "turn.terminal")
            .collect();
        assert_eq!(terminals.len(), 1);
        assert_eq!(terminals[0]["status"], "completed");
    }
}

#[tokio::test(start_paused = true)]
#[ignore = "legacy blocking steer_turn receipt behavior"]
async fn antigravity_declines_busy_steers_in_order_and_stops_the_original_prompt() {
    for (stop, original_busy) in [(true, false), (false, false), (true, true)] {
        let mut fixture = antigravity_turn_with_thinking_level();
        let mut calls = fixture["calls"].as_array().unwrap().clone();
        let start = calls.last().unwrap().clone();
        for (message_id, text) in [("a", "first steer"), ("b", "second steer")] {
            let mut steer = start.clone();
            steer["method"] = json!("steerTurn");
            steer["input"]["message"]["messageId"] = json!(message_id);
            steer["input"]["message"]["text"] = json!(text);
            calls.push(steer);
        }
        let script = fixture["transcripts"][0].as_array_mut().unwrap();
        let init = script
            .iter_mut()
            .find(|r| r["frame"]["method"] == "initialize" && r["frame"]["kind"] == "response")
            .unwrap();
        init["frame"]["result"]["agentInfo"]["version"] = json!("1.5.11");
        let prompt = script
            .iter()
            .position(|r| r["frame"]["method"] == "session/prompt")
            .unwrap();
        let session = script
            .iter()
            .find(|r| r["frame"]["kind"] == "response" && r["frame"]["method"] == "session/new")
            .unwrap()["frame"]["result"]["sessionId"]
            .clone();
        let close = script.split_off(script.len() - 2);
        script.truncate(prompt + 1);
        if !original_busy {
            script.push(user_echo(&session, &start["input"]["message"]["text"]));
            script.push(wire_request(
                "session/prompt",
                json!({"sessionId":session,"prompt":[{"type":"text","text":"first steer"}]}),
            ));
        }
        // For Stop, the original native request remains outstanding after A is rejected.
        // For failure, its earlier refusal must be retained until the outcome of A is known.
        if !stop {
            script.push(wire_result(
                "session/prompt",
                json!({"stopReason":"refusal"}),
            ));
        }
        script.push(json!({"type":"emit_inbound","frame":{"kind":"response","method":"session/prompt",
            "pendingRequestIndex":usize::from(stop && !original_busy),"error":{"code":-32603,"message":"Agent is already processing a request."}}}));
        if stop {
            let turn = crate::testing::turn_input(&start["input"]);
            let native = format!(
                "{}:turn:{}",
                session.as_str().unwrap(),
                turn.provider_turn_ordinal
            );
            let id = conn_provider_support::ids::provider_turn_id(
                "antigravity",
                &format!("provider-instance:antigravity:{native}"),
            );
            calls.push(json!({"method":"interruptTurn","input":{"providerThread":start["input"]["providerThread"],"providerTurnId":id}}));
            script.push(json!({"type":"expect_outbound","frame":{"kind":"notification","method":"session/cancel","params":{"sessionId":session}}}));
            if !original_busy {
                script.push(wire_result(
                    "session/prompt",
                    json!({"stopReason":"cancelled"}),
                ));
            }
        }
        script.extend(close);
        fixture["calls"] = Value::Array(calls);
        let run = replay(&crate::antigravity::ANTIGRAVITY, &fixture).await;
        assert_eq!(run.errors.len(), 2, "{:?}", run.errors);
        assert!(
            run.errors[0].contains(if original_busy {
                "awaiting delivery"
            } else {
                "already processing"
            }),
            "{:?}",
            run.errors
        );
        assert!(run.errors[1].starts_with("steerTurn:"), "{:?}", run.errors);
        let script = crate::lock(&run.script);
        assert!(script.complete(), "{:?}", script.failure);
        assert_eq!(
            script
                .written
                .iter()
                .filter(|r| r["method"] == "session/prompt")
                .count(),
            if original_busy { 1 } else { 2 }
        );
        let terminals: Vec<_> = run
            .events
            .iter()
            .filter(|e| e["type"] == "turn.terminal")
            .collect();
        assert_eq!(terminals.len(), 1, "{terminals:?}");
        assert_eq!(
            terminals[0]["status"],
            if stop { "interrupted" } else { "failed" }
        );
    }
}

#[tokio::test]
async fn antigravity_questions_round_trip_under_full_access() {
    for form in [true, false] {
        let mut fixture = antigravity_turn_with_thinking_level();
        let calls = fixture["calls"].as_array_mut().unwrap();
        let pos = calls
            .iter()
            .position(|c| c["method"] == "startTurn")
            .unwrap();
        let script = fixture["transcripts"][0].as_array_mut().unwrap();
        let prompt = script
            .iter()
            .position(|r| {
                r["frame"]["method"] == "session/prompt" && r["frame"]["kind"] == "request"
            })
            .unwrap();
        let session = script
            .iter()
            .find(|r| r["frame"]["method"] == "session/new" && r["frame"]["kind"] == "response")
            .unwrap()["frame"]["result"]["sessionId"]
            .clone();
        let (method, params, answers, reply) = if form {
            (
                "elicitation/create",
                json!({"mode":"form","message":"Choose","requestedSchema":{"type":"object","properties":{"amount":{"type":"integer"}},"required":["amount"]}}),
                json!({"amount":"2"}),
                json!({"action":"accept","content":{"amount":2}}),
            )
        } else {
            (
                "session/request_permission",
                json!({"sessionId":session,"toolCall":{"toolCallId":"interaction_q","title":"Choice"},"options":[{"kind":"allow_once","optionId":"a","name":"A"},{"kind":"allow_once","optionId":"b","name":"B"}]}),
                json!({"interaction_q":"b"}),
                json!({"outcome":{"outcome":"selected","optionId":"b"}}),
            )
        };
        fixture["calls"].as_array_mut().unwrap().insert(
            pos + 1,
            json!({"method":"respondToRuntimeRequest","input":{"answers":answers}}),
        );
        let script = fixture["transcripts"][0].as_array_mut().unwrap();
        script.splice(prompt+1..prompt+1,[json!({"type":"emit_inbound","frame":{"kind":"request","method":method,"params":params}}),
            json!({"type":"expect_outbound","frame":{"kind":"response","method":method,"result":reply}})]);
        let run = tokio::time::timeout(
            Duration::from_secs(4),
            replay(&crate::antigravity::ANTIGRAVITY, &fixture),
        )
        .await
        .expect("agent must wait for human answers");
        assert!(run.errors.is_empty(), "{:?}", run.errors);
        assert!(
            crate::lock(&run.script).complete(),
            "{:?}",
            crate::lock(&run.script).failure
        );
        assert!(
            run.events
                .iter()
                .any(|e| e["type"] == "runtime_request.updated"
                    && e["runtimeRequest"]["status"] == "pending")
        );
    }
}

#[tokio::test]
async fn fork_negotiates_native_session_and_uses_the_child_for_the_next_prompt() {
    let mut fixture = read_golden("grok", "simple");
    let calls = fixture["calls"].as_array_mut().unwrap();
    let at = calls
        .iter()
        .position(|c| c["method"] == "startTurn")
        .unwrap();
    let source = calls[at]["input"]["providerThread"].clone();
    calls[at]["input"]["providerThread"]["nativeThreadRef"]["nativeId"] = json!("forked");
    calls.insert(at,json!({"method":"forkThread","input":{"sourceProviderThread":source,"targetThreadId":"child"}}));
    let entries = fixture["transcripts"][0].as_array_mut().unwrap();
    let new = entries
        .iter()
        .position(|r| r["frame"]["method"] == "session/new" && r["frame"]["kind"] == "response")
        .unwrap();
    let mut child = entries[new]["frame"]["result"].clone();
    let source = child["sessionId"].clone();
    child["sessionId"] = json!("forked");
    let init = entries
        .iter_mut()
        .find(|r| r["frame"]["method"] == "initialize" && r["frame"]["kind"] == "response")
        .unwrap();
    init["frame"]["result"]["agentCapabilities"]["sessionCapabilities"]["fork"] = json!({});
    let prompt = entries
        .iter()
        .position(|r| r["frame"]["method"] == "session/prompt" && r["frame"]["kind"] == "request")
        .unwrap();
    for r in &mut entries[prompt..] {
        if r["frame"]["params"]["sessionId"] == source {
            r["frame"]["params"]["sessionId"] = json!("forked");
        }
    }
    entries.splice(prompt..prompt,[json!({"type":"expect_outbound","frame":{"kind":"request","method":"session/fork","params":"<any>"}}),
        json!({"type":"emit_inbound","frame":{"kind":"response","method":"session/fork","result":child}})]);
    let run = replay(&crate::flavor::GROK, &fixture).await;
    assert!(run.errors.is_empty(), "{:?}", run.errors);
    let script = crate::lock(&run.script);
    assert!(script.complete(), "{:?}", script.failure);
    assert_eq!(
        script
            .written
            .iter()
            .find(|v| v["method"] == "session/fork")
            .unwrap()["params"]["sessionId"],
        source
    );
    assert_eq!(
        script
            .written
            .iter()
            .find(|v| v["method"] == "session/prompt")
            .unwrap()["params"]["sessionId"],
        "forked"
    );
}

#[tokio::test(start_paused = true)]
async fn antigravity_watchdog_retires_an_unresponsive_live_prompt() {
    let mut fixture = antigravity_turn_with_thinking_level();
    fixture["calls"]
        .as_array_mut()
        .unwrap()
        .push(json!({"method":"advanceTime","input":{"seconds":901}}));
    let entries = fixture["transcripts"][0].as_array_mut().unwrap();
    let prompt = entries
        .iter()
        .position(|r| r["frame"]["method"] == "session/prompt" && r["frame"]["kind"] == "request")
        .unwrap();
    // The simulated agent remains alive with its stdin open and sends no response.
    entries.truncate(prompt + 1);
    let run = replay(&crate::antigravity::ANTIGRAVITY, &fixture).await;
    assert!(run.errors.is_empty(), "{:?}", run.errors);
    let failed = run
        .events
        .iter()
        .find(|e| e["type"] == "turn.terminal")
        .expect("terminal inactivity failure");
    assert_eq!(failed["status"], "failed");
    assert!(
        failed["failure"]["message"]
            .as_str()
            .unwrap()
            .contains("15 minutes")
    );
}

fn snapshot_update(session: &str, update: Value) -> Value {
    json!({"type":"emit_inbound","frame":{"kind":"notification","method":"session/update","params":{
        "sessionId":session,"_meta":{"isReplay":true},"update":update
    }}})
}

#[tokio::test]
async fn grok_snapshot_loads_only_its_native_transcript_and_caches_stable_ids() {
    let mut fixture = read_golden("grok", "simple");
    let calls = fixture["calls"].as_array_mut().unwrap();
    let mut thread =
        calls.iter().find(|c| c["method"] == "startTurn").unwrap()["input"]["providerThread"]
            .clone();
    let native = "saved-snapshot";
    thread["nativeThreadRef"]["nativeId"] = json!(native);
    thread["appThreadId"] = Value::Null; // older strong refs fall back to the opened application thread
    calls.retain(|c| c["method"] == "openSession" || c["method"] == "ensureThread");
    let app_thread = calls[1]["input"]["threadId"].clone();
    let read = json!({"method":"readThreadSnapshot","input":{"providerThread":thread}});
    calls.extend([read.clone(), read]);
    let entries = fixture["transcripts"][0].as_array_mut().unwrap();
    let init = entries
        .iter_mut()
        .find(|r| r["frame"]["method"] == "initialize" && r["frame"]["kind"] == "response")
        .unwrap();
    init["frame"]["result"]["agentCapabilities"]["loadSession"] = json!(true);
    let prompt = entries
        .iter()
        .position(|r| r["frame"]["method"] == "session/prompt")
        .unwrap();
    entries.truncate(prompt);
    entries.extend([
        wire_request("session/load",json!("<any>")),
        snapshot_update(native,json!({"sessionUpdate":"user_message_chunk","messageId":"u","content":{"type":"text","text":"hello"}})),
        snapshot_update(native,json!({"sessionUpdate":"user_message_chunk","messageId":"u","content":{"type":"text","text":" there"}})),
        snapshot_update("foreign",json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"another session"}})),
        snapshot_update(native,json!({"sessionUpdate":"agent_thought_chunk","messageId":"r","content":{"type":"text","text":"working"}})),
        snapshot_update(native,json!({"sessionUpdate":"agent_message_chunk","messageId":"a","content":{"type":"text","text":"partial"}})),
        snapshot_update(native,json!({"sessionUpdate":"agent_message","messageId":"a","content":[{"type":"text","text":"final answer"}]})),
        snapshot_update(native,json!({"sessionUpdate":"tool_call","toolCallId":"tool","title":"open"})),
        snapshot_update(native,json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"anonymous"}})),
        snapshot_update(native,json!({"sessionUpdate":"plan","entries":[]})),
        snapshot_update(native,json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"next"}})),
        wire_result("session/load",json!({"sessionId":native})),
        wire_request("session/close",json!({"sessionId":native})),
        wire_result("session/close",json!({})),
        json!({"type":"runtime_exit","status":"success"}),
    ]);
    let run = replay(&crate::flavor::GROK, &fixture).await;
    assert!(run.errors.is_empty(), "{:?}", run.errors);
    let script = crate::lock(&run.script);
    assert!(script.complete(), "{:?}", script.failure);
    let loads: Vec<_> = script
        .written
        .iter()
        .filter(|r| r["method"] == "session/load")
        .collect();
    assert_eq!(loads.len(), 1);
    assert_eq!(loads[0]["params"]["sessionId"], native);
    assert_eq!(run.snapshots.len(), 2);
    for snapshot in &run.snapshots {
        let texts: Vec<_> = snapshot.messages.iter().map(|m| m.text.as_str()).collect();
        assert_eq!(
            texts,
            [
                "hello there",
                "working",
                "final answer",
                "anonymous",
                "next"
            ]
        );
        let roles: Vec<_> = snapshot
            .messages
            .iter()
            .map(|m| conn_contract::to_json(m)["role"].clone())
            .collect();
        assert_eq!(
            roles,
            json!(["user", "assistant", "assistant", "assistant", "assistant"])
                .as_array()
                .unwrap()
                .as_slice()
        );
        assert_eq!(
            snapshot.reasoning_message_ids,
            [snapshot.messages[1].id.to_string()]
        );
        let id = conn_provider_support::ids::message_from_item(
            "grok",
            "provider-instance:grok:saved-snapshot:history:thought:message:r",
        );
        assert_eq!(snapshot.reasoning_message_ids, [id]);
        assert!(
            snapshot
                .messages
                .iter()
                .all(|m| m.thread_id == app_thread.as_str().unwrap() && !m.streaming)
        );
        assert_eq!(
            conn_contract::to_json(&snapshot.provider_thread)["status"],
            "idle"
        );
        assert!(snapshot.provider_turns.is_empty() && snapshot.runtime_requests.is_empty());
    }
    assert_eq!(
        conn_contract::to_json(&run.snapshots[0].messages),
        conn_contract::to_json(&run.snapshots[1].messages)
    );
    assert!(
        !run.events
            .iter()
            .any(|event| event["type"] == "message.updated")
    );
}

#[tokio::test]
async fn a_prompt_after_a_foreign_snapshot_reactivates_its_own_native_conversation() {
    let mut fixture = read_golden("grok", "simple");
    let calls = fixture["calls"].as_array_mut().unwrap();
    let start = calls
        .iter()
        .position(|c| c["method"] == "startTurn")
        .unwrap();
    let mut thread = calls[start]["input"]["providerThread"].clone();
    let original = thread["nativeThreadRef"]["nativeId"].clone();
    thread["nativeThreadRef"]["nativeId"] = json!("saved");
    calls.insert(
        start,
        json!({"method":"readThreadSnapshot","input":{"providerThread":thread}}),
    );
    let entries = fixture["transcripts"][0].as_array_mut().unwrap();
    let init = entries
        .iter_mut()
        .find(|r| r["frame"]["method"] == "initialize" && r["frame"]["kind"] == "response")
        .unwrap();
    init["frame"]["result"]["agentCapabilities"]["loadSession"] = json!(true);
    let prompt = entries
        .iter()
        .position(|r| r["frame"]["method"] == "session/prompt")
        .unwrap();
    entries.splice(
        prompt..prompt,
        [
            wire_request("session/load", json!("<any>")),
            wire_result("session/load", json!({"sessionId":"saved"})),
            wire_request("session/load", json!("<any>")),
            wire_result("session/load", json!({"sessionId":original})),
        ],
    );
    let run = replay(&crate::flavor::GROK, &fixture).await;
    assert!(run.errors.is_empty(), "{:?}", run.errors);
    let script = crate::lock(&run.script);
    assert!(script.complete(), "{:?}", script.failure);
    let route: Vec<_> = script
        .written
        .iter()
        .filter(|r| r["method"] == "session/load" || r["method"] == "session/prompt")
        .map(|r| r["params"]["sessionId"].clone())
        .collect();
    assert_eq!(route, vec![json!("saved"), original.clone(), original]);
}

#[tokio::test(start_paused = true)]
async fn a_snapshot_needs_the_end_of_replay_before_it_can_return_rows() {
    let mut fixture = read_golden("grok", "simple");
    let calls = fixture["calls"].as_array_mut().unwrap();
    let mut thread =
        calls.iter().find(|c| c["method"] == "startTurn").unwrap()["input"]["providerThread"]
            .clone();
    thread["nativeThreadRef"]["nativeId"] = json!("unconfirmed");
    calls.retain(|c| c["method"] == "openSession" || c["method"] == "ensureThread");
    calls.push(json!({"method":"readThreadSnapshot","input":{"providerThread":thread}}));
    let entries = fixture["transcripts"][0].as_array_mut().unwrap();
    let init = entries
        .iter_mut()
        .find(|r| r["frame"]["method"] == "initialize" && r["frame"]["kind"] == "response")
        .unwrap();
    init["frame"]["result"]["agentCapabilities"]["loadSession"] = json!(true);
    let prompt = entries
        .iter()
        .position(|r| r["frame"]["method"] == "session/prompt")
        .unwrap();
    let close = entries
        .iter()
        .position(|r| r["frame"]["method"] == "session/close")
        .unwrap();
    entries.splice(prompt..close, [
        wire_request("session/load",json!("<any>")),
        snapshot_update("unconfirmed",json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"only the first row"}})),
    ]);
    let run = replay(&crate::flavor::GROK, &fixture).await;
    assert!(run.snapshots.is_empty());
    assert_eq!(run.errors.len(), 1);
    assert!(run.errors[0].contains("timed out"), "{:?}", run.errors);
    let script = crate::lock(&run.script);
    assert!(script.complete(), "{:?}", script.failure);
}

#[tokio::test]
async fn grok_snapshots_keep_live_app_ids_and_respect_missing_load_capability() {
    for supported in [true, false] {
        let mut fixture = read_golden("grok", "simple");
        let calls = fixture["calls"].as_array_mut().unwrap();
        let input = calls.iter().find(|c| c["method"] == "startTurn").unwrap()["input"].clone();
        calls.push(json!({"method":"readThreadSnapshot","input":{"providerThread":input["providerThread"],"expectedCapability":supported}}));
        let init = fixture["transcripts"][0]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|r| r["frame"]["method"] == "initialize" && r["frame"]["kind"] == "response")
            .unwrap();
        init["frame"]["result"]["agentCapabilities"]["loadSession"] = json!(supported);
        let run = replay(&crate::flavor::GROK, &fixture).await;
        let script = crate::lock(&run.script);
        assert!(script.complete(), "{:?}", script.failure);
        assert!(!script.written.iter().any(|r| r["method"] == "session/load"));
        if supported {
            assert!(run.errors.is_empty(), "{:?}", run.errors);
            let snapshot = &run.snapshots[0];
            let live: Vec<_> = run
                .events
                .iter()
                .filter(|e| e["type"] == "message.updated" && e["message"]["streaming"] == false)
                .collect();
            assert!(!live.is_empty());
            assert_eq!(
                snapshot.messages[0].id,
                input["message"]["messageId"].as_str().unwrap()
            );
            for event in live {
                assert!(
                    snapshot
                        .messages
                        .iter()
                        .any(|m| m.id == event["message"]["id"].as_str().unwrap()
                            && m.text == event["message"]["text"])
                );
            }
        } else {
            assert!(run.snapshots.is_empty());
            assert_eq!(run.errors.len(), 1);
            assert!(
                run.errors[0].contains("read_thread_snapshot"),
                "{:?}",
                run.errors
            );
        }
    }
}

#[tokio::test]
async fn grok_structured_native_completions_distinguish_absent_zero_and_nonzero_exit_codes() {
    use conn_provider::NativeCommandOutput;
    for (code, status, output) in [
        (Some(1), "failed", "EADDRINUSE\n"),
        (Some(0), "completed", "all done\n"),
        (None, "completed", "all done\n"),
    ] {
        let mut fixture = read_golden("grok", "grok_background_bash");
        let tape = fixture["transcripts"][0].as_array_mut().unwrap();
        let at = tape
            .iter()
            .position(|r| r["frame"]["method"] == "_x.ai/task_completed")
            .unwrap();
        let mut terminal = tape[at].clone();
        let snapshot = tape[at]["frame"]["params"]["update"]["task_snapshot"]
            .as_object_mut()
            .unwrap();
        snapshot.remove("exit_code");
        snapshot.remove("output");
        let snapshot = terminal["frame"]["params"]["update"]["task_snapshot"]
            .as_object_mut()
            .unwrap();
        if let Some(code) = code {
            snapshot.insert("exit_code".into(), json!(code));
        } else {
            snapshot.remove("exit_code");
        }
        snapshot.insert("output".into(), json!(output));
        let mut empty = terminal.clone();
        let empty_snapshot = empty["frame"]["params"]["update"]["task_snapshot"]
            .as_object_mut()
            .unwrap();
        empty_snapshot.remove("exit_code");
        empty_snapshot.insert("output".into(), json!(""));
        let mut poorer = empty.clone();
        poorer["frame"]["params"]["update"]["task_snapshot"]["output"] = json!(&output[..2]);
        let mut duplicate = empty.clone();
        duplicate["frame"]["params"]["update"]["task_snapshot"]["output"] = json!(output);
        tape.splice(
            at + 1..at + 1,
            [empty.clone(), terminal, poorer, duplicate, empty],
        );
        let run = replay(&crate::flavor::GROK, &fixture).await;
        assert!(run.errors.is_empty(), "{:?}", run.errors);
        let script = crate::lock(&run.script);
        assert!(script.complete(), "{:?}", script.failure);
        let [(evidence, row)] = run.confirmed_exits.as_slice() else {
            panic!("expected one structured result: {:?}", run.confirmed_exits)
        };
        assert_eq!(evidence.exit_code, code);
        assert_eq!(evidence.output, NativeCommandOutput::Initial);
        assert_eq!(row["status"], status);
        assert_eq!(row["output"], output);
        let earlier = run
            .events
            .iter()
            .find(|e| {
                e["type"] == "turn_item.updated"
                    && e["turnItem"]["id"] == row["id"]
                    && e["turnItem"]["status"] == "completed"
            })
            .unwrap();
        assert_eq!(earlier["turnItem"]["runId"], row["runId"]);
        assert_eq!(earlier["turnItem"]["nativeItemRef"], row["nativeItemRef"]);
    }
}

#[tokio::test(start_paused = true)]
async fn grok_load_uses_replay_progress_and_survives_a_late_real_response() {
    let mut fixture = read_golden("grok", "simple");
    let calls = fixture["calls"].as_array_mut().unwrap();
    let at = calls
        .iter()
        .position(|c| c["method"] == "startTurn")
        .unwrap();
    let thread = &mut calls[at]["input"]["providerThread"];
    thread["nativeThreadRef"]["nativeId"] = json!("restored");
    let thread = thread.clone();
    calls.insert(
        at,
        json!({"method":"resumeThread","input":{"providerThread":thread}}),
    );
    let entries = fixture["transcripts"][0].as_array_mut().unwrap();
    let init = entries
        .iter_mut()
        .find(|r| r["frame"]["method"] == "initialize" && r["frame"]["kind"] == "response")
        .unwrap();
    init["frame"]["result"]["agentCapabilities"]["loadSession"] = json!(true);
    init["frame"]["result"]["agentCapabilities"]["sessionCapabilities"]["resume"] = Value::Null;
    let prompt = entries
        .iter()
        .position(|r| r["frame"]["method"] == "session/prompt" && r["frame"]["kind"] == "request")
        .unwrap();
    for r in &mut entries[prompt..] {
        if r["frame"]["params"].get("sessionId").is_some() {
            r["frame"]["params"]["sessionId"] = json!("restored");
        }
    }
    entries.insert(
        prompt + 1,
        wire_result("session/load", json!({"sessionId":"restored"})),
    );
    entries.splice(prompt..prompt,[wire_request("session/load",json!("<any>")),
        json!({"type":"emit_inbound","frame":{"kind":"notification","method":"session/update","params":{"sessionId":"restored","_meta":{"isReplay":true},"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"history sentinel"}}}}})]);
    let run = replay(&crate::flavor::GROK, &fixture).await;
    assert!(run.errors.is_empty(), "{:?}", run.errors);
    let script = crate::lock(&run.script);
    assert!(script.complete(), "{:?}", script.failure);
    assert!(
        !run.events
            .iter()
            .any(|e| e.to_string().contains("history sentinel"))
    );
}

#[tokio::test]
async fn a_settled_grok_command_holds_the_lane_until_explicit_stop() {
    let mut fixture = read_golden("grok", "grok_background_bash");
    let calls = fixture["calls"].as_array_mut().unwrap();
    let first = calls
        .iter()
        .position(|r| r["method"] == "startTurn")
        .unwrap();
    calls.truncate(first + 1);
    calls.push(json!({"method":"stopSettledWork","input":calls[first]["input"]}));
    fixture["gates"] = json!([]);
    // The transcript next reports completion of the native task. Test the real
    // command roster before that notification, once its foreground run has ended.
    let script = fixture["transcripts"][0].as_array_mut().unwrap();
    let end = script
        .iter()
        .position(|r| r["frame"]["method"] == "_x.ai/task_completed")
        .unwrap();
    script.truncate(end);
    let run = replay(&crate::flavor::GROK, &fixture).await;
    assert!(run.errors.is_empty(), "{:?}", run.errors);
    assert!(crate::lock(&run.script).complete());
}

#[tokio::test(start_paused = true)]
async fn antigravity_releases_a_silent_foreground_command_after_its_bounded_hold() {
    let mut fixture = antigravity_turn_with_thinking_level();
    let script = fixture["transcripts"][0].as_array_mut().unwrap();
    let prompt = script
        .iter()
        .position(|r| r["frame"]["method"] == "session/prompt" && r["frame"]["kind"] == "request")
        .unwrap();
    let reply = script
        .iter()
        .position(|r| r["frame"]["method"] == "session/prompt" && r["frame"]["kind"] == "response")
        .unwrap();
    let session = script
        .iter()
        .find(|r| r["frame"]["method"] == "session/new" && r["frame"]["kind"] == "response")
        .unwrap()["frame"]["result"]["sessionId"]
        .clone();
    script.splice(prompt+1..reply,[json!({"type":"emit_inbound","frame":{"kind":"notification","method":"session/update","params":{"sessionId":session,"update":{"sessionUpdate":"tool_call","toolCallId":"native-command","title":"Run command","kind":"execute","status":"in_progress","rawInput":{"CommandLine":"build","WaitMsBeforeAsync":1000}}}}})]);
    let calls = fixture["calls"].as_array_mut().unwrap();
    calls.extend([
        json!({"method":"advanceTime","input":{"seconds":1799}}),
        json!({"method":"checkActive"}),
        json!({"method":"advanceTime","input":{"seconds":2}}),
    ]);
    let run = replay(&crate::antigravity::ANTIGRAVITY, &fixture).await;
    assert!(run.errors.is_empty(), "{:?}", run.errors);
    assert!(
        run.events
            .iter()
            .any(|e| e["type"] == "turn.terminal" && e["status"] == "completed")
    );
}

#[tokio::test]
async fn antigravity_read_text_file_resolves_relative_paths_and_allows_dotdot_filenames() {
    let base = std::env::temp_dir().join(format!(
        "conn-acp-fs-{}",
        conn_provider_support::ids::Env::uuid(&mut conn_provider_support::ids::SystemEnv)
    ));
    let workspace = base.join("ws");
    std::fs::create_dir_all(workspace.join("src")).unwrap();
    std::fs::write(workspace.join("src/inside.ts"), "inside").unwrap();
    std::fs::write(workspace.join("..notes.txt"), "dotdot").unwrap();
    std::fs::write(base.join("outside.txt"), "outside").unwrap();
    let ws = workspace.to_string_lossy().into_owned();
    let abs_dotdot = workspace.join("..notes.txt").to_string_lossy().into_owned();

    let mut fixture = antigravity_turn_with_thinking_level();
    for call in fixture["calls"].as_array_mut().unwrap() {
        if let Some(policy) = call["input"].get_mut("runtimePolicy") {
            policy["cwd"] = json!(ws);
        }
    }
    let script = fixture["transcripts"][0].as_array_mut().unwrap();
    let prompt = script
        .iter()
        .position(|r| r["frame"]["method"] == "session/prompt" && r["frame"]["kind"] == "request")
        .unwrap();
    let session = script
        .iter()
        .find(|r| r["frame"]["method"] == "session/new" && r["frame"]["kind"] == "response")
        .unwrap()["frame"]["result"]["sessionId"]
        .clone();
    script.splice(
        prompt + 1..prompt + 1,
        [
            json!({"type":"emit_inbound","frame":{"kind":"request","method":"fs/read_text_file","params":{"sessionId":session,"path":"src/inside.ts"}}}),
            json!({"type":"expect_outbound","frame":{"kind":"response","method":"fs/read_text_file","result":{"content":"inside"}}}),
            json!({"type":"emit_inbound","frame":{"kind":"request","method":"fs/read_text_file","params":{"sessionId":session,"path":"..notes.txt"}}}),
            json!({"type":"expect_outbound","frame":{"kind":"response","method":"fs/read_text_file","result":{"content":"dotdot"}}}),
            json!({"type":"emit_inbound","frame":{"kind":"request","method":"fs/read_text_file","params":{"sessionId":session,"path":abs_dotdot}}}),
            json!({"type":"expect_outbound","frame":{"kind":"response","method":"fs/read_text_file","result":{"content":"dotdot"}}}),
            json!({"type":"emit_inbound","frame":{"kind":"request","method":"fs/read_text_file","params":{"sessionId":session,"path":"../outside.txt"}}}),
            json!({"type":"expect_outbound","frame":{"kind":"response","method":"fs/read_text_file","error":"<any>"}}),
        ],
    );
    let run = replay(&crate::antigravity::ANTIGRAVITY, &fixture).await;
    let _ = std::fs::remove_dir_all(&base);
    assert!(run.errors.is_empty(), "{:?}", run.errors);
    let state = crate::lock(&run.script);
    assert!(state.complete(), "{:?}", state.failure);
}

#[tokio::test(start_paused = true)]
async fn antigravity_agent_exit_fails_post_settle_reply_and_cancels_pending_requests() {
    // Part 1: post-settle command completes, partial reply streams, agent crashes -> turn fails.
    {
        let mut fixture = antigravity_turn_with_thinking_level();
        let script = fixture["transcripts"][0].as_array_mut().unwrap();
        let prompt = script
            .iter()
            .position(|r| {
                r["frame"]["method"] == "session/prompt" && r["frame"]["kind"] == "request"
            })
            .unwrap();
        let reply = script
            .iter()
            .position(|r| {
                r["frame"]["method"] == "session/prompt" && r["frame"]["kind"] == "response"
            })
            .unwrap();
        let session = script
            .iter()
            .find(|r| r["frame"]["method"] == "session/new" && r["frame"]["kind"] == "response")
            .unwrap()["frame"]["result"]["sessionId"]
            .clone();
        script.splice(
            prompt + 1..reply,
            [json!({"type":"emit_inbound","frame":{"kind":"notification","method":"session/update","params":{"sessionId":session,"update":{"sessionUpdate":"tool_call","toolCallId":"cmd-1","title":"Run command","kind":"execute","status":"in_progress","rawInput":{"CommandLine":"build","WaitMsBeforeAsync":10000}}}}})],
        );
        let reply = script
            .iter()
            .position(|r| {
                r["frame"]["method"] == "session/prompt" && r["frame"]["kind"] == "response"
            })
            .unwrap();
        script.truncate(reply + 1);
        script.extend([
            json!({"type":"emit_inbound","frame":{"kind":"notification","method":"session/update","params":{"sessionId":session,"update":{"sessionUpdate":"tool_call_update","toolCallId":"cmd-1","title":"Run command","kind":"execute","status":"completed","rawOutput":{"output":"Command exited with code 0.","exit_code":0}}}}}),
            json!({"type":"emit_inbound","frame":{"kind":"notification","method":"session/update","params":{"sessionId":session,"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Partial post-settle reply"}}}}}),
            json!({"type":"runtime_exit","status":"failed"}),
        ]);
        let run = replay(&crate::antigravity::ANTIGRAVITY, &fixture).await;
        assert!(run.errors.is_empty(), "{:?}", run.errors);
        let terminal = run
            .events
            .iter()
            .rfind(|e| e["type"] == "turn.terminal")
            .expect("expected terminal event");
        assert_eq!(terminal["status"], "failed");
    }

    // Part 2: post-settle pending question request, agent crashes -> request cancelled & turn fails.
    {
        let mut fixture = antigravity_turn_with_thinking_level();
        let script = fixture["transcripts"][0].as_array_mut().unwrap();
        let prompt = script
            .iter()
            .position(|r| {
                r["frame"]["method"] == "session/prompt" && r["frame"]["kind"] == "request"
            })
            .unwrap();
        let reply = script
            .iter()
            .position(|r| {
                r["frame"]["method"] == "session/prompt" && r["frame"]["kind"] == "response"
            })
            .unwrap();
        let session = script
            .iter()
            .find(|r| r["frame"]["method"] == "session/new" && r["frame"]["kind"] == "response")
            .unwrap()["frame"]["result"]["sessionId"]
            .clone();
        script.splice(
            prompt + 1..reply,
            [json!({"type":"emit_inbound","frame":{"kind":"notification","method":"session/update","params":{"sessionId":session,"update":{"sessionUpdate":"tool_call","toolCallId":"cmd-2","title":"Run command","kind":"execute","status":"in_progress","rawInput":{"CommandLine":"build","WaitMsBeforeAsync":10000}}}}})],
        );
        let reply = script
            .iter()
            .position(|r| {
                r["frame"]["method"] == "session/prompt" && r["frame"]["kind"] == "response"
            })
            .unwrap();
        script.truncate(reply + 1);
        script.extend([
            json!({"type":"emit_inbound","frame":{"kind":"request","method":"session/request_permission","params":{"sessionId":session,"toolCall":{"toolCallId":"interaction_crash_1","kind":"other","title":"Which branch should I deploy?","status":"pending"},"options":[{"optionId":"main","name":"main","kind":"allow_once"},{"optionId":"dev","name":"dev","kind":"allow_once"}]}}}),
            json!({"type":"runtime_exit","status":"failed"}),
        ]);
        let run = replay(&crate::antigravity::ANTIGRAVITY, &fixture).await;
        assert!(run.errors.is_empty(), "{:?}", run.errors);
        assert!(
            run.events
                .iter()
                .any(|e| e["type"] == "runtime_request.updated"
                    && e["runtimeRequest"]["status"] == "cancelled"),
            "pending runtime request must be cancelled when the agent exits: {:?}",
            run.events
        );
        let terminal = run
            .events
            .iter()
            .rfind(|e| e["type"] == "turn.terminal")
            .expect("expected terminal event");
        assert_eq!(terminal["status"], "failed");
    }
}

struct MockAgyHarness {
    session: Arc<AcpSession>,
    outbound: mpsc::Receiver<Value>,
    inbound: mpsc::Sender<conn_provider_support::process::ProcEvent>,
    events: Arc<Mutex<Vec<Value>>>,
    session_id: String,
    provider_thread: conn_contract::ProviderThread,
    stops: Arc<Mutex<Vec<session::StopKind>>>,
}

impl MockAgyHarness {
    async fn open(version: &str) -> Self {
        Self::open_with_profile(version, None).await
    }

    async fn open_with_profile(version: &str, profile: Option<std::path::PathBuf>) -> Self {
        use conn_provider_support::lines::Line;
        use conn_provider_support::process::ProcEvent;
        let (stdin_tx, mut stdin_rx) = mpsc::channel::<String>(64);
        let (events_tx, events_rx) = mpsc::channel::<ProcEvent>(64);
        let (outbound_tx, outbound_rx) = mpsc::channel::<Value>(64);
        let agent_inbound = events_tx.clone();
        let version = version.to_owned();
        let session_id = "agy-steer-session".to_owned();
        let sid_for_task = session_id.clone();

        tokio::spawn(async move {
            let mut initialized = false;
            let mut created = false;
            while let Some(raw) = stdin_rx.recv().await {
                let Ok(frame) = serde_json::from_str::<Value>(&raw) else {
                    continue;
                };
                if !initialized && frame["method"] == "initialize" {
                    initialized = true;
                    let reply = json!({
                        "jsonrpc": "2.0",
                        "id": frame["id"],
                        "result": {
                            "protocolVersion": 1,
                            "agentInfo": {"name": "Antigravity ACP Server", "version": version},
                            "agentCapabilities": {
                                "loadSession": true,
                                "promptCapabilities": {"image": true}
                            }
                        }
                    });
                    let _ = events_tx
                        .send(ProcEvent::Line(Line::Text(reply.to_string())))
                        .await;
                    continue;
                }
                if frame["method"] == "authenticate" {
                    let reply = json!({
                        "jsonrpc": "2.0",
                        "id": frame["id"],
                        "result": {}
                    });
                    let _ = events_tx
                        .send(ProcEvent::Line(Line::Text(reply.to_string())))
                        .await;
                    continue;
                }
                if !created && frame["method"] == "session/new" {
                    created = true;
                    let reply = json!({
                        "jsonrpc": "2.0",
                        "id": frame["id"],
                        "result": {
                            "sessionId": sid_for_task,
                            "modes": {
                                "currentModeId": "default",
                                "availableModes": [
                                    {"id": "default", "name": "Default"},
                                    {"id": "plan", "name": "Plan"}
                                ]
                            },
                            "configOptions": [{
                                "id": "model",
                                "name": "Model",
                                "category": "model",
                                "type": "select",
                                "currentValue": "gemini-4-neon",
                                "options": [
                                    {"value": "gemini-4-neon", "name": "Gemini 4 Neon"},
                                    {"value": "gemini-other", "name": "Gemini Other"}
                                ]
                            }]
                        }
                    });
                    let _ = events_tx
                        .send(ProcEvent::Line(Line::Text(reply.to_string())))
                        .await;
                    continue;
                }
                let _ = outbound_tx.send(frame).await;
            }
        });

        let spawned = Arc::new(Mutex::new(Some((stdin_tx, events_rx))));
        let stops = Arc::new(Mutex::new(Vec::new()));
        let stop_log = stops.clone();
        let spawner: session::Spawner = Arc::new(move || {
            let (writer, events) = crate::lock(&spawned).take().expect("mock agy spawns once");
            Ok(session::Spawned {
                profile_mcp_log: None,
                writer: writer.into(),
                events,
                stop: {
                    let stops = stop_log.clone();
                    Box::new(move |kind| Box::pin(async move { crate::lock(&stops).push(kind) }))
                },
            })
        });

        let config = Config {
            flush_interval: None,
            finalize_debounce: session::FINALIZE_DEBOUNCE,
            #[cfg(feature = "fixture-replay")]
            deferred_finalize_gate: None,
            flavor: &crate::antigravity::ANTIGRAVITY,
            instance_id: "antigravity".into(),
            provider_session_id: "s-steer".into(),
            cwd: "/workspace".into(),
            policy: json!({"runtimeMode": "full-access", "interactionMode": "default"}),
            runtime_mode: "full-access".into(),
            effort: None,
            model: "gemini-4-neon".into(),
            mcp_servers: Vec::new(),
            client_version: "0.0.0".into(),
            self_command: "/conn-server".into(),
            attachments_dir: None,
            auth_method: None,
            app_data: profile.as_ref().map(|p| p.join("antigravity-acp")),
            profile,
            skill_cli: None,
            default_model: None,
            observer: None,
            tool_results: None,
        };
        let (tx, mut rx) = mpsc::channel::<ProviderEvent>(session::EVENT_CAPACITY);
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = events.clone();
        tokio::spawn(async move {
            while let Some(event) = rx.recv().await {
                crate::lock(&sink).push(serde_json::to_value(&event).unwrap());
            }
        });
        let (session, _) = AcpSession::open(config, spawner, Box::new(FixedEnv::default()), tx)
            .await
            .expect("open mock agy session");
        let provider_thread = session
            .ensure_thread(EnsureThreadInput {
                thread_id: "thread-1".into(),
                title: None,
                model_selection: from_json(json!({
                    "provider": "antigravity",
                    "model": "gemini-4-neon",
                    "instanceId": "antigravity"
                }))
                .unwrap(),
                runtime_policy: from_json(json!({
                    "runtimeMode": "full-access",
                    "interactionMode": "default"
                }))
                .unwrap(),
                existing_provider_thread: None,
            })
            .await
            .expect("ensure_thread");
        Self {
            session: Arc::new(session),
            outbound: outbound_rx,
            inbound: agent_inbound,
            events,
            session_id,
            provider_thread,
            stops,
        }
    }

    async fn emit(&self, frame: Value) {
        use conn_provider_support::lines::Line;
        use conn_provider_support::process::ProcEvent;
        self.inbound
            .send(ProcEvent::Line(Line::Text(frame.to_string())))
            .await
            .expect("send inbound frame");
    }

    /// Waits until `Connection`'s reader task has consumed every frame sent to `self.inbound`
    /// (or exited on EOF) and `drive()` has finished processing them.
    async fn drain(&self) {
        drain_session_inbound(&self.inbound, &self.session).await;
    }

    async fn emit_user_echo(&self, text: &str) {
        self.emit(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": self.session_id,
                "update": {
                    "sessionUpdate": "user_message_chunk",
                    "content": {"type": "text", "text": text}
                }
            }
        }))
        .await;
    }

    async fn next_outbound(&mut self) -> Value {
        tokio::time::timeout(Duration::from_secs(5), self.outbound.recv())
            .await
            .expect("timed out waiting for outbound ACP frame")
            .expect("outbound channel closed")
    }

    fn turn_input_with_ordinal(
        &self,
        ordinal: u32,
        text: &str,
        app_context: Vec<conn_provider::AppContextEntry>,
    ) -> conn_provider::TurnInput {
        let fixture = antigravity_turn_with_thinking_level();
        let mut raw = fixture["calls"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["method"] == "startTurn")
            .unwrap()["input"]
            .clone();
        raw["runId"] = json!(format!("run-{ordinal}"));
        raw["runOrdinal"] = json!(ordinal);
        raw["attemptId"] = json!(format!("attempt-{ordinal}"));
        raw["providerTurnOrdinal"] = json!(ordinal);
        raw["providerThread"] = conn_contract::to_json(&self.provider_thread);
        raw["message"]["messageId"] = json!(format!("msg-initial-{ordinal}"));
        raw["message"]["text"] = json!(text);
        raw["message"]["attachments"] = json!([]);
        raw["modelSelection"] = json!({
            "provider": "antigravity",
            "model": "gemini-4-neon",
            "instanceId": "antigravity"
        });
        let mut input = crate::testing::turn_input(&raw);
        input.app_context = app_context;
        input
    }

    fn turn_input(
        &self,
        text: &str,
        app_context: Vec<conn_provider::AppContextEntry>,
    ) -> conn_provider::TurnInput {
        self.turn_input_with_ordinal(1, text, app_context)
    }

    fn current_provider_turn_id(&self) -> String {
        crate::lock(&self.events)
            .iter()
            .find_map(|e| e["providerTurn"]["id"].as_str().map(str::to_owned))
            .expect("expected providerTurn id")
    }

    fn steer_input(
        &self,
        provider_turn_id: &str,
        message_id: &str,
        text: &str,
        app_context: Vec<conn_provider::AppContextEntry>,
    ) -> conn_provider::SteerInput {
        conn_provider::SteerInput {
            thread_id: "thread-1".into(),
            run_id: "run-1".into(),
            provider_thread: self.provider_thread.clone(),
            provider_turn_id: provider_turn_id.into(),
            message: conn_provider::TurnMessage {
                created_by: conn_contract::OrchestrationV2Actor::User,
                creation_source: conn_contract::OrchestrationV2CreationSource::Web,
                scheduled_task_id: None,
                sender_thread_id: None,
                message_id: message_id.into(),
                text: text.to_owned(),
                attachments: Vec::new(),
            },
            model_selection: Some(
                from_json(json!({
                    "provider": "antigravity",
                    "model": "gemini-4-neon",
                    "instanceId": "antigravity"
                }))
                .unwrap(),
            ),
            app_context,
        }
    }

    fn terminals(&self) -> Vec<Value> {
        crate::lock(&self.events)
            .iter()
            .filter(|e| e["type"] == "turn.terminal")
            .cloned()
            .collect()
    }
}

/// Polls `condition` until it returns `true` without ever allowing Tokio's paused virtual clock
/// (`start_paused = true`) to auto-advance past active timers (such as the 2s grace hold).
/// Uses a short wall-clock sleep after initial yields so OS blocking-pool threads (such as
/// `handle_permission`'s `spawn_blocking(policy::disposition)`) always make progress on loaded CI.
async fn wait_for_condition(label: &str, mut condition: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut spins = 0u32;
    while !condition() {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {label}"
        );
        tokio::task::yield_now().await;
        spins += 1;
        if spins > 16 {
            std::thread::sleep(Duration::from_millis(1));
        }
    }
}

/// Waits until `Connection`'s reader task has consumed every frame sent to `inbound` (or exited
/// on EOF) and `session`'s `drive()` task has processed a barrier placed after them, without
/// advancing Tokio's paused virtual clock while `drive()` awaits `spawn_blocking`.
async fn drain_session_inbound(
    inbound: &mpsc::Sender<conn_provider_support::process::ProcEvent>,
    session: &Arc<AcpSession>,
) {
    wait_for_condition(
        "Connection reader to drain inbound ProcEvent channel",
        || inbound.is_closed() || inbound.capacity() == inbound.max_capacity(),
    )
    .await;
    let s = session.clone();
    let barrier = tokio::spawn(async move { s.drain().await });
    wait_for_condition("AcpSession::drain() barrier", || barrier.is_finished()).await;
    barrier.await.expect("session drain task panicked");
}

/// Variant of [`drain_session_inbound`] for tests with a small manually-drained `ProviderEvent`
/// channel (`rx`) where `drive()` may block sending events until `rx` is drained concurrently.
async fn drain_session_inbound_with_rx(
    inbound: &mpsc::Sender<conn_provider_support::process::ProcEvent>,
    session: &Arc<AcpSession>,
    rx: &mut mpsc::Receiver<ProviderEvent>,
) {
    wait_for_condition(
        "Connection reader to drain inbound ProcEvent channel",
        || {
            while rx.try_recv().is_ok() {}
            inbound.is_closed() || inbound.capacity() == inbound.max_capacity()
        },
    )
    .await;
    let s = session.clone();
    let barrier = tokio::spawn(async move { s.drain().await });
    wait_for_condition("AcpSession::drain() barrier", || {
        while rx.try_recv().is_ok() {}
        barrier.is_finished()
    })
    .await;
    barrier.await.expect("session drain task panicked");
    while rx.try_recv().is_ok() {}
}

#[tokio::test(start_paused = true)]
async fn antigravity_early_steer_before_echo_waits_for_admission_and_keeps_fifo_order() {
    let mut harness = MockAgyHarness::open("1.5.20").await;
    harness
        .session
        .start_turn(harness.turn_input("initial prompt", Vec::new()))
        .await
        .expect("start_turn");
    let p1 = harness.next_outbound().await;
    assert_eq!(p1["method"], "session/prompt");
    // Drain the event loop once so provider_turn.updated(running) is recorded.
    tokio::task::yield_now().await;
    let turn_id = harness.current_provider_turn_id();

    // Launch two concurrent steers immediately after start_turn, before any echo arrives.
    let s1_session = harness.session.clone();
    let s1_input = harness.steer_input(&turn_id, "s1", "first early steer", Vec::new());
    let mut s1 = tokio::spawn(async move { s1_session.steer_turn(s1_input).await });

    // Let s1 enter steer_serial before launching s2 so arrival order is deterministic.
    tokio::task::yield_now().await;
    let s2_session = harness.session.clone();
    let s2_input = harness.steer_input(&turn_id, "s2", "second early steer", Vec::new());
    let mut s2 = tokio::spawn(async move { s2_session.steer_turn(s2_input).await });
    tokio::task::yield_now().await;

    // Neither steer should have failed early or been written ahead of initial admission.
    assert!(
        harness.outbound.try_recv().is_err(),
        "steer must wait for initial prompt admission"
    );
    assert!(!s1.is_finished(), "s1 must not reject before echo");
    assert!(!s2.is_finished(), "s2 must wait behind s1");

    // Emit initial prompt's echo after 20 ms -> s1 wakes immediately and writes first.
    tokio::time::advance(Duration::from_millis(20)).await;
    harness.emit_user_echo("initial prompt").await;
    let p2 = harness.next_outbound().await;
    assert_eq!(p2["method"], "session/prompt");
    assert_eq!(p2["params"]["prompt"][0]["text"], "first early steer");

    // Echo s1 -> s1 succeeds and s2 is written next in strict FIFO order.
    harness.emit_user_echo("first early steer").await;
    assert!(
        (&mut s1).await.unwrap().is_ok(),
        "first early steer must succeed"
    );
    let p3 = harness.next_outbound().await;
    assert_eq!(p3["method"], "session/prompt");
    assert_eq!(p3["params"]["prompt"][0]["text"], "second early steer");

    harness.emit_user_echo("second early steer").await;
    assert!(
        (&mut s2).await.unwrap().is_ok(),
        "second early steer must succeed without queue_steers latching"
    );

    // Superseded prompts and final prompt settle cleanly as one completed turn.
    for req in [&p1, &p2, &p3] {
        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "id": req["id"],
                "result": {"stopReason": "end_turn"}
            }))
            .await;
    }
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;
    let terminals = harness.terminals();
    assert_eq!(terminals.len(), 1, "{terminals:?}");
    assert_eq!(terminals[0]["status"], "completed");
}

#[tokio::test(start_paused = true)]
#[ignore = "legacy blocking steer_turn receipt behavior"]
async fn antigravity_1_5_20_early_and_mid_turn_double_steer_without_user_echo() {
    // Part 1: early steer admitted by `session_info_update` with ZERO `user_message_chunk` frames,
    // confirmed by post-handoff turn-owned activity (live `agy` 1.5.20 wire sequence).
    {
        let mut harness = MockAgyHarness::open("1.5.20").await;
        harness
            .session
            .start_turn(harness.turn_input("run slow task", Vec::new()))
            .await
            .expect("start_turn");
        let p1 = harness.next_outbound().await;
        tokio::task::yield_now().await;
        let turn_id = harness.current_provider_turn_id();

        let s1_session = harness.session.clone();
        let s1_input = harness.steer_input(&turn_id, "s1", "reply STEERED_FAST", Vec::new());
        let mut s1 = tokio::spawn(async move { s1_session.steer_turn(s1_input).await });
        tokio::task::yield_now().await;

        // `agy` 1.5.20 emits turn execution output (no user echo), confirming initial admission.
        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": harness.session_id,
                    "update": {
                        "sessionUpdate": "agent_thought_chunk",
                        "content": {"type": "text", "text": "planning slow task"}
                    }
                }
            }))
            .await;
        let p2 = harness.next_outbound().await;
        assert_eq!(p2["method"], "session/prompt");
        assert_eq!(p2["params"]["prompt"][0]["text"], "reply STEERED_FAST");

        // `agy` 1.5.20 resolves superseded p1 with stopReason=end_turn; steer stays pending until
        // attributable post-reply activity arrives for p2.
        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "id": p1["id"],
                "result": {"stopReason": "end_turn"}
            }))
            .await;
        tokio::task::yield_now().await;
        assert!(
            !s1.is_finished(),
            "superseded p1 end_turn alone must not prematurely ack p2"
        );
        assert!(
            harness.terminals().is_empty(),
            "superseded p1 end_turn must not settle the turn"
        );

        // Turn-owned activity arriving after p1's reply attributes to p2 and confirms the steer.
        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": harness.session_id,
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": {"type": "text", "text": "STEERED_FAST"}
                    }
                }
            }))
            .await;
        assert!(
            (&mut s1).await.unwrap().is_ok(),
            "post-handoff turn-owned update must accept steer p2"
        );

        // Final reply on p2 completes the single turn.
        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "id": p2["id"],
                "result": {
                    "stopReason": "end_turn",
                    "usage": {"inputTokens": 100, "outputTokens": 20, "thoughtTokens": 5}
                }
            }))
            .await;
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        let terminals = harness.terminals();
        assert_eq!(terminals.len(), 1, "{terminals:?}");
        assert_eq!(terminals[0]["status"], "completed");
    }

    // Part 2: double mid-turn steer during an active tool_call, ZERO user_message_chunk frames.
    {
        let mut harness = MockAgyHarness::open("1.5.20").await;
        harness
            .session
            .start_turn(harness.turn_input("sleep 5 && echo STEP1", Vec::new()))
            .await
            .expect("start_turn");
        let p1 = harness.next_outbound().await;
        tokio::task::yield_now().await;
        let turn_id = harness.current_provider_turn_id();

        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": harness.session_id,
                    "update": {
                        "sessionUpdate": "tool_call",
                        "toolCallId": "call_1",
                        "title": "sleep 5 && echo STEP1",
                        "kind": "execute",
                        "status": "in_progress",
                        "rawInput": {"CommandLine": "sleep 5 && echo STEP1", "WaitMsBeforeAsync": 10000}
                    }
                }
            }))
            .await;
        tokio::time::advance(Duration::from_secs(1)).await;

        // First steer while tool_call is in_progress.
        let s1_session = harness.session.clone();
        let s1_input = harness.steer_input(&turn_id, "s1", "include APPLE", Vec::new());
        let s1 = tokio::spawn(async move { s1_session.steer_turn(s1_input).await });
        let p2 = harness.next_outbound().await;
        assert_eq!(p2["params"]["prompt"][0]["text"], "include APPLE");
        // Live agy 1.5.20 resolves p1 with end_turn (including interim usage).
        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "id": p1["id"],
                "result": {
                    "stopReason": "end_turn",
                    "usage": {"inputTokens": 500, "outputTokens": 50, "thoughtTokens": 10}
                }
            }))
            .await;
        // Tool completion arriving after p1's reply proves p2 owns the turn and confirms s1.
        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": harness.session_id,
                    "update": {
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": "call_1",
                        "status": "completed",
                        "rawOutput": {"output": "STEP1", "exit_code": 0}
                    }
                }
            }))
            .await;
        assert!(s1.await.unwrap().is_ok());

        // Second steer while p2 is generating its answer.
        let s2_session = harness.session.clone();
        let s2_input = harness.steer_input(&turn_id, "s2", "also include MANGO", Vec::new());
        let s2 = tokio::spawn(async move { s2_session.steer_turn(s2_input).await });
        let p3 = harness.next_outbound().await;
        assert_eq!(p3["params"]["prompt"][0]["text"], "also include MANGO");
        // Live agy 1.5.20 resolves p2 with end_turn (no usage), then p3 finishes with final usage.
        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "id": p2["id"],
                "result": {"stopReason": "end_turn"}
            }))
            .await;
        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "id": p3["id"],
                "result": {
                    "stopReason": "end_turn",
                    "usage": {"inputTokens": 240, "outputTokens": 80, "cachedReadTokens": 800, "thoughtTokens": 60}
                }
            }))
            .await;
        assert!(s2.await.unwrap().is_ok());
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        let terminals = harness.terminals();
        assert_eq!(terminals.len(), 1, "{terminals:?}");
        assert_eq!(terminals[0]["status"], "completed");
    }
}

#[tokio::test(start_paused = true)]
#[ignore = "legacy blocking steer_turn receipt behavior"]
async fn antigravity_1_5_20_permission_wait_refuses_steer_in_order_and_preserves_original_prompt() {
    let mut harness = MockAgyHarness::open("1.5.20").await;
    harness
        .session
        .start_turn(harness.turn_input("run echo PERMTEST", Vec::new()))
        .await
        .expect("start_turn");
    let p1 = harness.next_outbound().await;
    tokio::task::yield_now().await;
    let turn_id = harness.current_provider_turn_id();

    // Advance past initial admission grace and simulate agy waiting for permission.
    tokio::time::advance(Duration::from_millis(200)).await;
    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "id": "perm-1",
            "method": "session/request_permission",
            "params": {
                "sessionId": harness.session_id,
                "toolCall": {
                    "toolCallId": "interaction_perm",
                    "title": "echo PERMTEST",
                    "status": "pending"
                },
                "options": [
                    {"optionId": "allow", "name": "Allow", "kind": "allow_once"},
                    {"optionId": "deny", "name": "Deny", "kind": "reject_once"}
                ]
            }
        }))
        .await;
    tokio::task::yield_now().await;

    // Steer #1 is rejected by agy 1.5.20 with its permission-wait RPC error.
    let s1_session = harness.session.clone();
    let s1_input = harness.steer_input(&turn_id, "s1", "skip command", Vec::new());
    let s1 = tokio::spawn(async move { s1_session.steer_turn(s1_input).await });
    let p2 = harness.next_outbound().await;
    assert_eq!(p2["method"], "session/prompt");
    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "id": p2["id"],
            "error": {
                "code": -32603,
                "message": "Can't add this prompt to session agy-steer-session: the running prompt is waiting for a permission or question answer; answer it or send session/cancel, then send this prompt again"
            }
        }))
        .await;
    let err1 = s1.await.unwrap().expect_err("steer #1 must fail");
    assert!(
        err1.to_string().contains("Can't add this prompt"),
        "unexpected error: {err1}"
    );

    // Steer #2 must be queued behind steer #1 without sending a 3rd session/prompt.
    let err2 = harness
        .session
        .steer_turn(harness.steer_input(&turn_id, "s2", "follow-up", Vec::new()))
        .await
        .expect_err("steer #2 must queue after steer #1 failure");
    assert!(
        err2.to_string().contains("awaiting delivery"),
        "unexpected error: {err2}"
    );
    assert!(
        harness.outbound.try_recv().is_err(),
        "steer #2 must not be written to the wire"
    );

    // Answer the pending permission request so original prompt p1 can complete cleanly.
    let request_id = crate::lock(&harness.events)
        .iter()
        .find_map(|e| {
            (e["type"] == "runtime_request.updated" && e["runtimeRequest"]["status"] == "pending")
                .then(|| e["runtimeRequest"]["id"].as_str().map(str::to_owned))
                .flatten()
        })
        .expect("expected pending runtime request");
    harness
        .session
        .respond_to_runtime_request(RuntimeRequestResponse {
            request_id: request_id.as_str().into(),
            decision: None,
            feedback: None,
            answers: Some(from_json(json!({"interaction_perm": "deny"})).unwrap()),
        })
        .await
        .expect("answer pending permission request");
    let perm_reply = harness.next_outbound().await;
    assert_eq!(perm_reply["id"], "perm-1");

    // Original prompt p1 remains active and completes cleanly.
    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "id": p1["id"],
            "result": {"stopReason": "end_turn"}
        }))
        .await;
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;
    let terminals = harness.terminals();
    assert_eq!(terminals.len(), 1, "{terminals:?}");
    assert_eq!(terminals[0]["status"], "completed");
}

#[tokio::test(start_paused = true)]
#[ignore = "legacy blocking steer_turn receipt behavior"]
async fn antigravity_multiblock_initial_and_steer_echoes_match_per_block_concatenated_and_chunked()
{
    #[derive(Clone, Copy)]
    enum EchoMode {
        PerBlock,
        Concatenated,
        ChunkedWithTrailingNotes,
    }
    for mode in [
        EchoMode::PerBlock,
        EchoMode::Concatenated,
        EchoMode::ChunkedWithTrailingNotes,
    ] {
        let mut harness = MockAgyHarness::open("1.5.20").await;
        let initial_ctx = vec![conn_provider::AppContextEntry {
            key: "card".into(),
            text: "initial-ctx".into(),
        }];
        harness
            .session
            .start_turn(harness.turn_input("hello initial", initial_ctx))
            .await
            .expect("start_turn");
        let p1 = harness.next_outbound().await;
        let p1_blocks: Vec<String> = p1["params"]["prompt"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|b| b["text"].as_str().map(str::to_owned))
            .collect();
        assert_eq!(
            p1_blocks.len(),
            3,
            "expected app_context + wrapped prompt + runtime notes: {p1_blocks:?}"
        );
        tokio::task::yield_now().await;
        let turn_id = harness.current_provider_turn_id();

        let steer_ctx = vec![conn_provider::AppContextEntry {
            key: "card".into(),
            text: "steer-ctx".into(),
        }];
        let s1_session = harness.session.clone();
        let s1_input = harness.steer_input(&turn_id, "s1", "steer multi", steer_ctx);
        let s1 = tokio::spawn(async move { s1_session.steer_turn(s1_input).await });
        tokio::task::yield_now().await;

        // Emit initial prompt echo in the chosen mode (before grace expires!).
        match mode {
            EchoMode::PerBlock => {
                harness.emit_user_echo(&p1_blocks[0]).await;
                harness.emit_user_echo(&p1_blocks[1]).await;
            }
            EchoMode::Concatenated => {
                harness.emit_user_echo(&p1_blocks.join("\n\n")).await;
            }
            EchoMode::ChunkedWithTrailingNotes => {
                let joined = format!("{}\n{}", p1_blocks[0], p1_blocks[1]);
                let mid = joined.len() / 2;
                harness.emit_user_echo(&joined[..mid]).await;
                harness.emit_user_echo(&joined[mid..]).await;
            }
        }
        // Initial echo should unblock s1 immediately (without waiting for grace).
        let p2 = harness.next_outbound().await;
        let p2_blocks: Vec<String> = p2["params"]["prompt"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|b| b["text"].as_str().map(str::to_owned))
            .collect();
        assert_eq!(p2_blocks.len(), 2, "expected app_context + steer text");

        // Emit multi-block steer echo in the chosen mode.
        match mode {
            EchoMode::PerBlock => {
                harness.emit_user_echo(&p2_blocks[0]).await;
                harness.emit_user_echo(&p2_blocks[1]).await;
            }
            EchoMode::Concatenated => {
                harness.emit_user_echo(&p2_blocks.join("\n\n")).await;
            }
            EchoMode::ChunkedWithTrailingNotes => {
                // Trailing `<runtime_info>` from initial prompt arrives right before split steer echo.
                harness.emit_user_echo(&p1_blocks[2]).await;
                let joined = p2_blocks.join("\n");
                let mid = joined.len() / 2;
                harness.emit_user_echo(&joined[..mid]).await;
                harness.emit_user_echo(&joined[mid..]).await;
            }
        }
        assert!(
            s1.await.unwrap().is_ok(),
            "multi-block steer must match echo"
        );

        // Duplicate-text steer must NOT falsely accept on a stale echo of "steer multi".
        let s2_session = harness.session.clone();
        let s2_input = harness.steer_input(&turn_id, "s2", "steer multi", Vec::new());
        let s2 = tokio::spawn(async move { s2_session.steer_turn(s2_input).await });
        let p3 = harness.next_outbound().await;
        harness.emit_user_echo("steer multi").await;
        tokio::task::yield_now().await;
        assert!(
            !s2.is_finished(),
            "duplicate steer text must not falsely accept on stale echo"
        );
        // Accepting via p3's own reply resolves s2 cleanly.
        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "id": p3["id"],
                "result": {"stopReason": "end_turn"}
            }))
            .await;
        assert!(s2.await.unwrap().is_ok());
    }
}

#[tokio::test(start_paused = true)]
#[ignore = "legacy blocking steer_turn receipt behavior"]
async fn antigravity_deferred_finalize_holds_for_steer_until_reply_or_timeout() {
    for reject_steer in [Some(false), Some(true), None] {
        let mut harness = MockAgyHarness::open("1.5.20").await;
        harness
            .session
            .start_turn(harness.turn_input("run build", Vec::new()))
            .await
            .expect("start_turn");
        let p1 = harness.next_outbound().await;
        tokio::task::yield_now().await;
        let turn_id = harness.current_provider_turn_id();

        // Start a foreground command that outlives prompt settlement, settle p1, then finish it
        // so the 3-second deferred finalize debounce timer is armed.
        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": harness.session_id,
                    "update": {
                        "sessionUpdate": "tool_call",
                        "toolCallId": "cmd-race",
                        "title": "cargo test",
                        "kind": "execute",
                        "status": "in_progress",
                        "rawInput": {"CommandLine": "cargo test", "WaitMsBeforeAsync": 10000}
                    }
                }
            }))
            .await;
        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "id": p1["id"],
                "result": {"stopReason": "end_turn"}
            }))
            .await;
        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": harness.session_id,
                    "update": {
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": "cmd-race",
                        "title": "cargo test",
                        "kind": "execute",
                        "status": "completed",
                        "rawOutput": {"output": "ok", "exit_code": 0}
                    }
                }
            }))
            .await;
        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": harness.session_id,
                    "update": {
                        "sessionUpdate": "usage_update",
                        "used": 1000,
                        "size": 1048576
                    }
                }
            }))
            .await;
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(harness.session.has_turn().await);
        assert!(harness.terminals().is_empty());

        // Send a steer while the 3-second deferred finalize timer is sleeping.
        let s_session = harness.session.clone();
        let s_input = harness.steer_input(&turn_id, "s-race", "keep going", Vec::new());
        let s_task = tokio::spawn(async move { s_session.steer_turn(s_input).await });
        let p2 = harness.next_outbound().await;
        assert_eq!(p2["method"], "session/prompt");

        // Advance well past the 3-second deferred finalize debounce while p2 is still in flight.
        tokio::time::advance(Duration::from_secs(10)).await;
        tokio::task::yield_now().await;
        assert!(
            harness.session.has_turn().await,
            "deferred finalize must be suspended while PendingSteer is in flight"
        );
        assert!(
            harness.terminals().is_empty(),
            "turn must not finalize while PendingSteer is in flight"
        );
        assert!(
            !s_task.is_finished(),
            "in-flight steer receipt must not be dropped by deferred finalize"
        );

        if reject_steer.is_none() {
            // The agent keeps its connection open but never acknowledges p2.
            assert!(crate::lock(&harness.stops).is_empty());
            tokio::time::advance(Duration::from_secs(15 * 60)).await;
            let receipt = tokio::time::timeout(Duration::from_secs(1), s_task)
                .await
                .expect("silent steer must resolve after its deadline")
                .expect("steer task");
            assert!(
                receipt.is_err(),
                "an unacknowledged steer cannot be accepted"
            );
            assert_eq!(
                *crate::lock(&harness.stops),
                vec![session::StopKind::Kill],
                "stop the uncertain request before returning a failed receipt"
            );
            tokio::task::yield_now().await;
            assert!(!harness.session.has_turn().await);
            let terminals = harness.terminals();
            assert_eq!(terminals.len(), 1, "{terminals:?}");
            assert_eq!(terminals[0]["status"], "failed");
            let later = harness.steer_input(&turn_id, "s-later", "try again", Vec::new());
            assert!(
                tokio::time::timeout(Duration::from_secs(1), harness.session.steer_turn(later))
                    .await
                    .expect("later steers must not be blocked")
                    .is_err()
            );
        } else if reject_steer == Some(true) {
            // Definitive RPC rejection releases the hold and re-arms deferred finalization.
            harness
                .emit(json!({
                    "jsonrpc": "2.0",
                    "id": p2["id"],
                    "error": {"code": -32603, "message": "Agent is already processing a request."}
                }))
                .await;
            assert!(s_task.await.unwrap().is_err());
            assert!(
                harness.terminals().is_empty(),
                "turn should re-arm debounce rather than drop receipt"
            );
            tokio::time::advance(Duration::from_secs(4)).await;
            tokio::task::yield_now().await;
            let terminals = harness.terminals();
            assert_eq!(terminals.len(), 1, "{terminals:?}");
            assert_eq!(terminals[0]["status"], "completed");
        } else {
            // Accepting p2 resolves steer_turn cleanly with no duplicate delivery.
            harness
                .emit(json!({
                    "jsonrpc": "2.0",
                    "id": p2["id"],
                    "result": {"stopReason": "end_turn"}
                }))
                .await;
            assert!(
                s_task.await.unwrap().is_ok(),
                "steer accepted after debounce window must return Ok(())"
            );
            tokio::task::yield_now().await;
            tokio::task::yield_now().await;
            let terminals = harness.terminals();
            assert_eq!(terminals.len(), 1, "{terminals:?}");
            assert_eq!(terminals[0]["status"], "completed");
        }
    }
}

#[tokio::test(start_paused = true)]
#[ignore = "legacy blocking steer_turn receipt behavior"]
async fn antigravity_interrupt_timeout_preserves_pending_steer_until_cancelled_or_expired() {
    for late_cancellation in [true, false] {
        let mut harness = MockAgyHarness::open("1.5.20").await;
        harness
            .session
            .start_turn(harness.turn_input("start work", Vec::new()))
            .await
            .expect("start_turn");
        let original = harness.next_outbound().await;
        harness.emit_user_echo("start work").await;
        tokio::task::yield_now().await;
        let turn_id = harness.current_provider_turn_id();
        let session = harness.session.clone();
        let input = harness.steer_input(&turn_id, "pending-steer", "keep going", Vec::new());
        let receipt = tokio::spawn(async move { session.steer_turn(input).await });
        let steer = harness.next_outbound().await;
        assert_eq!(steer["method"], "session/prompt");

        // P1 completes before Stop, leaving its reply held until P2 is acknowledged.
        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "id": original["id"],
                "result": {"stopReason": "end_turn"}
            }))
            .await;
        tokio::task::yield_now().await;
        assert!(harness.terminals().is_empty());
        assert!(!receipt.is_finished());

        let error = harness
            .session
            .interrupt_turn(InterruptInput {
                provider_thread: harness.provider_thread.clone(),
                provider_turn_id: turn_id.into(),
            })
            .await
            .expect_err("Stop must time out while P2 has not replied");
        assert!(matches!(
            error,
            conn_provider::ProviderError::InterruptTimeout { .. }
        ));
        assert_eq!(harness.next_outbound().await["method"], "session/cancel");
        tokio::task::yield_now().await;
        assert!(harness.session.has_turn().await);
        assert!(
            !receipt.is_finished(),
            "Stop timeout must retain the receipt"
        );
        assert!(crate::lock(&harness.stops).is_empty());

        if late_cancellation {
            harness
                .emit(json!({
                    "jsonrpc": "2.0",
                    "id": steer["id"],
                    "result": {"stopReason": "cancelled"}
                }))
                .await;
        } else {
            tokio::time::advance(Duration::from_secs(15 * 60)).await;
        }
        let result = tokio::time::timeout(Duration::from_secs(1), receipt)
            .await
            .expect("cancellation or the watchdog must release the receipt")
            .expect("steer task");
        assert!(
            result.is_err(),
            "an unacknowledged steer cannot be accepted"
        );
        tokio::task::yield_now().await;
        assert!(!harness.session.has_turn().await);
        assert_eq!(harness.terminals().len(), 1);
        assert_eq!(harness.terminals()[0]["status"], "interrupted");
        if late_cancellation {
            assert!(crate::lock(&harness.stops).is_empty());
        } else {
            assert_eq!(*crate::lock(&harness.stops), vec![session::StopKind::Kill]);
        }
        harness.session.close().await;
    }
}

#[tokio::test(start_paused = true)]
#[ignore = "legacy blocking steer_turn receipt behavior"]
async fn antigravity_steer_timeout_survives_original_reply_and_caller_cancellation() {
    for (reply_to_original, cancel_caller) in [(false, false), (true, false), (true, true)] {
        let mut harness = MockAgyHarness::open("1.5.20").await;
        harness
            .session
            .start_turn(harness.turn_input("start work", Vec::new()))
            .await
            .expect("start_turn");
        let original = harness.next_outbound().await;
        tokio::task::yield_now().await;
        let turn_id = harness.current_provider_turn_id();
        // Confirm initial prompt admission via genuine execution activity before steering.
        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": harness.session_id,
                    "update": {
                        "sessionUpdate": "agent_thought_chunk",
                        "content": {"type": "text", "text": "starting work"}
                    }
                }
            }))
            .await;
        tokio::task::yield_now().await;
        let session = harness.session.clone();
        let input = harness.steer_input(&turn_id, "silent-steer", "keep going", Vec::new());
        let receipt = tokio::spawn(async move { session.steer_turn(input).await });
        let steer = harness.next_outbound().await;
        assert_eq!(steer["method"], "session/prompt");
        if reply_to_original {
            harness
                .emit(json!({
                    "jsonrpc": "2.0",
                    "id": original["id"],
                    "error": {"code": -32603, "message": "Original prompt failed"}
                }))
                .await;
        }
        if cancel_caller {
            receipt.abort();
        }
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(15 * 60)).await;
        let result = tokio::time::timeout(Duration::from_secs(1), receipt)
            .await
            .expect("steer must not hang");
        if cancel_caller {
            assert!(result.unwrap_err().is_cancelled());
        } else {
            assert!(result.expect("steer task").is_err());
        }
        tokio::task::yield_now().await;
        assert_eq!(*crate::lock(&harness.stops), vec![session::StopKind::Kill]);
        assert!(!harness.session.has_turn().await);
        assert_eq!(harness.terminals().len(), 1);
        assert_eq!(harness.terminals()[0]["status"], "failed");

        // A late reply or echo from the invalid runtime must not resume the turn.
        harness.emit_user_echo("keep going").await;
        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "id": steer["id"],
                "result": {"stopReason": "end_turn"}
            }))
            .await;
        tokio::task::yield_now().await;
        assert!(!harness.session.has_turn().await);
        assert_eq!(harness.terminals().len(), 1);
    }
}

#[tokio::test(start_paused = true)]
#[ignore = "legacy blocking steer_turn receipt behavior"]
async fn antigravity_reversed_reply_order_declines_failed_or_refused_steer_and_preserves_original()
{
    for steer_refusal in [false, true] {
        let mut harness = MockAgyHarness::open("1.5.20").await;
        let p1_ctx = vec![conn_provider::AppContextEntry {
            key: "a".into(),
            text: "from-p1".into(),
        }];
        harness
            .session
            .start_turn(harness.turn_input("original task", p1_ctx.clone()))
            .await
            .expect("start_turn");
        let p1 = harness.next_outbound().await;
        tokio::task::yield_now().await;
        let turn_id = harness.current_provider_turn_id();

        // Admit initial prompt via genuine execution activity.
        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": harness.session_id,
                    "update": {
                        "sessionUpdate": "agent_thought_chunk",
                        "content": {"type": "text", "text": "working on original"}
                    }
                }
            }))
            .await;
        tokio::task::yield_now().await;

        let p2_ctx = vec![conn_provider::AppContextEntry {
            key: "b".into(),
            text: "from-p2".into(),
        }];
        let s_session = harness.session.clone();
        let s_input = harness.steer_input(&turn_id, "s-rev", "late steer", p2_ctx.clone());
        let mut s_task = tokio::spawn(async move { s_session.steer_turn(s_input).await });
        let p2 = harness.next_outbound().await;

        // Original prompt ends naturally with end_turn + usage while steer is in flight.
        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "id": p1["id"],
                "result": {
                    "stopReason": "end_turn",
                    "usage": {"inputTokens": 120, "outputTokens": 30, "cachedReadTokens": 40, "thoughtTokens": 10}
                }
            }))
            .await;
        tokio::task::yield_now().await;
        assert!(
            !s_task.is_finished(),
            "original end_turn must not prematurely ack an unconfirmed steer"
        );

        // Steer then fails with RPC error OR returns stopReason=refusal.
        if steer_refusal {
            harness
                .emit(json!({
                    "jsonrpc": "2.0",
                    "id": p2["id"],
                    "result": {"stopReason": "refusal"}
                }))
                .await;
        } else {
            harness
                .emit(json!({
                    "jsonrpc": "2.0",
                    "id": p2["id"],
                    "error": {"code": -32603, "message": "Agent is already processing a request."}
                }))
                .await;
        }
        assert!(
            (&mut s_task).await.unwrap().is_err(),
            "rejected/refused steer must return Err so conn-engine queues fallback"
        );
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;

        // Saved original prompt settles as completed with its usage preserved.
        let terminals = harness.terminals();
        assert_eq!(terminals.len(), 1, "{terminals:?}");
        assert_eq!(terminals[0]["status"], "completed");
        let usage = crate::lock(&harness.events)
            .iter()
            .rfind(|e| {
                e["type"] == "provider_turn.updated" && e["providerTurn"]["status"] == "completed"
            })
            .and_then(|e| e["providerTurn"].get("turnTokenUsage"))
            .cloned()
            .expect("expected completed turnTokenUsage");
        assert_eq!(usage["inputTokens"], 160);
        assert_eq!(usage["outputTokens"], 30);
        assert_eq!(usage["cachedInputTokens"], 40);
        assert_eq!(usage["reasoningTokens"], 10);

        // Turn 2 proves p1's delivery (`a`, instructions, notes) WAS committed while p2's `b` was NOT.
        let mut next_ctx = p1_ctx;
        next_ctx.extend(p2_ctx);
        harness
            .session
            .start_turn(harness.turn_input_with_ordinal(2, "turn two", next_ctx))
            .await
            .expect("start_turn 2");
        let t2 = harness.next_outbound().await;
        let t2_texts: Vec<&str> = t2["params"]["prompt"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|b| b["text"].as_str())
            .collect();
        assert!(
            !t2_texts.iter().any(|t| t.contains("<external_a>")),
            "p1 app_context should already be committed: {t2_texts:?}"
        );
        assert!(
            t2_texts
                .iter()
                .any(|t| t.contains("<external_b>from-p2</external_b>")),
            "rejected steer app_context must NOT be committed: {t2_texts:?}"
        );
        assert_eq!(
            t2_texts.last().copied(),
            Some("turn two"),
            "p1 instructions and runtime notes should already be committed: {t2_texts:?}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn antigravity_initial_prompt_retries_after_declined_early_steer_and_does_not_commit_early() {
    let mut harness = MockAgyHarness::open("1.5.25").await;
    let p1_ctx = vec![conn_provider::AppContextEntry {
        key: "init".into(),
        text: "must-deliver".into(),
    }];
    harness
        .session
        .start_turn(harness.turn_input("important initial prompt", p1_ctx.clone()))
        .await
        .expect("start_turn");
    let p1 = harness.next_outbound().await;
    tokio::task::yield_now().await;
    let turn_id = harness.current_provider_turn_id();

    // Early steer arrives while no peer admission evidence has arrived yet: it waits.
    let s_session = harness.session.clone();
    let s_input = harness.steer_input(&turn_id, "s-early", "early steer", Vec::new());
    let mut steer = tokio::spawn(async move { s_session.steer_turn(s_input).await });
    run_woken_tasks().await;
    tokio::time::advance(Duration::from_millis(500)).await;
    run_woken_tasks().await;
    assert!(!steer.is_finished(), "early steer must wait for admission");
    assert!(
        harness.outbound.try_recv().is_err(),
        "early steer must not be sent ahead of unconfirmed initial prompt"
    );

    // The initial prompt then returns busy while the steer waits: the steer declines cleanly
    // and the initial prompt still retries.
    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "id": p1["id"],
            "error": {"code": -32603, "message": "Agent is already processing a request."}
        }))
        .await;
    let err = (&mut steer)
        .await
        .unwrap()
        .expect_err("a busy initial prompt must decline the waiting early steer");
    assert!(
        err.to_string().contains("awaiting delivery"),
        "unexpected error: {err}"
    );
    assert!(
        harness.outbound.try_recv().is_err(),
        "declined early steer must not be sent"
    );
    tokio::time::advance(Duration::from_secs(1)).await;
    let p1_retry = harness.next_outbound().await;
    assert_eq!(p1_retry["method"], "session/prompt");
    assert_eq!(
        p1_retry["params"]["prompt"], p1["params"]["prompt"],
        "initial prompt must be retried intact"
    );

    // Retried initial prompt completes cleanly and commits its re-keyed delivery.
    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "id": p1_retry["id"],
            "result": {"stopReason": "end_turn"}
        }))
        .await;
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;
    let terminals = harness.terminals();
    assert_eq!(terminals.len(), 1, "{terminals:?}");
    assert_eq!(terminals[0]["status"], "completed");

    // Turn 2 confirms the retried initial prompt's delivery was committed.
    harness
        .session
        .start_turn(harness.turn_input_with_ordinal(2, "follow up", p1_ctx))
        .await
        .expect("start_turn 2");
    let t2 = harness.next_outbound().await;
    let t2_texts: Vec<&str> = t2["params"]["prompt"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|b| b["text"].as_str())
        .collect();
    assert_eq!(t2_texts, vec!["follow up"]);
}

/// Lets spawned tasks woken by a paused-clock advance run before the test checks them.
async fn run_woken_tasks() {
    for _ in 0..32 {
        tokio::task::yield_now().await;
    }
}

/// A `session/update` for the mock agy session.
fn agy_update(session_id: &str, update: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {"sessionId": session_id, "update": update}
    })
}

fn agy_text(kind: &str, text: &str) -> Value {
    json!({"sessionUpdate": kind, "content": {"type": "text", "text": text}})
}

#[tokio::test(start_paused = true)]
async fn antigravity_1_5_25_slow_first_token_early_steer_and_mid_turn_steer_land_mid_turn() {
    let mut harness = MockAgyHarness::open("1.5.25").await;
    let sid = harness.session_id.clone();
    harness
        .session
        .start_turn(harness.turn_input("long task", Vec::new()))
        .await
        .expect("start_turn");
    let p1 = harness.next_outbound().await;
    tokio::task::yield_now().await;
    let turn_id = harness.current_provider_turn_id();

    // The steer arrives before agy's first token. agy 1.5.25 sends no user echo.
    let s1_session = harness.session.clone();
    let s1_input = harness.steer_input(&turn_id, "s1", "first steer", Vec::new());
    let mut s1 = tokio::spawn(async move { s1_session.steer_turn(s1_input).await });

    // First token takes seconds, far past the old 100 ms admission wait.
    run_woken_tasks().await;
    tokio::time::advance(Duration::from_secs(5)).await;
    run_woken_tasks().await;
    assert!(
        !s1.is_finished(),
        "early steer must wait for the first token"
    );
    assert!(
        harness.outbound.try_recv().is_err(),
        "nothing sent before admission"
    );

    harness
        .emit(agy_update(
            &sid,
            agy_text("agent_thought_chunk", "thinking"),
        ))
        .await;
    let p2 = harness.next_outbound().await;
    assert_eq!(p2["method"], "session/prompt");
    assert_eq!(p2["params"]["prompt"][0]["text"], "first steer");

    harness
        .emit(json!({"jsonrpc": "2.0", "id": p1["id"], "result": {"stopReason": "end_turn"}}))
        .await;
    harness
        .emit(agy_update(&sid, agy_text("agent_message_chunk", "on it")))
        .await;
    assert!(
        (&mut s1).await.unwrap().is_ok(),
        "early steer lands mid-turn"
    );

    // A later steer in the same turn also lands mid-turn instead of queuing.
    let s2_session = harness.session.clone();
    let s2_input = harness.steer_input(&turn_id, "s2", "second steer", Vec::new());
    let mut s2 = tokio::spawn(async move { s2_session.steer_turn(s2_input).await });
    let p3 = harness.next_outbound().await;
    assert_eq!(p3["method"], "session/prompt");
    assert_eq!(p3["params"]["prompt"][0]["text"], "second steer");
    harness
        .emit(json!({"jsonrpc": "2.0", "id": p2["id"], "result": {"stopReason": "end_turn"}}))
        .await;
    harness
        .emit(agy_update(&sid, agy_text("agent_message_chunk", "again")))
        .await;
    assert!(
        (&mut s2).await.unwrap().is_ok(),
        "second steer lands mid-turn"
    );

    harness
        .emit(json!({"jsonrpc": "2.0", "id": p3["id"], "result": {"stopReason": "end_turn"}}))
        .await;
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;
    let terminals = harness.terminals();
    assert_eq!(terminals.len(), 1, "{terminals:?}");
    assert_eq!(terminals[0]["status"], "completed");
}

#[tokio::test(start_paused = true)]
async fn antigravity_early_steer_returns_when_the_turn_ends_before_admission() {
    let mut harness = MockAgyHarness::open("1.5.25").await;
    harness
        .session
        .start_turn(harness.turn_input("quick", Vec::new()))
        .await
        .expect("start_turn");
    let p1 = harness.next_outbound().await;
    tokio::task::yield_now().await;
    let turn_id = harness.current_provider_turn_id();

    let s_session = harness.session.clone();
    let s_input = harness.steer_input(&turn_id, "s1", "late steer", Vec::new());
    let mut steer = tokio::spawn(async move { s_session.steer_turn(s_input).await });
    run_woken_tasks().await;
    tokio::time::advance(Duration::from_secs(2)).await;
    run_woken_tasks().await;
    assert!(!steer.is_finished());

    // The turn ends without execution evidence: the steer returns so the engine starts it as
    // the next turn, and nothing is sent.
    harness
        .emit(json!({"jsonrpc": "2.0", "id": p1["id"], "result": {"stopReason": "end_turn"}}))
        .await;
    let err = (&mut steer)
        .await
        .unwrap()
        .expect_err("the steer cannot land in a finished turn");
    assert!(err.to_string().contains("no longer active"), "{err}");
    assert!(harness.outbound.try_recv().is_err());
    assert_eq!(harness.terminals().len(), 1);
}

#[tokio::test(start_paused = true)]
#[ignore = "legacy blocking steer_turn receipt behavior"]
async fn antigravity_1_5_25_steer_during_deferred_background_work_resolves_before_its_reply() {
    let mut harness = MockAgyHarness::open("1.5.25").await;
    let sid = harness.session_id.clone();
    harness
        .session
        .start_turn(harness.turn_input("start server", Vec::new()))
        .await
        .expect("start_turn");
    let p1 = harness.next_outbound().await;
    tokio::task::yield_now().await;
    let turn_id = harness.current_provider_turn_id();

    // p1 starts a command that outlives the prompt, then settles; the turn stays open.
    harness
        .emit(agy_update(
            &sid,
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "cmd-bg",
                "title": "cargo build",
                "kind": "execute",
                "status": "in_progress",
                "rawInput": {"CommandLine": "cargo build", "WaitMsBeforeAsync": 10000}
            }),
        ))
        .await;
    harness
        .emit(json!({"jsonrpc": "2.0", "id": p1["id"], "result": {"stopReason": "end_turn"}}))
        .await;
    tokio::time::advance(Duration::from_secs(1)).await;
    tokio::task::yield_now().await;
    assert!(harness.session.has_turn().await);
    assert!(harness.terminals().is_empty());

    let s1_session = harness.session.clone();
    let s1_input = harness.steer_input(&turn_id, "s1", "first steer", Vec::new());
    let mut s1 = tokio::spawn(async move { s1_session.steer_turn(s1_input).await });
    let p2 = harness.next_outbound().await;
    assert_eq!(p2["params"]["prompt"][0]["text"], "first steer");

    // Background output from p1's command is not evidence for the steer.
    harness
        .emit(agy_update(
            &sid,
            json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "cmd-bg",
                "status": "in_progress",
                "rawOutput": {"output": "Compiling"}
            }),
        ))
        .await;
    run_woken_tasks().await;
    assert!(
        !s1.is_finished(),
        "background output must not accept the steer"
    );

    // p2's execution, with no echo, accepts the steer before p2 replies.
    harness
        .emit(agy_update(
            &sid,
            agy_text("agent_thought_chunk", "steering"),
        ))
        .await;
    assert!(
        (&mut s1).await.unwrap().is_ok(),
        "steer resolves before p2 replies"
    );

    // A second steer is accepted mid-turn too.
    let s2_session = harness.session.clone();
    let s2_input = harness.steer_input(&turn_id, "s2", "second steer", Vec::new());
    let mut s2 = tokio::spawn(async move { s2_session.steer_turn(s2_input).await });
    let p3 = harness.next_outbound().await;
    assert_eq!(p3["params"]["prompt"][0]["text"], "second steer");
    harness
        .emit(json!({"jsonrpc": "2.0", "id": p2["id"], "result": {"stopReason": "end_turn"}}))
        .await;
    harness
        .emit(agy_update(&sid, agy_text("agent_message_chunk", "done")))
        .await;
    assert!(
        (&mut s2).await.unwrap().is_ok(),
        "second steer lands mid-turn"
    );
    assert!(harness.terminals().is_empty());
    assert!(harness.session.has_turn().await);
}

/// Settles p1 into deferred background work (a build that outlives the prompt), then has agy
/// wake on its own and start streaming its reply.
async fn agy_settle_then_wake(harness: &mut MockAgyHarness) -> String {
    let sid = harness.session_id.clone();
    harness
        .session
        .start_turn(harness.turn_input("run the build", Vec::new()))
        .await
        .expect("start_turn");
    let p1 = harness.next_outbound().await;
    tokio::task::yield_now().await;
    harness
        .emit(agy_update(
            &sid,
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "cmd-bg",
                "title": "cargo build",
                "kind": "execute",
                "status": "in_progress",
                "rawInput": {"CommandLine": "cargo build", "WaitMsBeforeAsync": 10000}
            }),
        ))
        .await;
    harness
        .emit(agy_update(
            &sid,
            json!({"sessionUpdate": "usage_update", "used": 100, "size": 1000}),
        ))
        .await;
    harness
        .emit(json!({"jsonrpc": "2.0", "id": p1["id"], "result": {"stopReason": "end_turn"}}))
        .await;
    tokio::time::advance(Duration::from_secs(1)).await;
    tokio::task::yield_now().await;
    assert!(harness.session.has_turn().await);
    assert!(harness.terminals().is_empty());

    // The build finishes and agy wakes on its own.
    harness
        .emit(agy_update(
            &sid,
            json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "cmd-bg",
                "status": "completed",
                "rawOutput": {"output": "Finished"}
            }),
        ))
        .await;
    harness
        .emit(agy_update(
            &sid,
            agy_text("agent_message_chunk", "The build"),
        ))
        .await;
    run_woken_tasks().await;
    harness.current_provider_turn_id()
}

#[tokio::test(start_paused = true)]
#[ignore = "legacy blocking steer_turn receipt behavior"]
async fn antigravity_1_5_25_steer_during_own_wake_reply_declines_on_busy_reply() {
    let mut harness = MockAgyHarness::open("1.5.25").await;
    let sid = harness.session_id.clone();
    let turn_id = agy_settle_then_wake(&mut harness).await;

    let s_session = harness.session.clone();
    let s_input = harness.steer_input(&turn_id, "s1", "steer", Vec::new());
    let mut steer = tokio::spawn(async move { s_session.steer_turn(s_input).await });
    let p2 = harness.next_outbound().await;
    assert_eq!(p2["params"]["prompt"][0]["text"], "steer");

    // More of agy's own wake reply is not evidence that agy took the steer.
    harness
        .emit(agy_update(
            &sid,
            agy_text("agent_message_chunk", " passed."),
        ))
        .await;
    run_woken_tasks().await;
    assert!(
        !steer.is_finished(),
        "wake text must not accept a steer agy may still reject"
    );

    // agy rejects the steer as busy: the steer declines so the engine queues it.
    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "id": p2["id"],
            "error": {"code": -32603, "message": "Agent is already processing a request."}
        }))
        .await;
    (&mut steer)
        .await
        .unwrap()
        .expect_err("a busy reply must decline the steer");
    run_woken_tasks().await;
    assert!(
        harness.terminals().is_empty(),
        "the busy steer must not fail the turn: {:?}",
        harness.terminals()
    );
    assert!(harness.session.has_turn().await);
}

#[tokio::test(start_paused = true)]
#[ignore = "legacy blocking steer_turn receipt behavior"]
async fn antigravity_1_5_25_steer_during_own_wake_lands_after_the_wake_closes() {
    let mut harness = MockAgyHarness::open("1.5.25").await;
    let sid = harness.session_id.clone();
    let turn_id = agy_settle_then_wake(&mut harness).await;

    let s_session = harness.session.clone();
    let s_input = harness.steer_input(&turn_id, "s1", "steer", Vec::new());
    let mut steer = tokio::spawn(async move { s_session.steer_turn(s_input).await });
    let p2 = harness.next_outbound().await;
    assert_eq!(p2["params"]["prompt"][0]["text"], "steer");
    harness
        .emit(agy_update(
            &sid,
            agy_text("agent_message_chunk", " passed."),
        ))
        .await;
    run_woken_tasks().await;
    assert!(!steer.is_finished());

    // The wake closes, then agy executes the steer: it lands mid-turn before its reply.
    harness
        .emit(agy_update(
            &sid,
            json!({"sessionUpdate": "usage_update", "used": 200, "size": 1000}),
        ))
        .await;
    harness
        .emit(agy_update(
            &sid,
            agy_text("agent_thought_chunk", "steering"),
        ))
        .await;
    assert!(
        (&mut steer).await.unwrap().is_ok(),
        "steer lands once the wake closed"
    );
    harness
        .emit(json!({"jsonrpc": "2.0", "id": p2["id"], "result": {"stopReason": "end_turn"}}))
        .await;
    run_woken_tasks().await;
    let terminals = harness.terminals();
    assert!(
        terminals.iter().all(|t| t["status"] != "failed"),
        "{terminals:?}"
    );
}

#[tokio::test(start_paused = true)]
#[ignore = "legacy blocking steer_turn receipt behavior"]
async fn antigravity_silent_post_settlement_steer_expires_via_session_watchdog_even_if_caller_dropped()
 {
    let mut harness = MockAgyHarness::open("1.5.20").await;
    harness
        .session
        .start_turn(harness.turn_input("run build", Vec::new()))
        .await
        .expect("start_turn");
    let p1 = harness.next_outbound().await;
    tokio::task::yield_now().await;
    let turn_id = harness.current_provider_turn_id();

    // Settle p1 with an outliving tool, finish the tool + usage_update so deferred finalize arms.
    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": harness.session_id,
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "cmd-silent",
                    "title": "cargo check",
                    "kind": "execute",
                    "status": "in_progress",
                    "rawInput": {"CommandLine": "cargo check", "WaitMsBeforeAsync": 10000}
                }
            }
        }))
        .await;
    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "id": p1["id"],
            "result": {"stopReason": "end_turn"}
        }))
        .await;
    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": harness.session_id,
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "cmd-silent",
                    "status": "completed",
                    "rawOutput": {"output": "ok", "exit_code": 0}
                }
            }
        }))
        .await;
    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": harness.session_id,
                "update": {"sessionUpdate": "usage_update", "used": 1000, "size": 1048576}
            }
        }))
        .await;
    tokio::time::advance(Duration::from_secs(1)).await;

    // Send a steer during deferred finalization, then DROP/ABORT the steer caller future.
    let s_session = harness.session.clone();
    let s_input = harness.steer_input(&turn_id, "s-silent", "silent steer", Vec::new());
    let s_handle = tokio::spawn(async move { s_session.steer_turn(s_input).await });
    let p2 = harness.next_outbound().await;
    assert_eq!(p2["method"], "session/prompt");
    s_handle.abort();
    let _ = s_handle.await;

    // Short advance: hold stays active while within deadline.
    tokio::time::advance(Duration::from_secs(10)).await;
    assert!(harness.session.has_turn().await);
    assert!(harness.terminals().is_empty());

    // Advance past the 15-minute steer ack deadline: stops the uncertain agent, clears the
    // deferred-finalization hold, and emits exactly one failed terminal event even though the
    // steer caller was dropped.
    tokio::time::advance(Duration::from_secs(15 * 60)).await;
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;
    assert_eq!(*crate::lock(&harness.stops), vec![session::StopKind::Kill]);
    assert!(!harness.session.has_turn().await);
    let terminals = harness.terminals();
    assert_eq!(terminals.len(), 1, "{terminals:?}");
    assert_eq!(terminals[0]["status"], "failed");
}

#[tokio::test(start_paused = true)]
async fn antigravity_handoff_sums_per_request_usage_and_keeps_deliveries_independent() {
    // Subcase A: superseded p1 + steered p2 both succeed -> usage summed, both deliveries committed.
    {
        let mut harness = MockAgyHarness::open("1.5.20").await;
        let ctx_a = vec![conn_provider::AppContextEntry {
            key: "a".into(),
            text: "val-a".into(),
        }];
        let ctx_b = vec![conn_provider::AppContextEntry {
            key: "b".into(),
            text: "val-b".into(),
        }];
        harness
            .session
            .start_turn(harness.turn_input("step 1", ctx_a.clone()))
            .await
            .expect("start_turn");
        let p1 = harness.next_outbound().await;
        tokio::task::yield_now().await;
        let turn_id = harness.current_provider_turn_id();

        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": harness.session_id,
                    "update": {
                        "sessionUpdate": "tool_call",
                        "toolCallId": "c1",
                        "title": "work",
                        "kind": "execute",
                        "status": "in_progress",
                        "rawInput": {"CommandLine": "echo hi", "WaitMsBeforeAsync": 5000}
                    }
                }
            }))
            .await;
        tokio::task::yield_now().await;

        let s_session = harness.session.clone();
        let s_input = harness.steer_input(&turn_id, "s1", "step 2", ctx_b.clone());
        let s_task = tokio::spawn(async move { s_session.steer_turn(s_input).await });
        let p2 = harness.next_outbound().await;

        // p1 superseded with interim usage.
        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "id": p1["id"],
                "result": {
                    "stopReason": "end_turn",
                    "usage": {"inputTokens": 100, "outputTokens": 20, "cachedReadTokens": 50, "thoughtTokens": 10}
                }
            }))
            .await;
        // Post-handoff turn-owned activity accepts p2, committing p1's delivery and recording p1's usage.
        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": harness.session_id,
                    "update": {
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": "c1",
                        "status": "completed",
                        "rawOutput": {"output": "hi", "exit_code": 0}
                    }
                }
            }))
            .await;
        assert!(s_task.await.unwrap().is_ok());

        // p2 completes with its own per-request usage.
        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "id": p2["id"],
                "result": {
                    "stopReason": "end_turn",
                    "usage": {"inputTokens": 40, "outputTokens": 15, "cachedReadTokens": 80, "thoughtTokens": 5}
                }
            }))
            .await;
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;

        let usage = crate::lock(&harness.events)
            .iter()
            .rfind(|e| {
                e["type"] == "provider_turn.updated" && e["providerTurn"]["status"] == "completed"
            })
            .and_then(|e| e["providerTurn"].get("turnTokenUsage"))
            .cloned()
            .expect("expected completed turnTokenUsage");
        assert_eq!(usage["inputTokens"], 270);
        assert_eq!(usage["outputTokens"], 35);
        assert_eq!(usage["cachedInputTokens"], 130);
        assert_eq!(usage["reasoningTokens"], 15);
    }

    // Subcase B: p1 succeeds, accepted p2 later fails -> p1's delivery & interim usage survive!
    {
        let mut harness = MockAgyHarness::open("1.5.20").await;
        let ctx_a = vec![conn_provider::AppContextEntry {
            key: "a".into(),
            text: "val-a".into(),
        }];
        let ctx_b = vec![conn_provider::AppContextEntry {
            key: "b".into(),
            text: "val-b".into(),
        }];
        harness
            .session
            .start_turn(harness.turn_input("step 1", ctx_a.clone()))
            .await
            .expect("start_turn");
        let p1 = harness.next_outbound().await;
        tokio::task::yield_now().await;
        let turn_id = harness.current_provider_turn_id();

        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": harness.session_id,
                    "update": {
                        "sessionUpdate": "agent_thought_chunk",
                        "content": {"type": "text", "text": "thinking on step 1"}
                    }
                }
            }))
            .await;
        tokio::task::yield_now().await;

        let s_session = harness.session.clone();
        let s_input = harness.steer_input(&turn_id, "s1", "step 2", ctx_b.clone());
        let s_task = tokio::spawn(async move { s_session.steer_turn(s_input).await });
        let p2 = harness.next_outbound().await;

        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "id": p1["id"],
                "result": {
                    "stopReason": "end_turn",
                    "usage": {"inputTokens": 100, "outputTokens": 20}
                }
            }))
            .await;
        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": harness.session_id,
                    "update": {
                        "sessionUpdate": "agent_thought_chunk",
                        "content": {"type": "text", "text": "thinking on steer"}
                    }
                }
            }))
            .await;
        assert!(s_task.await.unwrap().is_ok());

        // Accepted p2 later fails with refusal and NO usage.
        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "id": p2["id"],
                "result": {"stopReason": "refusal"}
            }))
            .await;
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;

        let usage = crate::lock(&harness.events)
            .iter()
            .rfind(|e| {
                e["type"] == "provider_turn.updated" && e["providerTurn"]["status"] == "failed"
            })
            .and_then(|e| e["providerTurn"].get("turnTokenUsage"))
            .cloned()
            .expect("expected partial turnTokenUsage from p1");
        assert_eq!(usage["inputTokens"], 100);
        assert_eq!(usage["outputTokens"], 20);
        assert_eq!(usage["usageStatus"], "partial");

        // Turn 2 proves p1's delivery stayed committed while failed p2's `b` was NOT committed.
        let mut next_ctx = ctx_a;
        next_ctx.extend(ctx_b);
        harness
            .session
            .start_turn(harness.turn_input_with_ordinal(2, "next turn", next_ctx))
            .await
            .expect("start_turn 2");
        let t2 = harness.next_outbound().await;
        let t2_texts: Vec<&str> = t2["params"]["prompt"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|b| b["text"].as_str())
            .collect();
        assert!(!t2_texts.iter().any(|t| t.contains("<external_a>")));
        assert!(
            t2_texts
                .iter()
                .any(|t| t.contains("<external_b>val-b</external_b>"))
        );
        assert_eq!(t2_texts.last().copied(), Some("next turn"));
    }
}

#[tokio::test(start_paused = true)]
#[ignore = "legacy blocking steer_turn receipt behavior"]
async fn antigravity_session_info_update_does_not_accept_pending_steer_before_refusal() {
    let mut harness = MockAgyHarness::open("1.5.20").await;
    harness
        .session
        .start_turn(harness.turn_input("original task", Vec::new()))
        .await
        .expect("start_turn");
    let p1 = harness.next_outbound().await;
    tokio::task::yield_now().await;
    let turn_id = harness.current_provider_turn_id();

    // Admit p1 via execution update.
    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": harness.session_id,
                "update": {
                    "sessionUpdate": "agent_thought_chunk",
                    "content": {"type": "text", "text": "thinking"}
                }
            }
        }))
        .await;
    tokio::task::yield_now().await;

    let s_session = harness.session.clone();
    let s_input = harness.steer_input(&turn_id, "s1", "steer task", Vec::new());
    let s_task = tokio::spawn(async move { s_session.steer_turn(s_input).await });
    let p2 = harness.next_outbound().await;

    // p1 completes with end_turn while steer p2 is still on the wire.
    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "id": p1["id"],
            "result": {"stopReason": "end_turn"}
        }))
        .await;
    // Metadata updates (session_info_update, usage_update, mode/command updates) must NOT
    // prematurely accept the pending steer.
    for update in [
        json!({"sessionUpdate": "session_info_update", "title": "Original Task"}),
        json!({"sessionUpdate": "usage_update", "used": 100, "size": 1000}),
        json!({"sessionUpdate": "current_mode_update", "currentModeId": "default"}),
    ] {
        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {"sessionId": harness.session_id, "update": update}
            }))
            .await;
    }
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;
    assert!(
        !s_task.is_finished(),
        "metadata updates must not accept a pending steer"
    );

    // Steer refusal must still decline cleanly and settle the stashed original reply.
    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "id": p2["id"],
            "result": {"stopReason": "refusal"}
        }))
        .await;
    let err = s_task
        .await
        .unwrap()
        .expect_err("refused steer must decline");
    assert!(
        err.to_string().contains("refused"),
        "unexpected steer error: {err}"
    );
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;

    assert!(!harness.session.has_turn().await);
    let terminals = harness.terminals();
    assert_eq!(terminals.len(), 1, "{terminals:?}");
    assert_eq!(terminals[0]["status"], "completed");
}

#[tokio::test(start_paused = true)]
async fn antigravity_delayed_echo_during_busy_retry_backoff_does_not_drop_retry() {
    let mut harness = MockAgyHarness::open("1.5.20").await;
    harness
        .session
        .start_turn(harness.turn_input("initial work", Vec::new()))
        .await
        .expect("start_turn");
    let p1 = harness.next_outbound().await;

    // Peer rejects p1 as busy; session arms a 1s retry backoff (`retrying == true`).
    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "id": p1["id"],
            "error": {"code": -32603, "message": "Agent is already processing another prompt"}
        }))
        .await;
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;

    // A delayed/stale user_message_chunk echo arriving during the 1s backoff must NOT mark
    // the rejected initial prompt ready or clear `retry_prompt`.
    tokio::time::advance(Duration::from_millis(100)).await;
    harness.emit_user_echo("initial work").await;
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;

    // Advance past the 1s busy-retry timer: the retried `session/prompt` must still fire.
    tokio::time::advance(Duration::from_secs(1)).await;
    let p1_retry = harness.next_outbound().await;
    assert_eq!(p1_retry["method"], "session/prompt");
    assert_ne!(p1_retry["id"], p1["id"]);

    // Echo + completion on the retried request settles cleanly.
    harness.emit_user_echo("initial work").await;
    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "id": p1_retry["id"],
            "result": {"stopReason": "end_turn"}
        }))
        .await;
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;

    assert!(!harness.session.has_turn().await);
    let terminals = harness.terminals();
    assert_eq!(terminals.len(), 1, "{terminals:?}");
    assert_eq!(terminals[0]["status"], "completed");
}

#[tokio::test(start_paused = true)]
async fn antigravity_draining_execution_during_busy_retry_backoff_keeps_retry() {
    for update in [
        json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "draining"}}),
        json!({"sessionUpdate": "compaction_update", "compactionId": "old", "status": "completed"}),
    ] {
        let mut harness = MockAgyHarness::open("1.5.20").await;
        harness
            .session
            .start_turn(harness.turn_input("initial work", Vec::new()))
            .await
            .expect("start turn");
        let initial = harness.next_outbound().await;
        harness
            .emit(json!({
                "jsonrpc": "2.0", "id": initial["id"],
                "error": {"code": -32603, "message": "Agent is already processing another prompt"}
            }))
            .await;
        harness.drain().await;
        tokio::time::advance(Duration::from_millis(100)).await;
        harness
            .emit(json!({
                "jsonrpc": "2.0", "method": "session/update",
                "params": {"sessionId": harness.session_id, "update": update}
            }))
            .await;
        harness.drain().await;
        tokio::time::advance(Duration::from_secs(1)).await;
        let retry = harness.next_outbound().await;
        assert_eq!(retry["method"], "session/prompt", "{update:?}");
        assert_ne!(retry["id"], initial["id"]);
        assert_eq!(retry["params"], initial["params"], "{update:?}");
        harness.emit_user_echo("initial work").await;
        harness
            .emit(json!({
                "jsonrpc": "2.0", "id": retry["id"], "result": {"stopReason": "end_turn"}
            }))
            .await;
        harness.drain().await;
        tokio::task::yield_now().await;
        assert!(!harness.session.has_turn().await, "{update:?}");
        let terminals = harness.terminals();
        assert_eq!(terminals.len(), 1, "{update:?}: {terminals:?}");
        assert_eq!(terminals[0]["status"], "completed");
        let emitted = crate::lock(&harness.events).clone();
        assert!(
            !emitted.iter().any(|e| e.to_string().contains("draining")),
            "draining prior-turn chunk during busy-retry backoff must not be emitted: {emitted:?}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn antigravity_session_info_update_before_busy_error_keeps_retry_payload() {
    let mut harness = MockAgyHarness::open("1.5.20").await;
    harness
        .session
        .start_turn(harness.turn_input("initial work", Vec::new()))
        .await
        .expect("start_turn");
    let p1 = harness.next_outbound().await;
    tokio::task::yield_now().await;
    let turn_id = harness.current_provider_turn_id();

    // A root `session_info_update` arrives before the busy RPC error. It must NOT open steer
    // admission and must NOT strip `retry_prompt`.
    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": harness.session_id,
                "update": {"sessionUpdate": "session_info_update", "title": "Initial Work"}
            }
        }))
        .await;
    tokio::task::yield_now().await;

    // A steer sent right after `session_info_update` (before any execution or busy error) must
    // NOT be dispatched onto the wire ahead of p1's busy error.
    let s_session = harness.session.clone();
    let s_input = harness.steer_input(&turn_id, "s1", "too early", Vec::new());
    let s_task = tokio::spawn(async move { s_session.steer_turn(s_input).await });
    tokio::task::yield_now().await;
    assert!(
        harness.outbound.try_recv().is_err(),
        "session_info_update must not open steer admission"
    );

    // Busy RPC error arrives -> wakes the waiting steer to decline cleanly and arms the 1s retry.
    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "id": p1["id"],
            "error": {"code": -32603, "message": "Agent is already processing another prompt"}
        }))
        .await;
    assert!(
        s_task.await.unwrap().is_err(),
        "steer racing ahead of busy error must decline cleanly"
    );
    assert!(
        harness.outbound.try_recv().is_err(),
        "declined steer must not have been written to wire"
    );

    // Advance past the 1s retry timer: the retried prompt must fire and complete cleanly.
    tokio::time::advance(Duration::from_secs(1)).await;
    let p1_retry = harness.next_outbound().await;
    assert_eq!(p1_retry["method"], "session/prompt");
    assert_ne!(p1_retry["id"], p1["id"]);

    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "id": p1_retry["id"],
            "result": {"stopReason": "end_turn"}
        }))
        .await;
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;

    assert!(!harness.session.has_turn().await);
    let terminals = harness.terminals();
    assert_eq!(terminals.len(), 1, "{terminals:?}");
    assert_eq!(terminals[0]["status"], "completed");

    // Turn 2 confirms the retried initial prompt committed its instructions and notes.
    harness
        .session
        .start_turn(harness.turn_input_with_ordinal(2, "second turn", Vec::new()))
        .await
        .expect("start_turn 2");
    let t2 = harness.next_outbound().await;
    let t2_texts: Vec<&str> = t2["params"]["prompt"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|b| b["text"].as_str())
        .collect();
    assert_eq!(t2_texts, vec!["second turn"]);
}

#[tokio::test(start_paused = true)]
async fn antigravity_execution_clears_retry_prompt_so_later_busy_error_does_not_resend() {
    let mut harness = MockAgyHarness::open("1.5.20").await;
    harness
        .session
        .start_turn(harness.turn_input("side effect work", Vec::new()))
        .await
        .expect("start_turn");
    let p1 = harness.next_outbound().await;

    // Genuine execution proves the prompt already ran; `retry_prompt` must be cleared.
    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": harness.session_id,
                "update": {
                    "sessionUpdate": "agent_thought_chunk",
                    "content": {"type": "text", "text": "executing"}
                }
            }
        }))
        .await;
    tokio::task::yield_now().await;

    // A later busy RPC error must fail the turn immediately without resending `retry_prompt`.
    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "id": p1["id"],
            "error": {"code": -32603, "message": "Agent is already processing another prompt"}
        }))
        .await;
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;

    assert!(!harness.session.has_turn().await);
    let terminals = harness.terminals();
    assert_eq!(terminals.len(), 1, "{terminals:?}");
    assert_eq!(terminals[0]["status"], "failed");

    // Even after advancing past 1s, no duplicate retry prompt is sent.
    tokio::time::advance(Duration::from_secs(2)).await;
    tokio::task::yield_now().await;
    assert!(
        harness.outbound.try_recv().is_err(),
        "already-executed prompt must never be resent"
    );
}

#[tokio::test(start_paused = true)]
async fn antigravity_interrupt_timeout_retains_steer_request_for_late_cancelled_reply() {
    // Subcase A: original prompt's successful `end_turn` (with usage + app_context) is already
    // stashed in `previous_reply` before interrupt timeout; late steer cancellation must settle
    // as `interrupted` while preserving original usage and delivered context.
    {
        let mut harness = MockAgyHarness::open("1.5.20").await;
        let ctx_a = conn_provider::AppContextEntry {
            key: "a".into(),
            text: "val-a".into(),
        };
        let ctx_b = conn_provider::AppContextEntry {
            key: "b".into(),
            text: "val-b".into(),
        };
        harness
            .session
            .start_turn(harness.turn_input("step 1", vec![ctx_a.clone()]))
            .await
            .expect("start_turn");
        let p1 = harness.next_outbound().await;
        tokio::task::yield_now().await;
        let turn_id = harness.current_provider_turn_id();

        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": harness.session_id,
                    "update": {
                        "sessionUpdate": "agent_thought_chunk",
                        "content": {"type": "text", "text": "working"}
                    }
                }
            }))
            .await;
        tokio::task::yield_now().await;

        let s_session = harness.session.clone();
        let s_input = harness.steer_input(&turn_id, "s1", "steer 1", vec![ctx_b.clone()]);
        let _s_task = tokio::spawn(async move { s_session.steer_turn(s_input).await });
        let p2 = harness.next_outbound().await;

        // Original prompt replies `end_turn` with usage, stashed on `pending_steer.previous_reply`.
        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "id": p1["id"],
                "result": {
                    "stopReason": "end_turn",
                    "usage": {"inputTokens": 100, "outputTokens": 20}
                }
            }))
            .await;
        tokio::task::yield_now().await;

        // Interrupt the turn and let STOP_CONFIRM_TIMEOUT (10s) elapse.
        let int_session = harness.session.clone();
        let int_input = conn_provider::InterruptInput {
            provider_thread: harness.provider_thread.clone(),
            provider_turn_id: turn_id.into(),
        };
        let int_task = tokio::spawn(async move { int_session.interrupt_turn(int_input).await });
        let cancel = harness.next_outbound().await;
        assert_eq!(cancel["method"], "session/cancel");

        tokio::time::advance(Duration::from_secs(11)).await;
        assert!(matches!(
            int_task.await.unwrap(),
            Err(conn_provider::ProviderError::InterruptTimeout { .. })
        ));
        assert!(harness.session.has_turn().await);

        // Late `cancelled` reply for the steer must settle as `interrupted` while preserving
        // p1's saved usage and delivered context.
        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "id": p2["id"],
                "result": {"stopReason": "cancelled"}
            }))
            .await;
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;

        assert!(!harness.session.has_turn().await);
        let terminals = harness.terminals();
        assert_eq!(terminals.len(), 1, "{terminals:?}");
        assert_eq!(terminals[0]["status"], "interrupted");

        let usage = crate::lock(&harness.events)
            .iter()
            .rfind(|e| {
                e["type"] == "provider_turn.updated" && e["providerTurn"]["status"] == "interrupted"
            })
            .and_then(|e| e["providerTurn"].get("turnTokenUsage"))
            .cloned()
            .expect("expected interrupted turnTokenUsage from saved p1 reply");
        assert_eq!(usage["inputTokens"], 100);
        assert_eq!(usage["outputTokens"], 20);
        assert_eq!(usage["usageStatus"], "partial");

        // Turn 2 proves p1's instructions, notes, and `a` committed while cancelled p2's `b` did not.
        harness
            .session
            .start_turn(harness.turn_input_with_ordinal(2, "next step", vec![ctx_a, ctx_b]))
            .await
            .expect("start_turn 2");
        let t2 = harness.next_outbound().await;
        let t2_texts: Vec<&str> = t2["params"]["prompt"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|b| b["text"].as_str())
            .collect();
        assert!(
            !t2_texts.iter().any(|t| t.contains("<external_a>")),
            "saved p1 app_context `a` must be committed: {t2_texts:?}"
        );
        assert!(
            t2_texts
                .iter()
                .any(|t| t.contains("<external_b>val-b</external_b>")),
            "cancelled steer app_context `b` must NOT be committed: {t2_texts:?}"
        );
        assert_eq!(t2_texts.last().copied(), Some("next step"));
    }

    // Subcase B: neither p1 nor p2 replied before interrupt timeout, then p2 replies `cancelled` first.
    {
        let mut harness = MockAgyHarness::open("1.5.20").await;
        harness
            .session
            .start_turn(harness.turn_input("step 1", Vec::new()))
            .await
            .expect("start_turn");
        let _p1 = harness.next_outbound().await;
        tokio::task::yield_now().await;
        let turn_id = harness.current_provider_turn_id();

        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": harness.session_id,
                    "update": {
                        "sessionUpdate": "agent_thought_chunk",
                        "content": {"type": "text", "text": "working"}
                    }
                }
            }))
            .await;
        tokio::task::yield_now().await;

        let s_session = harness.session.clone();
        let s_input = harness.steer_input(&turn_id, "s1", "steer 1", Vec::new());
        let _s_task = tokio::spawn(async move { s_session.steer_turn(s_input).await });
        let p2 = harness.next_outbound().await;

        let int_session = harness.session.clone();
        let int_input = conn_provider::InterruptInput {
            provider_thread: harness.provider_thread.clone(),
            provider_turn_id: turn_id.into(),
        };
        let int_task = tokio::spawn(async move { int_session.interrupt_turn(int_input).await });
        let cancel = harness.next_outbound().await;
        assert_eq!(cancel["method"], "session/cancel");

        tokio::time::advance(Duration::from_secs(11)).await;
        assert!(matches!(
            int_task.await.unwrap(),
            Err(conn_provider::ProviderError::InterruptTimeout { .. })
        ));

        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "id": p2["id"],
                "result": {"stopReason": "cancelled"}
            }))
            .await;
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;

        assert!(!harness.session.has_turn().await);
        let terminals = harness.terminals();
        assert_eq!(terminals.len(), 1, "{terminals:?}");
        assert_eq!(terminals[0]["status"], "interrupted");
    }
}

#[tokio::test(start_paused = true)]
#[ignore = "legacy blocking steer_turn receipt behavior"]
async fn antigravity_original_reply_after_interrupt_keeps_pending_steer_until_reply_or_expiry() {
    for original_stop in ["end_turn", "cancelled"] {
        for silent_steer in [false, true] {
            let mut harness = MockAgyHarness::open("1.5.20").await;
            harness
                .session
                .start_turn(harness.turn_input("first task", Vec::new()))
                .await
                .expect("start_turn");
            let p1 = harness.next_outbound().await;
            harness.emit_user_echo("first task").await;
            tokio::task::yield_now().await;
            let turn_id = harness.current_provider_turn_id();
            let session = harness.session.clone();
            let input = harness.steer_input(&turn_id, "s1", "steer task", Vec::new());
            let receipt = tokio::spawn(async move { session.steer_turn(input).await });
            let p2 = harness.next_outbound().await;

            let session = harness.session.clone();
            let input = InterruptInput {
                provider_thread: harness.provider_thread.clone(),
                provider_turn_id: turn_id.into(),
            };
            let interrupt = tokio::spawn(async move { session.interrupt_turn(input).await });
            assert_eq!(harness.next_outbound().await["method"], "session/cancel");
            // P1 replies only after Stop, while P2 still belongs to the peer.
            harness
                .emit(json!({
                    "jsonrpc": "2.0", "id": p1["id"],
                    "result": {"stopReason": original_stop,
                        "usage": {"inputTokens": 100, "outputTokens": 20}}
                }))
                .await;
            tokio::task::yield_now().await;
            harness.drain().await;
            assert!(harness.session.has_turn().await, "P2 still owns the turn");
            assert!(harness.terminals().is_empty());
            assert!(!receipt.is_finished(), "P1 must not release P2's receipt");

            if silent_steer {
                tokio::time::advance(Duration::from_secs(11)).await;
                assert!(matches!(
                    interrupt.await.unwrap(),
                    Err(conn_provider::ProviderError::InterruptTimeout { .. })
                ));
                tokio::time::advance(Duration::from_secs(15 * 60)).await;
                assert!(receipt.await.unwrap().is_err());
                assert!(
                    !crate::lock(&harness.stops).is_empty(),
                    "expiry must stop the agent"
                );
            } else {
                harness
                    .emit(json!({
                        "jsonrpc": "2.0", "id": p2["id"],
                        "result": {"stopReason": "cancelled"}
                    }))
                    .await;
                assert!(receipt.await.unwrap().is_err());
                interrupt.await.unwrap().expect("confirmed interrupt");
            }
            tokio::task::yield_now().await;
            assert!(!harness.session.has_turn().await);
            let terminals = harness.terminals();
            assert_eq!(terminals.len(), 1, "{terminals:?}");
            if !silent_steer {
                assert_eq!(terminals[0]["status"], "interrupted");
            }
        }
    }
}

#[tokio::test]
async fn antigravity_steer_waits_for_native_prompt_settlement() {
    for outcome in ["completed", "failed", "continue"] {
        let profile = std::env::temp_dir().join(format!(
            "conn-agy-settlement-{}",
            conn_provider_support::ids::Env::uuid(&mut conn_provider_support::ids::SystemEnv)
        ));
        let conversations = profile.join("antigravity-acp/conversations");
        std::fs::create_dir_all(&conversations).expect("create profile");
        let mut harness = MockAgyHarness::open_with_profile("1.5.20", Some(profile.clone())).await;
        harness
            .session
            .start_turn(harness.turn_input("first task", Vec::new()))
            .await
            .expect("start_turn");
        let p1 = harness.next_outbound().await;
        harness.emit_user_echo("first task").await;
        tokio::task::yield_now().await;
        harness.drain().await;
        let turn_id = harness.current_provider_turn_id();
        let db =
            rusqlite::Connection::open(conversations.join(format!("{}.db", harness.session_id)))
                .expect("open conversation");
        db.execute_batch(
            "CREATE TABLE steps(idx INTEGER, step_type INTEGER, step_payload BLOB);
            INSERT INTO steps VALUES (1, 15, X'');",
        )
        .expect("seed model step");
        if outcome != "completed" {
            let error = if outcome == "continue" {
                "Error 404, Message: model not found, Status: NOT_FOUND"
            } else {
                "Error 403, Message: permission denied, Status: PERMISSION_DENIED"
            };
            db.execute("INSERT INTO steps VALUES (2, 17, ?1)", [error.as_bytes()])
                .expect("seed error step");
        }
        drop(db);
        // Stop the actual spawn_blocking read, leaving the state lock available to steer_turn.
        let (entered, release) = harness.session.pause_prompt_settlement();
        harness
            .emit(json!({
                "jsonrpc": "2.0", "id": p1["id"], "result": {"stopReason": "end_turn"}
            }))
            .await;
        tokio::time::timeout(Duration::from_secs(5), entered)
            .await
            .expect("settlement starts")
            .expect("settlement gate");
        let session = harness.session.clone();
        let input = harness.steer_input(&turn_id, "s1", "steer task", Vec::new());
        let receipt = tokio::spawn(async move { session.steer_turn(input).await });
        assert!(
            tokio::time::timeout(Duration::from_millis(100), harness.outbound.recv())
                .await
                .is_err(),
            "steer must not be sent during {outcome} settlement"
        );
        assert!(!receipt.is_finished(), "steer waits for settlement");
        release.send(()).expect("release native read");

        if outcome == "continue" {
            let recovery = harness.next_outbound().await;
            assert_eq!(recovery["params"]["prompt"][0]["text"], "continue");
            // Settlement must wake the waiter after installing the recovery request.
            let steer = harness.next_outbound().await;
            assert_eq!(steer["params"]["prompt"][0]["text"], "steer task");
            harness.emit_user_echo("steer task").await;
            tokio::time::timeout(Duration::from_secs(5), receipt)
                .await
                .expect("steer waiter wakes")
                .expect("steer task")
                .expect("steer accepted");
            for id in [&recovery["id"], &steer["id"]] {
                harness
                    .emit(json!({
                        "jsonrpc": "2.0", "id": id, "result": {"stopReason": "end_turn"}
                    }))
                    .await;
            }
        } else {
            assert!(
                tokio::time::timeout(Duration::from_secs(5), receipt)
                    .await
                    .expect("steer waiter wakes")
                    .expect("steer task")
                    .is_err()
            );
            assert!(
                harness.outbound.try_recv().is_err(),
                "finished turn gets no steer"
            );
        }
        tokio::task::yield_now().await;
        harness.drain().await;
        let terminals = harness.terminals();
        assert_eq!(terminals.len(), 1, "{outcome}: {terminals:?}");
        assert_eq!(
            terminals[0]["status"],
            if outcome == "failed" {
                "failed"
            } else {
                "completed"
            }
        );
        harness.session.close().await;
        std::fs::remove_dir_all(profile).expect("remove profile");
    }
}

#[tokio::test]
async fn antigravity_native_continue_recovery_commits_original_delivery() {
    let profile = std::env::temp_dir().join(format!(
        "conn-agy-continue-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let conv_dir = profile.join("antigravity-acp/conversations");
    std::fs::create_dir_all(&conv_dir).expect("create temp profile dir");

    let mut harness = MockAgyHarness::open_with_profile("1.5.20", Some(profile.clone())).await;
    let ctx_a = vec![conn_provider::AppContextEntry {
        key: "a".into(),
        text: "val-a".into(),
    }];
    harness
        .session
        .start_turn(harness.turn_input("first task", ctx_a.clone()))
        .await
        .expect("start_turn");
    let p1 = harness.next_outbound().await;

    // Seed a resumable HTTP 404 after reaching the model so `settle()` issues native `continue`.
    let db_path = conv_dir.join(format!("{}.db", harness.session_id));
    let db = rusqlite::Connection::open(&db_path).expect("open conversation db");
    db.execute_batch(
        "CREATE TABLE steps(idx INTEGER, step_type INTEGER, step_payload BLOB);
         INSERT INTO steps VALUES (1, 15, X'');
         INSERT INTO steps VALUES (2, 17, CAST('Error 404, Message: model not found, Status: NOT_FOUND' AS BLOB));",
    )
    .expect("seed 404 step");

    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "id": p1["id"],
            "result": {"stopReason": "end_turn"}
        }))
        .await;
    let p_cont = harness.next_outbound().await;
    assert_eq!(p_cont["method"], "session/prompt");
    assert_eq!(p_cont["params"]["prompt"][0]["text"], "continue");

    // Record a clean step after the 404 so the resumed `continue` settles cleanly.
    db.execute("INSERT INTO steps VALUES (3, 15, X'')", [])
        .expect("insert clean step");
    drop(db);

    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "id": p_cont["id"],
            "result": {"stopReason": "end_turn"}
        }))
        .await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while harness.session.has_turn().await && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!harness.session.has_turn().await);
    let terminals = harness.terminals();
    assert_eq!(terminals.len(), 1, "{terminals:?}");
    assert_eq!(terminals[0]["status"], "completed");

    // Turn 2 must NOT resend `<conn_instructions>`, `<runtime_info>`, or `<external_a>`.
    harness
        .session
        .start_turn(harness.turn_input_with_ordinal(2, "second task", ctx_a))
        .await
        .expect("start_turn 2");
    let t2 = harness.next_outbound().await;
    let t2_texts: Vec<&str> = t2["params"]["prompt"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|b| b["text"].as_str())
        .collect();
    assert_eq!(
        t2_texts,
        vec!["second task"],
        "native continue must commit original instructions, notes, and app_context: {t2_texts:?}"
    );

    let _ = std::fs::remove_dir_all(&profile);
}

#[tokio::test(start_paused = true)]
async fn antigravity_post_compaction_turn_commits_both_initial_and_steer_app_context() {
    let mut harness = MockAgyHarness::open("1.5.20").await;
    let ctx_a = conn_provider::AppContextEntry {
        key: "a".into(),
        text: "val-a".into(),
    };
    let ctx_b = conn_provider::AppContextEntry {
        key: "b".into(),
        text: "val-b".into(),
    };

    // Turn 1 delivers both `a` and `b`.
    harness
        .session
        .start_turn(harness.turn_input("before compaction", vec![ctx_a.clone(), ctx_b.clone()]))
        .await
        .expect("start_turn 1");
    let p1 = harness.next_outbound().await;
    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "id": p1["id"],
            "result": {"stopReason": "end_turn"}
        }))
        .await;
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;
    assert!(!harness.session.has_turn().await);

    // A compaction completes while idle, invalidating delivered instructions/context.
    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": harness.session_id,
                "update": {
                    "sessionUpdate": "compaction_update",
                    "compactionId": "cmp-1",
                    "status": "completed"
                }
            }
        }))
        .await;
    tokio::task::yield_now().await;

    // Turn 2 carries `a`, and an accepted steer during Turn 2 carries `b`.
    harness
        .session
        .start_turn(harness.turn_input_with_ordinal(2, "after compaction", vec![ctx_a.clone()]))
        .await
        .expect("start_turn 2");
    let p2 = harness.next_outbound().await;
    let p2_texts: Vec<&str> = p2["params"]["prompt"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|b| b["text"].as_str())
        .collect();
    assert!(
        p2_texts
            .iter()
            .any(|t| t.contains("<external_a>val-a</external_a>")),
        "post-compaction turn must resend a: {p2_texts:?}"
    );
    tokio::task::yield_now().await;
    let turn_id = crate::lock(&harness.events)
        .iter()
        .rev()
        .find_map(|e| e["providerTurn"]["id"].as_str().map(str::to_owned))
        .expect("turn 2 id");

    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": harness.session_id,
                "update": {
                    "sessionUpdate": "agent_thought_chunk",
                    "content": {"type": "text", "text": "thinking"}
                }
            }
        }))
        .await;
    tokio::task::yield_now().await;

    let s_session = harness.session.clone();
    let s_input = harness.steer_input(
        &turn_id,
        "s2",
        "steer after compaction",
        vec![ctx_b.clone()],
    );
    let s_task = tokio::spawn(async move { s_session.steer_turn(s_input).await });
    let p2_steer = harness.next_outbound().await;
    let p2_steer_texts: Vec<&str> = p2_steer["params"]["prompt"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|b| b["text"].as_str())
        .collect();
    assert!(
        p2_steer_texts
            .iter()
            .any(|t| t.contains("<external_b>val-b</external_b>")),
        "post-compaction steer must resend b: {p2_steer_texts:?}"
    );

    // p2 settles as superseded, execution update accepts steer, steer settles.
    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "id": p2["id"],
            "result": {"stopReason": "end_turn"}
        }))
        .await;
    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": harness.session_id,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": "done"}
                }
            }
        }))
        .await;
    assert!(s_task.await.unwrap().is_ok());

    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "id": p2_steer["id"],
            "result": {"stopReason": "end_turn"}
        }))
        .await;
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;
    assert!(!harness.session.has_turn().await);

    // Turn 3 must resend NEITHER `a` NOR `b` (and no instructions/notes).
    harness
        .session
        .start_turn(harness.turn_input_with_ordinal(3, "turn three", vec![ctx_a, ctx_b]))
        .await
        .expect("start_turn 3");
    let p3 = harness.next_outbound().await;
    let p3_texts: Vec<&str> = p3["params"]["prompt"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|b| b["text"].as_str())
        .collect();
    assert_eq!(
        p3_texts,
        vec!["turn three"],
        "both initial and steer post-compaction app_context must commit: {p3_texts:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn antigravity_steer_reply_before_original_prompt_commits_original_delivery_and_sums_late_usage()
 {
    // Subcase A: immediate steer completion followed shortly by late original reply with usage ->
    // bounded pre-terminal grace merges usage and settles ONCE with 140/30 `complete` (no
    // post-terminal `provider_turn.updated`).
    {
        let mut harness = MockAgyHarness::open("1.5.20").await;
        let ctx_a = conn_provider::AppContextEntry {
            key: "a".into(),
            text: "val-a".into(),
        };
        let ctx_b = conn_provider::AppContextEntry {
            key: "b".into(),
            text: "val-b".into(),
        };
        harness
            .session
            .start_turn(harness.turn_input("initial step", vec![ctx_a.clone()]))
            .await
            .expect("start_turn 1");
        let p1 = harness.next_outbound().await;
        tokio::task::yield_now().await;
        let turn_id = harness.current_provider_turn_id();

        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": harness.session_id,
                    "update": {
                        "sessionUpdate": "agent_thought_chunk",
                        "content": {"type": "text", "text": "thinking"}
                    }
                }
            }))
            .await;
        tokio::task::yield_now().await;

        let s_session = harness.session.clone();
        let s_input = harness.steer_input(&turn_id, "s1", "steer step", vec![ctx_b.clone()]);
        let s_task = tokio::spawn(async move { s_session.steer_turn(s_input).await });
        let p2 = harness.next_outbound().await;

        // Steer replies `end_turn` BEFORE original prompt p1 has replied at all.
        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "id": p2["id"],
                "result": {
                    "stopReason": "end_turn",
                    "usage": {"inputTokens": 40, "outputTokens": 10}
                }
            }))
            .await;
        assert!(s_task.await.unwrap().is_ok());
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        // Turn briefly waits pre-terminal for p1's late reply.
        assert!(harness.session.has_turn().await);
        assert!(harness.terminals().is_empty());

        // Late original prompt p1 arrives within the grace window -> merges usage and settles once.
        tokio::time::advance(Duration::from_millis(50)).await;
        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "id": p1["id"],
                "result": {
                    "stopReason": "end_turn",
                    "usage": {"inputTokens": 100, "outputTokens": 20}
                }
            }))
            .await;
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        assert!(!harness.session.has_turn().await);

        let completed_updates: Vec<Value> = crate::lock(&harness.events)
            .iter()
            .filter(|e| {
                e["type"] == "provider_turn.updated"
                    && e["providerTurn"]["id"] == turn_id
                    && e["providerTurn"]["status"] == "completed"
            })
            .cloned()
            .collect();
        assert_eq!(
            completed_updates.len(),
            1,
            "turn must settle with exactly one completed provider_turn.updated: {completed_updates:?}"
        );
        let usage = &completed_updates[0]["providerTurn"]["turnTokenUsage"];
        assert_eq!(usage["inputTokens"], 140);
        assert_eq!(usage["outputTokens"], 30);
        assert_eq!(usage["usageStatus"], "complete");

        // Turn 2 must NOT resend p1's instructions, notes, or `a`, nor p2's `b`.
        harness
            .session
            .start_turn(harness.turn_input_with_ordinal(2, "next turn", vec![ctx_a, ctx_b]))
            .await
            .expect("start_turn 2");
        let t2 = harness.next_outbound().await;
        let t2_texts: Vec<&str> = t2["params"]["prompt"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|b| b["text"].as_str())
            .collect();
        assert_eq!(
            t2_texts,
            vec!["next turn"],
            "original prompt delivery must commit even when steer replies first: {t2_texts:?}"
        );
    }

    // Subcase C: superseded original returns `Ok` with `usage: None` -> settles with `partial`
    // (must NOT falsely label steer-only counters `complete`).
    {
        let mut harness = MockAgyHarness::open("1.5.20").await;
        harness
            .session
            .start_turn(harness.turn_input("initial", Vec::new()))
            .await
            .expect("start_turn");
        let p1 = harness.next_outbound().await;
        tokio::task::yield_now().await;
        let turn_id = harness.current_provider_turn_id();

        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": harness.session_id,
                    "update": {
                        "sessionUpdate": "agent_thought_chunk",
                        "content": {"type": "text", "text": "thinking"}
                    }
                }
            }))
            .await;
        tokio::task::yield_now().await;

        let s_session = harness.session.clone();
        let s_input = harness.steer_input(&turn_id, "s1", "steer", Vec::new());
        let s_task = tokio::spawn(async move { s_session.steer_turn(s_input).await });
        let p2 = harness.next_outbound().await;

        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "id": p2["id"],
                "result": {
                    "stopReason": "end_turn",
                    "usage": {"inputTokens": 40, "outputTokens": 10}
                }
            }))
            .await;
        assert!(s_task.await.unwrap().is_ok());

        // Original returns `Ok` with NO `usage` field.
        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "id": p1["id"],
                "result": {"stopReason": "end_turn"}
            }))
            .await;
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        assert!(!harness.session.has_turn().await);

        let usage = crate::lock(&harness.events)
            .iter()
            .rfind(|e| {
                e["type"] == "provider_turn.updated" && e["providerTurn"]["status"] == "completed"
            })
            .and_then(|e| e["providerTurn"].get("turnTokenUsage"))
            .cloned()
            .expect("expected turnTokenUsage");
        assert_eq!(usage["inputTokens"], 40);
        assert_eq!(usage["outputTokens"], 10);
        assert_eq!(usage["usageStatus"], "partial");
    }

    // Subcase D: superseded original misses the 2s grace window and arrives during Turn 2 ->
    // Turn 1 settles as `partial` at timeout, and the stale reply during Turn 2 is completely
    // ignored (never charges Turn 2 and never emits post-terminal `provider_turn.updated`).
    {
        let mut harness = MockAgyHarness::open("1.5.20").await;
        harness
            .session
            .start_turn(harness.turn_input("turn one", Vec::new()))
            .await
            .expect("start_turn 1");
        let p1 = harness.next_outbound().await;
        tokio::task::yield_now().await;
        let turn1_id = harness.current_provider_turn_id();

        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": harness.session_id,
                    "update": {
                        "sessionUpdate": "agent_thought_chunk",
                        "content": {"type": "text", "text": "thinking"}
                    }
                }
            }))
            .await;
        tokio::task::yield_now().await;

        let s_session = harness.session.clone();
        let s_input = harness.steer_input(&turn1_id, "s1", "steer one", Vec::new());
        let s_task = tokio::spawn(async move { s_session.steer_turn(s_input).await });
        let p2 = harness.next_outbound().await;

        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "id": p2["id"],
                "result": {
                    "stopReason": "end_turn",
                    "usage": {"inputTokens": 40, "outputTokens": 10}
                }
            }))
            .await;
        assert!(s_task.await.unwrap().is_ok());
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;

        // Advance past the 2s grace window -> Turn 1 settles as `partial`.
        tokio::time::advance(Duration::from_secs(2) + Duration::from_millis(50)).await;
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        assert!(!harness.session.has_turn().await);
        let t1_updates_before: usize = crate::lock(&harness.events)
            .iter()
            .filter(|e| e["type"] == "provider_turn.updated" && e["providerTurn"]["id"] == turn1_id)
            .count();
        let t1_usage = crate::lock(&harness.events)
            .iter()
            .rfind(|e| {
                e["type"] == "provider_turn.updated"
                    && e["providerTurn"]["id"] == turn1_id
                    && e["providerTurn"]["status"] == "completed"
            })
            .and_then(|e| e["providerTurn"].get("turnTokenUsage"))
            .cloned()
            .expect("expected Turn 1 partial usage");
        assert_eq!(t1_usage["inputTokens"], 40);
        assert_eq!(t1_usage["outputTokens"], 10);
        assert_eq!(t1_usage["usageStatus"], "partial");

        // Turn 2 starts; stale p1 reply arrives during Turn 2.
        harness
            .session
            .start_turn(harness.turn_input_with_ordinal(2, "turn two", Vec::new()))
            .await
            .expect("start_turn 2");
        let t2 = harness.next_outbound().await;
        tokio::task::yield_now().await;

        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "id": p1["id"],
                "result": {
                    "stopReason": "end_turn",
                    "usage": {"inputTokens": 100, "outputTokens": 20}
                }
            }))
            .await;
        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "id": t2["id"],
                "result": {
                    "stopReason": "end_turn",
                    "usage": {"inputTokens": 15, "outputTokens": 5}
                }
            }))
            .await;
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        assert!(!harness.session.has_turn().await);

        let t1_updates_after: usize = crate::lock(&harness.events)
            .iter()
            .filter(|e| e["type"] == "provider_turn.updated" && e["providerTurn"]["id"] == turn1_id)
            .count();
        assert_eq!(
            t1_updates_after, t1_updates_before,
            "stale p1 reply must never emit post-terminal provider_turn.updated for Turn 1"
        );
        let t2_usage = crate::lock(&harness.events)
            .iter()
            .rfind(|e| {
                e["type"] == "provider_turn.updated"
                    && e["providerTurn"]["id"] != turn1_id
                    && e["providerTurn"]["status"] == "completed"
            })
            .and_then(|e| e["providerTurn"].get("turnTokenUsage"))
            .cloned()
            .expect("expected Turn 2 usage");
        assert_eq!(t2_usage["inputTokens"], 15);
        assert_eq!(t2_usage["outputTokens"], 5);
        assert_eq!(t2_usage["usageStatus"], "complete");
    }

    // Subcase E: accepted steer fails (`refusal`) while superseded p1 is still outstanding;
    // late p1 reply arriving during Turn 2 is completely ignored and never charges Turn 2.
    {
        let mut harness = MockAgyHarness::open("1.5.20").await;
        let ctx_a = conn_provider::AppContextEntry {
            key: "a".into(),
            text: "val-a".into(),
        };
        harness
            .session
            .start_turn(harness.turn_input("turn one", vec![ctx_a.clone()]))
            .await
            .expect("start_turn 1");
        let p1 = harness.next_outbound().await;
        tokio::task::yield_now().await;
        let turn1_id = harness.current_provider_turn_id();

        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": harness.session_id,
                    "update": {
                        "sessionUpdate": "agent_thought_chunk",
                        "content": {"type": "text", "text": "thinking"}
                    }
                }
            }))
            .await;
        tokio::task::yield_now().await;

        let s_session = harness.session.clone();
        let s_input = harness.steer_input(&turn1_id, "s1", "steer fails", Vec::new());
        let s_task = tokio::spawn(async move { s_session.steer_turn(s_input).await });
        let p2 = harness.next_outbound().await;
        harness.emit_user_echo("steer fails").await;
        assert!(s_task.await.unwrap().is_ok());

        // Accepted steer fails with refusal -> Turn 1 fails immediately without waiting for p1.
        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "id": p2["id"],
                "result": {"stopReason": "refusal"}
            }))
            .await;
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        assert!(!harness.session.has_turn().await);

        // Turn 2 starts; stale p1 reply arrives with usage during Turn 2 and must be ignored.
        harness
            .session
            .start_turn(harness.turn_input_with_ordinal(2, "turn two", Vec::new()))
            .await
            .expect("start_turn 2");
        let t2 = harness.next_outbound().await;
        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "id": p1["id"],
                "result": {
                    "stopReason": "end_turn",
                    "usage": {"inputTokens": 999, "outputTokens": 888}
                }
            }))
            .await;
        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "id": t2["id"],
                "result": {
                    "stopReason": "end_turn",
                    "usage": {"inputTokens": 12, "outputTokens": 3}
                }
            }))
            .await;
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        assert!(!harness.session.has_turn().await);

        let t2_usage = crate::lock(&harness.events)
            .iter()
            .rfind(|e| {
                e["type"] == "provider_turn.updated"
                    && e["providerTurn"]["id"] != turn1_id
                    && e["providerTurn"]["status"] == "completed"
            })
            .and_then(|e| e["providerTurn"].get("turnTokenUsage"))
            .cloned()
            .expect("expected Turn 2 usage");
        assert_eq!(t2_usage["inputTokens"], 12);
        assert_eq!(t2_usage["outputTokens"], 3);
        assert_eq!(t2_usage["usageStatus"], "complete");

        // Turn 3 requesting `a` proves stale p1's delivery was retired when Turn 1 ended.
        harness
            .session
            .start_turn(harness.turn_input_with_ordinal(3, "turn three", vec![ctx_a]))
            .await
            .expect("start_turn 3");
        let t3 = harness.next_outbound().await;
        let t3_texts: Vec<&str> = t3["params"]["prompt"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|b| b["text"].as_str())
            .collect();
        assert!(
            t3_texts
                .iter()
                .any(|t| t.contains("<external_a>val-a</external_a>")),
            "retired p1 delivery must not commit during Turn 2: {t3_texts:?}"
        );
    }

    // Subcase B: turn stays open in deferred finalization when steer replies first; late p1 reply
    // still contributes its usage before finalization.
    {
        let mut harness = MockAgyHarness::open("1.5.20").await;
        harness
            .session
            .start_turn(harness.turn_input("run command", Vec::new()))
            .await
            .expect("start_turn");
        let p1 = harness.next_outbound().await;
        tokio::task::yield_now().await;
        let turn_id = harness.current_provider_turn_id();

        // Foreground command holds deferred finalization open after prompt settlement.
        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": harness.session_id,
                    "update": {
                        "sessionUpdate": "tool_call",
                        "toolCallId": "cmd-1",
                        "title": "sleep",
                        "kind": "execute",
                        "status": "in_progress",
                        "rawInput": {"CommandLine": "sleep 5", "WaitMsBeforeAsync": 5000}
                    }
                }
            }))
            .await;
        tokio::task::yield_now().await;

        let s_session = harness.session.clone();
        let s_input = harness.steer_input(&turn_id, "s1", "steer while running", Vec::new());
        let s_task = tokio::spawn(async move { s_session.steer_turn(s_input).await });
        let p2 = harness.next_outbound().await;

        // Steer replies first while command is still open.
        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "id": p2["id"],
                "result": {
                    "stopReason": "end_turn",
                    "usage": {"inputTokens": 40, "outputTokens": 10}
                }
            }))
            .await;
        assert!(s_task.await.unwrap().is_ok());
        tokio::task::yield_now().await;
        assert!(harness.session.has_turn().await);

        // Late p1 reply arrives before finalization carrying p1's usage.
        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "id": p1["id"],
                "result": {
                    "stopReason": "end_turn",
                    "usage": {"inputTokens": 100, "outputTokens": 20}
                }
            }))
            .await;
        // Command completes and follow-up usage closes the wake so deferred finalization fires.
        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": harness.session_id,
                    "update": {
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": "cmd-1",
                        "title": "sleep",
                        "kind": "execute",
                        "status": "completed",
                        "rawOutput": {"output": "ok", "exit_code": 0}
                    }
                }
            }))
            .await;
        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": harness.session_id,
                    "update": {
                        "sessionUpdate": "usage_update",
                        "used": 140,
                        "size": 1048576
                    }
                }
            }))
            .await;
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        tokio::time::advance(session::FINALIZE_DEBOUNCE + Duration::from_millis(50)).await;
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;

        assert!(!harness.session.has_turn().await);
        let usage = crate::lock(&harness.events)
            .iter()
            .rfind(|e| {
                e["type"] == "provider_turn.updated" && e["providerTurn"]["status"] == "completed"
            })
            .and_then(|e| e["providerTurn"].get("turnTokenUsage"))
            .cloned()
            .expect("expected completed turnTokenUsage");
        assert_eq!(usage["inputTokens"], 140);
        assert_eq!(usage["outputTokens"], 30);
    }
}

#[tokio::test(start_paused = true)]
async fn antigravity_out_of_order_steers_preserve_newest_context_key_value() {
    let mut harness = MockAgyHarness::open("1.5.20").await;
    let ctx_k_a = conn_provider::AppContextEntry {
        key: "k".into(),
        text: "A".into(),
    };
    let ctx_k_b = conn_provider::AppContextEntry {
        key: "k".into(),
        text: "B".into(),
    };

    // Original prompt p1 carries `k = A`.
    harness
        .session
        .start_turn(harness.turn_input("original", vec![ctx_k_a.clone()]))
        .await
        .expect("start_turn 1");
    let p1 = harness.next_outbound().await;
    tokio::task::yield_now().await;
    let turn_id = harness.current_provider_turn_id();

    // Admit p1 via execution update.
    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": harness.session_id,
                "update": {
                    "sessionUpdate": "agent_thought_chunk",
                    "content": {"type": "text", "text": "thinking"}
                }
            }
        }))
        .await;
    tokio::task::yield_now().await;

    // Steer 1 (p2) carries `k = B` and is accepted via echo while p1 is still outstanding.
    let s1_session = harness.session.clone();
    let s1_input = harness.steer_input(&turn_id, "s1", "steer one", vec![ctx_k_b.clone()]);
    let s1_task = tokio::spawn(async move { s1_session.steer_turn(s1_input).await });
    let p2 = harness.next_outbound().await;
    harness.emit_user_echo("steer one").await;
    assert!(s1_task.await.unwrap().is_ok());

    // Steer 2 (p3) carries no `k`.
    let s2_session = harness.session.clone();
    let s2_input = harness.steer_input(&turn_id, "s2", "steer two", Vec::new());
    let s2_task = tokio::spawn(async move { s2_session.steer_turn(s2_input).await });
    let p3 = harness.next_outbound().await;

    // Steer 1 (p2) settles BEFORE p1, and steer 2 (p3) is accepted -> commits `k = B` first!
    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "id": p2["id"],
            "result": {"stopReason": "end_turn"}
        }))
        .await;
    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": harness.session_id,
                "update": {
                    "sessionUpdate": "agent_thought_chunk",
                    "content": {"type": "text", "text": "on steer two"}
                }
            }
        }))
        .await;
    assert!(s2_task.await.unwrap().is_ok());

    // Now p3 completes and late p1 settles -> p1's older `k = A` MUST NOT overwrite newer `k = B`!
    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "id": p3["id"],
            "result": {"stopReason": "end_turn"}
        }))
        .await;
    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "id": p1["id"],
            "result": {"stopReason": "end_turn"}
        }))
        .await;
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;
    assert!(!harness.session.has_turn().await);

    // Turn 2 requesting `k = B` should NOT resend `B` (since `B` remained committed).
    harness
        .session
        .start_turn(harness.turn_input_with_ordinal(2, "check B", vec![ctx_k_b]))
        .await
        .expect("start_turn 2");
    let t2 = harness.next_outbound().await;
    let t2_texts: Vec<&str> = t2["params"]["prompt"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|b| b["text"].as_str())
        .collect();
    assert_eq!(
        t2_texts,
        vec!["check B"],
        "newer `k = B` must remain committed after older p1 settled: {t2_texts:?}"
    );
    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "id": t2["id"],
            "result": {"stopReason": "end_turn"}
        }))
        .await;
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;

    // Turn 3 requesting `k = A` MUST send `<external_k>A</external_k>` because the session last
    // committed `B`, not `A`.
    harness
        .session
        .start_turn(harness.turn_input_with_ordinal(3, "request A", vec![ctx_k_a]))
        .await
        .expect("start_turn 3");
    let t3 = harness.next_outbound().await;
    let t3_texts: Vec<&str> = t3["params"]["prompt"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|b| b["text"].as_str())
        .collect();
    assert!(
        t3_texts
            .iter()
            .any(|t| t.contains("<external_k>A</external_k>")),
        "turn requesting older `k = A` must resend A when newer `k = B` is committed: {t3_texts:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn antigravity_context_dedup_accounts_for_in_flight_pending_deliveries() {
    let mut harness = MockAgyHarness::open("1.5.20").await;
    let ctx_k_a = conn_provider::AppContextEntry {
        key: "k".into(),
        text: "A".into(),
    };
    let ctx_k_b = conn_provider::AppContextEntry {
        key: "k".into(),
        text: "B".into(),
    };

    // Turn 1 commits `k = A`.
    harness
        .session
        .start_turn(harness.turn_input("turn one", vec![ctx_k_a.clone()]))
        .await
        .expect("start_turn 1");
    let t1 = harness.next_outbound().await;
    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "id": t1["id"],
            "result": {"stopReason": "end_turn"}
        }))
        .await;
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;
    assert!(!harness.session.has_turn().await);

    // Turn 2 sends in-flight `k = B` (uncommitted while running).
    harness
        .session
        .start_turn(harness.turn_input_with_ordinal(2, "turn two", vec![ctx_k_b]))
        .await
        .expect("start_turn 2");
    let t2_p1 = harness.next_outbound().await;
    let t2_p1_texts: Vec<&str> = t2_p1["params"]["prompt"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|b| b["text"].as_str())
        .collect();
    assert!(
        t2_p1_texts
            .iter()
            .any(|t| t.contains("<external_k>B</external_k>")),
        "Turn 2 initial prompt must send `k = B`: {t2_p1_texts:?}"
    );
    tokio::task::yield_now().await;
    let turn2_id = crate::lock(&harness.events)
        .iter()
        .rev()
        .find_map(|e| e["providerTurn"]["id"].as_str().map(str::to_owned))
        .expect("turn 2 id");

    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": harness.session_id,
                "update": {
                    "sessionUpdate": "agent_thought_chunk",
                    "content": {"type": "text", "text": "thinking on B"}
                }
            }
        }))
        .await;
    tokio::task::yield_now().await;

    // Steer during Turn 2 switches `k` back to `A`: even though committed `delivered_context`
    // still holds `A`, the effective latest sent value in flight is `B`, so the steer MUST send `A`.
    let s_session = harness.session.clone();
    let s_input = harness.steer_input(&turn2_id, "s-revert", "revert to A", vec![ctx_k_a]);
    let s_task = tokio::spawn(async move { s_session.steer_turn(s_input).await });
    let t2_p2 = harness.next_outbound().await;
    let t2_p2_texts: Vec<&str> = t2_p2["params"]["prompt"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|b| b["text"].as_str())
        .collect();
    assert!(
        t2_p2_texts
            .iter()
            .any(|t| t.contains("<external_k>A</external_k>")),
        "steer reverting `k` from in-flight `B` back to committed `A` must send `k = A`: {t2_p2_texts:?}"
    );

    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "id": t2_p1["id"],
            "result": {"stopReason": "end_turn"}
        }))
        .await;
    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "id": t2_p2["id"],
            "result": {"stopReason": "end_turn"}
        }))
        .await;
    assert!(s_task.await.unwrap().is_ok());
}

#[tokio::test(start_paused = true)]
#[ignore = "legacy blocking steer_turn receipt behavior"]
async fn antigravity_echo_rejection_persists_across_sideband_metadata_updates() {
    for with_message_id in [true, false] {
        let mut harness = MockAgyHarness::open("1.5.20").await;
        harness
            .session
            .start_turn(harness.turn_input("say hello", Vec::new()))
            .await
            .expect("start_turn");
        let p1 = harness.next_outbound().await;
        tokio::task::yield_now().await;
        let turn_id = harness.current_provider_turn_id();

        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": harness.session_id,
                    "update": {
                        "sessionUpdate": "agent_thought_chunk",
                        "content": {"type": "text", "text": "thinking"}
                    }
                }
            }))
            .await;
        tokio::task::yield_now().await;

        let s_session = harness.session.clone();
        let s_input = harness.steer_input(&turn_id, "s1", "hello", Vec::new());
        let s_task = tokio::spawn(async move { s_session.steer_turn(s_input).await });
        let p2 = harness.next_outbound().await;

        // First chunk `"say "` diverges from steer `"hello"` -> `EchoAccumulator::Rejected`.
        let mut chunk1 = json!({
            "sessionUpdate": "user_message_chunk",
            "content": {"type": "text", "text": "say "}
        });
        let mut chunk2 = json!({
            "sessionUpdate": "user_message_chunk",
            "content": {"type": "text", "text": "hello"}
        });
        if with_message_id {
            chunk1["messageId"] = json!("u-1");
            chunk2["messageId"] = json!("u-1");
        }
        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {"sessionId": harness.session_id, "update": chunk1}
            }))
            .await;
        // Interleaved sideband metadata updates must NOT reset the rejected accumulator.
        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": harness.session_id,
                    "update": {"sessionUpdate": "usage_update", "used": 42, "size": 1000}
                }
            }))
            .await;
        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": harness.session_id,
                    "update": {"sessionUpdate": "session_info_update", "title": "Say hello"}
                }
            }))
            .await;
        // Second chunk `"hello"` of the same user message must stay rejected.
        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {"sessionId": harness.session_id, "update": chunk2}
            }))
            .await;
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        assert!(
            !s_task.is_finished(),
            "sideband metadata update must not let trailing chunk falsely accept steer (with_message_id={with_message_id})"
        );

        // Steer refusal still declines cleanly and p1 finishes normally.
        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "id": p2["id"],
                "result": {"stopReason": "refusal"}
            }))
            .await;
        assert!(s_task.await.unwrap().is_err());

        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "id": p1["id"],
                "result": {"stopReason": "end_turn"}
            }))
            .await;
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        assert!(!harness.session.has_turn().await);
    }
}

#[tokio::test(start_paused = true)]
async fn grok_interjections_do_not_serialize_behind_slow_in_flight_interjection() {
    use conn_provider_support::lines::Line;
    use conn_provider_support::process::ProcEvent;

    let (stdin_tx, mut stdin_rx) = mpsc::channel::<String>(64);
    let (events_tx, events_rx) = mpsc::channel::<ProcEvent>(64);
    let (outbound_tx, mut outbound_rx) = mpsc::channel::<Value>(64);
    let agent_inbound = events_tx.clone();
    let sid = "grok-steer-session".to_owned();
    let sid_task = sid.clone();

    tokio::spawn(async move {
        let mut initialized = false;
        let mut created = false;
        while let Some(raw) = stdin_rx.recv().await {
            let Ok(frame) = serde_json::from_str::<Value>(&raw) else {
                continue;
            };
            if !initialized && frame["method"] == "initialize" {
                initialized = true;
                let reply = json!({
                    "jsonrpc": "2.0",
                    "id": frame["id"],
                    "result": {
                        "protocolVersion": 1,
                        "agentInfo": {"name": "grok", "version": "1.0.0"},
                        "agentCapabilities": {}
                    }
                });
                let _ = events_tx
                    .send(ProcEvent::Line(Line::Text(reply.to_string())))
                    .await;
                continue;
            }
            if !created && frame["method"] == "session/new" {
                created = true;
                let reply = json!({
                    "jsonrpc": "2.0",
                    "id": frame["id"],
                    "result": {
                        "sessionId": sid_task,
                        "modes": {"currentModeId": "default", "availableModes": [{"id": "default", "name": "Default"}]}
                    }
                });
                let _ = events_tx
                    .send(ProcEvent::Line(Line::Text(reply.to_string())))
                    .await;
                continue;
            }
            if frame["method"] == "session/set_model" {
                let reply = json!({"jsonrpc": "2.0", "id": frame["id"], "result": {}});
                let _ = events_tx
                    .send(ProcEvent::Line(Line::Text(reply.to_string())))
                    .await;
                continue;
            }
            let _ = outbound_tx.send(frame).await;
        }
    });

    let spawned = Arc::new(Mutex::new(Some((stdin_tx, events_rx))));
    let spawner: session::Spawner = Arc::new(move || {
        let (writer, events) = crate::lock(&spawned).take().expect("mock grok spawns once");
        Ok(session::Spawned {
            profile_mcp_log: None,
            writer: writer.into(),
            events,
            stop: Box::new(|_| Box::pin(async {})),
        })
    });
    let config = Config {
        flush_interval: None,
        finalize_debounce: session::FINALIZE_DEBOUNCE,
        #[cfg(feature = "fixture-replay")]
        deferred_finalize_gate: None,
        flavor: &crate::flavor::GROK,
        instance_id: "grok".into(),
        provider_session_id: "s-grok".into(),
        cwd: "/workspace".into(),
        policy: json!({"runtimeMode": "full-access", "interactionMode": "default"}),
        runtime_mode: "full-access".into(),
        effort: None,
        model: "grok-4".into(),
        mcp_servers: Vec::new(),
        client_version: "0.0.0".into(),
        self_command: "/conn-server".into(),
        attachments_dir: None,
        auth_method: None,
        profile: None,
        app_data: None,
        skill_cli: None,
        default_model: None,
        observer: None,
        tool_results: None,
    };
    let (tx, mut rx) = mpsc::channel::<ProviderEvent>(session::EVENT_CAPACITY);
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    tokio::spawn(async move {
        while let Some(event) = rx.recv().await {
            crate::lock(&sink).push(serde_json::to_value(&event).unwrap());
        }
    });
    let (session, _) = AcpSession::open(config, spawner, Box::new(FixedEnv::default()), tx)
        .await
        .expect("open mock grok session");
    let session = Arc::new(session);
    let provider_thread = session
        .ensure_thread(EnsureThreadInput {
            thread_id: "thread-g".into(),
            title: None,
            model_selection: from_json(json!({
                "provider": "grok",
                "model": "grok-4",
                "instanceId": "grok"
            }))
            .unwrap(),
            runtime_policy: from_json(json!({
                "runtimeMode": "full-access",
                "interactionMode": "default"
            }))
            .unwrap(),
            existing_provider_thread: None,
        })
        .await
        .expect("ensure_thread");

    let fixture = read_golden("grok", "simple");
    let mut raw = fixture["calls"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["method"] == "startTurn")
        .unwrap()["input"]
        .clone();
    raw["providerThread"] = conn_contract::to_json(&provider_thread);
    raw["modelSelection"] = json!({"provider": "grok", "model": "grok-4", "instanceId": "grok"});
    session
        .start_turn(crate::testing::turn_input(&raw))
        .await
        .expect("start_turn");
    let _p1 = outbound_rx.recv().await.expect("initial grok prompt");
    wait_for_condition("initial grok providerTurn id", || {
        crate::lock(&events)
            .iter()
            .any(|e| e["providerTurn"]["id"].as_str().is_some())
    })
    .await;
    let turn_id = crate::lock(&events)
        .iter()
        .find_map(|e| e["providerTurn"]["id"].as_str().map(str::to_owned))
        .expect("providerTurn id");

    let make_steer = |msg_id: &str, text: &str| conn_provider::SteerInput {
        thread_id: "thread-g".into(),
        run_id: "run-g".into(),
        provider_thread: provider_thread.clone(),
        provider_turn_id: turn_id.as_str().into(),
        message: conn_provider::TurnMessage {
            created_by: conn_contract::OrchestrationV2Actor::User,
            creation_source: conn_contract::OrchestrationV2CreationSource::Web,
            scheduled_task_id: None,
            sender_thread_id: None,
            message_id: msg_id.into(),
            text: text.to_owned(),
            attachments: Vec::new(),
        },
        model_selection: None,
        app_context: Vec::new(),
    };

    // Launch two Grok interjections concurrently; the second MUST NOT block on the first.
    let s1 = {
        let session = session.clone();
        let input = make_steer("g1", "first interject");
        tokio::spawn(async move { session.steer_turn(input).await })
    };
    let i1 = tokio::time::timeout(Duration::from_secs(2), outbound_rx.recv())
        .await
        .expect("first _x.ai/interject")
        .unwrap();
    assert_eq!(i1["method"], "_x.ai/interject");

    let s2 = {
        let session = session.clone();
        let input = make_steer("g2", "second interject");
        tokio::spawn(async move { session.steer_turn(input).await })
    };
    let i2 = tokio::time::timeout(Duration::from_secs(2), outbound_rx.recv())
        .await
        .expect("second _x.ai/interject must not wait on first")
        .unwrap();
    assert_eq!(i2["method"], "_x.ai/interject");

    // Reply out of order: second finishes while first is still slow.
    for req in [i2, i1] {
        let reply =
            json!({"jsonrpc": "2.0", "id": req["id"], "result": {"result": {"status": "queued"}}});
        agent_inbound
            .send(ProcEvent::Line(Line::Text(reply.to_string())))
            .await
            .unwrap();
    }
    assert!(s2.await.unwrap().is_ok());
    assert!(s1.await.unwrap().is_ok());
}

#[tokio::test(start_paused = true)]
async fn antigravity_permission_admission_keeps_busy_retry_payload() {
    for steer_during_backoff in [true, false] {
        let mut harness = MockAgyHarness::open("1.5.20").await;
        harness
            .session
            .start_turn(harness.turn_input("initial work", Vec::new()))
            .await
            .expect("start turn");
        let initial = harness.next_outbound().await;
        // Permission admission alone does not prove that this prompt executed.
        harness
            .emit(json!({
                "jsonrpc": "2.0", "id": "permission", "method": "session/request_permission",
                "params": {
                    "sessionId": harness.session_id,
                    "toolCall": {"toolCallId": "read-file", "kind": "read"},
                    "options": [{"optionId": "allow", "name": "Allow", "kind": "allow_once"}]
                }
            }))
            .await;
        let permission = harness.next_outbound().await;
        assert_eq!(permission["id"], "permission");
        assert_eq!(permission["result"]["outcome"]["optionId"], "allow");
        harness
            .emit(json!({
                "jsonrpc": "2.0", "id": initial["id"],
                "error": {"code": -32603, "message": "Agent is already processing another prompt"}
            }))
            .await;
        harness.drain().await;
        assert!(
            harness.session.has_turn().await,
            "busy prompt must remain retryable after permission admission"
        );
        tokio::time::advance(Duration::from_millis(100)).await;
        if steer_during_backoff {
            let input = harness.steer_input(
                &harness.current_provider_turn_id(),
                "early",
                "steer during backoff",
                Vec::new(),
            );
            let before = tokio::time::Instant::now();
            let error =
                tokio::time::timeout(Duration::from_millis(10), harness.session.steer_turn(input))
                    .await
                    .expect("steer during backoff must decline immediately")
                    .expect_err("busy retry must keep steer queued");
            assert_eq!(
                tokio::time::Instant::now(),
                before,
                "steer during backoff must decline immediately without waiting"
            );
            assert!(error.to_string().contains("awaiting delivery"), "{error}");
            assert!(
                harness.outbound.try_recv().is_err(),
                "steer must not reach the peer during backoff"
            );
        }
        tokio::time::advance(Duration::from_secs(1)).await;
        let retry = harness.next_outbound().await;
        assert_eq!(retry["method"], "session/prompt");
        assert_ne!(retry["id"], initial["id"]);
        assert_eq!(
            retry["params"], initial["params"],
            "retry must preserve the entire prompt"
        );
        let accepted_steer = if steer_during_backoff {
            None
        } else {
            let session = harness.session.clone();
            let input = harness.steer_input(
                &harness.current_provider_turn_id(),
                "after-retry",
                "steer after retry",
                Vec::new(),
            );
            let steer = tokio::spawn(async move { session.steer_turn(input).await });
            tokio::task::yield_now().await;
            tokio::task::yield_now().await;
            assert!(!steer.is_finished(), "retry must await fresh admission");
            assert!(
                harness.outbound.try_recv().is_err(),
                "steer must wait for the retry echo"
            );
            harness.emit_user_echo("initial work").await;
            let request = harness.next_outbound().await;
            assert_eq!(request["method"], "session/prompt");
            harness.emit_user_echo("steer after retry").await;
            steer
                .await
                .expect("steer task")
                .expect("retry echo admits steer");
            Some(request)
        };
        for request in [Some(retry), accepted_steer].into_iter().flatten() {
            harness
                .emit(json!({
                    "jsonrpc": "2.0", "id": request["id"], "result": {"stopReason": "end_turn"}
                }))
                .await;
        }
        harness.drain().await;
        tokio::task::yield_now().await;
        assert!(!harness.session.has_turn().await);
        let terminals = harness.terminals();
        assert_eq!(terminals.len(), 1);
        assert_eq!(terminals[0]["status"], "completed");
    }
}

#[tokio::test(start_paused = true)]
async fn antigravity_grace_expiry_delivers_terminal_even_when_event_channel_is_full() {
    use conn_provider_support::lines::Line;
    use conn_provider_support::process::ProcEvent;

    let (stdin_tx, mut stdin_rx) = mpsc::channel::<String>(64);
    let (events_tx, events_rx) = mpsc::channel::<ProcEvent>(64);
    let (outbound_tx, mut outbound_rx) = mpsc::channel::<Value>(64);
    let agent_inbound = events_tx.clone();
    let session_id = "agy-full-chan-session".to_owned();
    let sid_for_task = session_id.clone();

    tokio::spawn(async move {
        let mut initialized = false;
        let mut created = false;
        while let Some(raw) = stdin_rx.recv().await {
            let Ok(frame) = serde_json::from_str::<Value>(&raw) else {
                continue;
            };
            if !initialized && frame["method"] == "initialize" {
                initialized = true;
                let reply = json!({
                    "jsonrpc": "2.0",
                    "id": frame["id"],
                    "result": {
                        "protocolVersion": 1,
                        "agentInfo": {"name": "Antigravity ACP Server", "version": "1.5.20"},
                        "agentCapabilities": {"loadSession": true, "promptCapabilities": {"image": true}}
                    }
                });
                let _ = events_tx
                    .send(ProcEvent::Line(Line::Text(reply.to_string())))
                    .await;
                continue;
            }
            if frame["method"] == "authenticate" {
                let reply = json!({"jsonrpc": "2.0", "id": frame["id"], "result": {}});
                let _ = events_tx
                    .send(ProcEvent::Line(Line::Text(reply.to_string())))
                    .await;
                continue;
            }
            if !created && frame["method"] == "session/new" {
                created = true;
                let reply = json!({
                    "jsonrpc": "2.0",
                    "id": frame["id"],
                    "result": {
                        "sessionId": sid_for_task,
                        "modes": {"currentModeId": "default", "availableModes": [{"id": "default", "name": "Default"}]},
                        "configOptions": [{
                            "id": "model", "name": "Model", "category": "model", "type": "select",
                            "currentValue": "gemini-4-neon",
                            "options": [{"value": "gemini-4-neon", "name": "Gemini 4 Neon"}]
                        }]
                    }
                });
                let _ = events_tx
                    .send(ProcEvent::Line(Line::Text(reply.to_string())))
                    .await;
                continue;
            }
            let _ = outbound_tx.send(frame).await;
        }
    });

    let spawned = Arc::new(Mutex::new(Some((stdin_tx, events_rx))));
    let spawner: session::Spawner = Arc::new(move || {
        let (writer, events) = crate::lock(&spawned).take().expect("spawns once");
        Ok(session::Spawned {
            profile_mcp_log: None,
            writer: writer.into(),
            events,
            stop: Box::new(|_| Box::pin(async {})),
        })
    });
    let config = Config {
        flush_interval: None,
        finalize_debounce: session::FINALIZE_DEBOUNCE,
        #[cfg(feature = "fixture-replay")]
        deferred_finalize_gate: None,
        flavor: &crate::antigravity::ANTIGRAVITY,
        instance_id: "antigravity".into(),
        provider_session_id: "s-full".into(),
        cwd: "/workspace".into(),
        policy: json!({"runtimeMode": "full-access", "interactionMode": "default"}),
        runtime_mode: "full-access".into(),
        effort: None,
        model: "gemini-4-neon".into(),
        mcp_servers: Vec::new(),
        client_version: "0.0.0".into(),
        self_command: "/conn-server".into(),
        attachments_dir: None,
        auth_method: None,
        profile: None,
        app_data: None,
        skill_cli: None,
        default_model: None,
        observer: None,
        tool_results: None,
    };
    // Tiny 1-slot bounded event channel that we control manually so `events.send().await` blocks!
    let (tx, mut rx) = mpsc::channel::<ProviderEvent>(1);
    let tx_probe = tx.clone();
    let (session, _) = AcpSession::open(config, spawner, Box::new(FixedEnv::default()), tx)
        .await
        .expect("open session");
    let session = Arc::new(session);
    let provider_thread = session
        .ensure_thread(EnsureThreadInput {
            thread_id: "thread-full".into(),
            title: None,
            model_selection: from_json(json!({
                "provider": "antigravity",
                "model": "gemini-4-neon",
                "instanceId": "antigravity"
            }))
            .unwrap(),
            runtime_policy: from_json(json!({
                "runtimeMode": "full-access",
                "interactionMode": "default"
            }))
            .unwrap(),
            existing_provider_thread: None,
        })
        .await
        .expect("ensure_thread");

    let fixture = antigravity_turn_with_thinking_level();
    let mut raw = fixture["calls"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["method"] == "startTurn")
        .unwrap()["input"]
        .clone();
    raw["providerThread"] = conn_contract::to_json(&provider_thread);
    raw["message"]["text"] = json!("initial");
    raw["message"]["attachments"] = json!([]);
    raw["modelSelection"] =
        json!({"provider": "antigravity", "model": "gemini-4-neon", "instanceId": "antigravity"});

    let start_session = session.clone();
    let start_task = tokio::spawn(async move {
        start_session
            .start_turn(crate::testing::turn_input(&raw))
            .await
    });
    let mut turn_id = None;
    let mut initial_events = Vec::new();
    while !start_task.is_finished() {
        tokio::select! {
            Some(ev) = rx.recv() => {
                let v = serde_json::to_value(&ev).unwrap();
                if turn_id.is_none() {
                    turn_id = v["providerTurn"]["id"].as_str().map(str::to_owned);
                }
                initial_events.push(v);
            }
            () = tokio::task::yield_now() => {}
        }
    }
    start_task.await.unwrap().expect("start_turn");
    while let Ok(ev) = rx.try_recv() {
        let v = serde_json::to_value(&ev).unwrap();
        if turn_id.is_none() {
            turn_id = v["providerTurn"]["id"].as_str().map(str::to_owned);
        }
        initial_events.push(v);
    }
    let _p1 = outbound_rx.recv().await.expect("p1");
    let turn_id = turn_id.expect("turn_id");

    // Admit p1 and drain its events so channel is empty.
    agent_inbound
        .send(ProcEvent::Line(Line::Text(
            json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": session_id,
                    "update": {
                        "sessionUpdate": "agent_thought_chunk",
                        "content": {"type": "text", "text": "thinking"}
                    }
                }
            })
            .to_string(),
        )))
        .await
        .unwrap();
    drain_session_inbound_with_rx(&agent_inbound, &session, &mut rx).await;

    let s_session = session.clone();
    let s_input = conn_provider::SteerInput {
        thread_id: "thread-full".into(),
        run_id: "run-1".into(),
        provider_thread: provider_thread.clone(),
        provider_turn_id: turn_id.into(),
        message: conn_provider::TurnMessage {
            created_by: conn_contract::OrchestrationV2Actor::User,
            creation_source: conn_contract::OrchestrationV2CreationSource::Web,
            scheduled_task_id: None,
            sender_thread_id: None,
            message_id: "s1".into(),
            text: "steer".into(),
            attachments: Vec::new(),
        },
        model_selection: None,
        app_context: Vec::new(),
    };
    let s_task = tokio::spawn(async move { s_session.steer_turn(s_input).await });
    let p2 = outbound_rx.recv().await.expect("p2");

    // Steer completes while p1 is still outstanding -> enters 2s grace hold.
    agent_inbound
        .send(ProcEvent::Line(Line::Text(
            json!({
                "jsonrpc": "2.0",
                "id": p2["id"],
                "result": {
                    "stopReason": "end_turn",
                    "usage": {"inputTokens": 40, "outputTokens": 10}
                }
            })
            .to_string(),
        )))
        .await
        .unwrap();
    assert!(s_task.await.unwrap().is_ok());
    drain_session_inbound_with_rx(&agent_inbound, &session, &mut rx).await;

    // Fill the 1-slot bounded event channel completely before the grace timer fires!
    agent_inbound
        .send(ProcEvent::Line(Line::Text(
            json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": session_id,
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "content": {"type": "text", "text": "filling channel"}
                    }
                }
            })
            .to_string(),
        )))
        .await
        .unwrap();
    wait_for_condition("1-slot event channel to fill before grace expiry", || {
        tx_probe.capacity() == 0
    })
    .await;

    // Advance past the 2s grace timer while channel is FULL; the timer task yields on
    // `events.send().await` and MUST NOT self-abort!
    tokio::time::advance(Duration::from_secs(2) + Duration::from_millis(50)).await;
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }

    // Now drain the channel and confirm `turn.terminal` is delivered cleanly.
    let mut drained = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_millis(50), rx.recv()).await {
            Ok(Some(ev)) => {
                let v = serde_json::to_value(&ev).unwrap();
                let is_terminal = v["type"] == "turn.terminal";
                drained.push(v);
                if is_terminal {
                    break;
                }
            }
            _ => break,
        }
    }
    let terminal = drained
        .iter()
        .find(|e| e["type"] == "turn.terminal")
        .expect("turn.terminal must be delivered even after backpressure during grace expiry");
    assert_eq!(terminal["status"], "completed");
}

#[tokio::test(start_paused = true)]
async fn antigravity_stray_updates_during_busy_retry_backoff_do_not_drop_retry() {
    let mut harness = MockAgyHarness::open("1.5.20").await;
    harness
        .session
        .start_turn(harness.turn_input("initial work", Vec::new()))
        .await
        .expect("start_turn");
    let p1 = harness.next_outbound().await;

    // Peer rejects p1 as busy -> arms 1s retry backoff (`retrying == true`).
    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "id": p1["id"],
            "error": {"code": -32603, "message": "Agent is already processing another prompt"}
        }))
        .await;
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;

    // Stray root assistant chunk AND compaction_update during 1s backoff must NOT clear `retry_prompt`.
    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": harness.session_id,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": "stray chunk from prior turn"}
                }
            }
        }))
        .await;
    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": harness.session_id,
                "update": {
                    "sessionUpdate": "compaction_update",
                    "compactionId": "cmp-stray",
                    "status": "completed"
                }
            }
        }))
        .await;
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;

    // Advance past 1s backoff: retry MUST still fire and complete cleanly.
    tokio::time::advance(Duration::from_secs(1) + Duration::from_millis(50)).await;
    let p1_retry = harness.next_outbound().await;
    assert_eq!(p1_retry["method"], "session/prompt");
    assert_ne!(p1_retry["id"], p1["id"]);

    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "id": p1_retry["id"],
            "result": {"stopReason": "end_turn"}
        }))
        .await;
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;

    assert!(!harness.session.has_turn().await);
    let terminals = harness.terminals();
    assert_eq!(terminals.len(), 1, "{terminals:?}");
    assert_eq!(terminals[0]["status"], "completed");
    let emitted = crate::lock(&harness.events).clone();
    assert!(
        !emitted
            .iter()
            .any(|e| e.to_string().contains("stray chunk from prior turn")),
        "draining prior-turn chunk during busy-retry backoff must not appear in retried turn events: {emitted:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn antigravity_interrupt_during_grace_sends_session_cancel_before_flushing() {
    let mut harness = MockAgyHarness::open("1.5.20").await;
    harness
        .session
        .start_turn(harness.turn_input("initial", Vec::new()))
        .await
        .expect("start_turn");
    let _p1 = harness.next_outbound().await;
    tokio::task::yield_now().await;
    let turn_id = harness.current_provider_turn_id();

    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": harness.session_id,
                "update": {
                    "sessionUpdate": "agent_thought_chunk",
                    "content": {"type": "text", "text": "thinking"}
                }
            }
        }))
        .await;
    tokio::task::yield_now().await;

    let s_session = harness.session.clone();
    let s_input = harness.steer_input(&turn_id, "s1", "steer", Vec::new());
    let s_task = tokio::spawn(async move { s_session.steer_turn(s_input).await });
    let p2 = harness.next_outbound().await;

    // Steer completes before p1 -> enters 2s grace hold.
    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "id": p2["id"],
            "result": {"stopReason": "end_turn"}
        }))
        .await;
    assert!(s_task.await.unwrap().is_ok());
    tokio::task::yield_now().await;
    assert!(harness.session.has_turn().await);
    assert!(harness.terminals().is_empty());

    // A tool_call arrives during the 2s grace hold.
    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": harness.session_id,
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "tc-grace",
                    "title": "running during grace",
                    "kind": "execute",
                    "status": "in_progress",
                    "rawInput": {"CommandLine": "sleep 60", "WaitMsBeforeAsync": 5000}
                }
            }
        }))
        .await;
    tokio::task::yield_now().await;

    // Stop during grace MUST send `session/cancel` on the wire before flushing as `interrupted`.
    let int_session = harness.session.clone();
    let int_thread = harness.provider_thread.clone();
    let int_task = tokio::spawn(async move {
        int_session
            .interrupt_turn(conn_provider::InterruptInput {
                provider_thread: int_thread,
                provider_turn_id: turn_id.into(),
            })
            .await
    });
    let cancel = harness.next_outbound().await;
    assert_eq!(cancel["method"], "session/cancel");
    int_task
        .await
        .unwrap()
        .expect("interrupt_turn during grace");
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;

    assert!(!harness.session.has_turn().await);
    let terminals = harness.terminals();
    assert_eq!(terminals.len(), 1, "{terminals:?}");
    assert_eq!(terminals[0]["status"], "interrupted");
}

#[tokio::test(start_paused = true)]
async fn antigravity_eof_and_close_during_grace_flush_held_end_turn_outcome() {
    // Subcase A: transport EOF during grace flushes held `completed` (`partial` usage), not `failed`.
    {
        let mut harness = MockAgyHarness::open("1.5.20").await;
        harness
            .session
            .start_turn(harness.turn_input("initial", Vec::new()))
            .await
            .expect("start_turn");
        let _p1 = harness.next_outbound().await;
        tokio::task::yield_now().await;
        let turn_id = harness.current_provider_turn_id();

        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": harness.session_id,
                    "update": {
                        "sessionUpdate": "agent_thought_chunk",
                        "content": {"type": "text", "text": "thinking"}
                    }
                }
            }))
            .await;
        tokio::task::yield_now().await;

        let s_session = harness.session.clone();
        let s_input = harness.steer_input(&turn_id, "s1", "steer", Vec::new());
        let s_task = tokio::spawn(async move { s_session.steer_turn(s_input).await });
        let p2 = harness.next_outbound().await;

        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "id": p2["id"],
                "result": {
                    "stopReason": "end_turn",
                    "usage": {"inputTokens": 40, "outputTokens": 10}
                }
            }))
            .await;
        assert!(s_task.await.unwrap().is_ok());
        tokio::task::yield_now().await;
        assert!(harness.terminals().is_empty());

        // Simulate transport EOF / agent exit during grace.
        harness
            .inbound
            .send(conn_provider_support::process::ProcEvent::Exited(
                conn_provider_support::process::ExitInfo {
                    code: Some(0),
                    signal: None,
                    stderr_tail: String::new(),
                },
            ))
            .await
            .unwrap();
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;

        assert!(!harness.session.has_turn().await);
        let terminals = harness.terminals();
        assert_eq!(terminals.len(), 1, "{terminals:?}");
        assert_eq!(terminals[0]["status"], "completed");
        let usage = crate::lock(&harness.events)
            .iter()
            .rfind(|e| {
                e["type"] == "provider_turn.updated" && e["providerTurn"]["status"] == "completed"
            })
            .and_then(|e| e["providerTurn"].get("turnTokenUsage"))
            .cloned()
            .expect("expected completed usage on EOF during grace");
        assert_eq!(usage["inputTokens"], 40);
        assert_eq!(usage["outputTokens"], 10);
        assert_eq!(usage["usageStatus"], "partial");
    }

    // Subcase B: explicit `close()` during grace flushes held `completed` outcome before closing.
    {
        let mut harness = MockAgyHarness::open("1.5.20").await;
        harness
            .session
            .start_turn(harness.turn_input("initial", Vec::new()))
            .await
            .expect("start_turn");
        let _p1 = harness.next_outbound().await;
        tokio::task::yield_now().await;
        let turn_id = harness.current_provider_turn_id();

        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": harness.session_id,
                    "update": {
                        "sessionUpdate": "agent_thought_chunk",
                        "content": {"type": "text", "text": "thinking"}
                    }
                }
            }))
            .await;
        tokio::task::yield_now().await;

        let s_session = harness.session.clone();
        let s_input = harness.steer_input(&turn_id, "s1", "steer", Vec::new());
        let s_task = tokio::spawn(async move { s_session.steer_turn(s_input).await });
        let p2 = harness.next_outbound().await;

        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "id": p2["id"],
                "result": {
                    "stopReason": "end_turn",
                    "usage": {"inputTokens": 40, "outputTokens": 10}
                }
            }))
            .await;
        assert!(s_task.await.unwrap().is_ok());
        tokio::task::yield_now().await;
        assert!(harness.terminals().is_empty());

        harness.session.close().await;
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;

        let terminals = harness.terminals();
        assert_eq!(terminals.len(), 1, "{terminals:?}");
        assert_eq!(terminals[0]["status"], "completed");
        let usage = crate::lock(&harness.events)
            .iter()
            .rfind(|e| {
                e["type"] == "provider_turn.updated" && e["providerTurn"]["status"] == "completed"
            })
            .and_then(|e| e["providerTurn"].get("turnTokenUsage"))
            .cloned()
            .expect("expected completed usage on close during grace");
        assert_eq!(usage["inputTokens"], 40);
        assert_eq!(usage["outputTokens"], 10);
        assert_eq!(usage["usageStatus"], "partial");
    }
}

#[tokio::test(start_paused = true)]
async fn antigravity_settled_superseded_replies_never_affect_another_steered_turn() {
    for first_outcome in ["cancelled", "interrupted", "end_turn"] {
        for reply_while_idle in [true, false] {
            let mut harness = MockAgyHarness::open("1.5.20").await;
            let context = conn_provider::AppContextEntry {
                key: "a".into(),
                text: "val-a".into(),
            };
            harness
                .session
                .start_turn(harness.turn_input("turn one", vec![context.clone()]))
                .await
                .expect("start turn one");
            let p1 = harness.next_outbound().await;
            harness.emit_user_echo("turn one").await;
            harness.drain().await;
            let first_id = harness.current_provider_turn_id();
            let session = harness.session.clone();
            let input = harness.steer_input(&first_id, "s1", "steer one", Vec::new());
            let steer = tokio::spawn(async move { session.steer_turn(input).await });
            let p2 = harness.next_outbound().await;
            harness.emit_user_echo("steer one").await;
            steer.await.expect("steer task").expect("accept steer one");

            let interrupt = if first_outcome == "interrupted" {
                let session = harness.session.clone();
                let input = conn_provider::InterruptInput {
                    provider_thread: harness.provider_thread.clone(),
                    provider_turn_id: first_id.clone().into(),
                };
                let task = tokio::spawn(async move { session.interrupt_turn(input).await });
                assert_eq!(harness.next_outbound().await["method"], "session/cancel");
                Some(task)
            } else {
                None
            };
            harness.emit(json!({
                "jsonrpc": "2.0", "id": p2["id"],
                "result": {
                    "stopReason": if first_outcome == "end_turn" { "end_turn" } else { "cancelled" },
                    "usage": {"inputTokens": 40, "outputTokens": 10}
                }
            })).await;
            harness.drain().await;
            if first_outcome == "end_turn" {
                // Successful turns wait briefly for superseded usage before settling partial.
                tokio::time::advance(Duration::from_secs(2)).await;
                harness.drain().await;
            }
            if let Some(task) = interrupt {
                task.await
                    .expect("interrupt task")
                    .expect("confirmed interrupt");
            }
            tokio::task::yield_now().await;
            assert!(!harness.session.has_turn().await, "{first_outcome}");
            let first_updates: Vec<Value> = crate::lock(&harness.events)
                .iter()
                .filter(|e| {
                    e["type"] == "provider_turn.updated" && e["providerTurn"]["id"] == first_id
                })
                .cloned()
                .collect();
            let first = &first_updates.last().expect("settled turn one")["providerTurn"];
            assert_eq!(
                first["status"],
                if first_outcome == "end_turn" {
                    "completed"
                } else {
                    first_outcome
                }
            );
            assert_eq!(first["turnTokenUsage"]["inputTokens"], 40);
            assert_eq!(first["turnTokenUsage"]["outputTokens"], 10);
            assert_eq!(first["turnTokenUsage"]["usageStatus"], "partial");
            let late_reply = json!({
                "jsonrpc": "2.0", "id": p1["id"],
                "result": {"stopReason": "end_turn", "usage": {"inputTokens": 999, "outputTokens": 888}}
            });
            if reply_while_idle {
                harness.emit(late_reply.clone()).await;
                harness.drain().await;
                assert!(!harness.session.has_turn().await);
            }

            harness
                .session
                .start_turn(harness.turn_input_with_ordinal(2, "turn two", Vec::new()))
                .await
                .expect("start turn two");
            let p3 = harness.next_outbound().await;
            harness.emit_user_echo("turn two").await;
            harness.drain().await;
            tokio::task::yield_now().await;
            let second_id = crate::lock(&harness.events)
                .iter()
                .rev()
                .find_map(|e| e["providerTurn"]["id"].as_str().map(str::to_owned))
                .expect("turn two id");
            assert_ne!(second_id, first_id);
            let session = harness.session.clone();
            let mut input = harness.steer_input(&second_id, "s2", "steer two", Vec::new());
            input.run_id = "run-2".into();
            let steer = tokio::spawn(async move { session.steer_turn(input).await });
            let p4 = harness.next_outbound().await;
            harness.emit_user_echo("steer two").await;
            steer.await.expect("steer task").expect("accept steer two");
            if !reply_while_idle {
                // Both turns now have outstanding superseded requests. The old reply must not
                // charge turn two or change turn one's already published partial usage.
                harness.emit(late_reply).await;
                harness.drain().await;
                assert!(harness.session.has_turn().await);
            }
            harness.emit(json!({
                "jsonrpc": "2.0", "id": p4["id"],
                "result": {"stopReason": "end_turn", "usage": {"inputTokens": 15, "outputTokens": 5}}
            })).await;
            harness.drain().await;
            assert!(
                harness.session.has_turn().await,
                "turn two must wait for its own superseded request"
            );
            harness.emit(json!({
                "jsonrpc": "2.0", "id": p3["id"],
                "result": {"stopReason": "end_turn", "usage": {"inputTokens": 20, "outputTokens": 8}}
            })).await;
            harness.drain().await;
            tokio::task::yield_now().await;
            assert!(!harness.session.has_turn().await);
            let events = crate::lock(&harness.events).clone();
            let first_after: Vec<Value> = events
                .iter()
                .filter(|e| {
                    e["type"] == "provider_turn.updated" && e["providerTurn"]["id"] == first_id
                })
                .cloned()
                .collect();
            assert_eq!(
                first_after, first_updates,
                "settled usage must not change after turn two settles"
            );
            let second = events
                .iter()
                .rfind(|e| {
                    e["type"] == "provider_turn.updated" && e["providerTurn"]["id"] == second_id
                })
                .expect("settled turn two");
            assert_eq!(second["providerTurn"]["status"], "completed");
            let usage = &second["providerTurn"]["turnTokenUsage"];
            assert_eq!(usage["inputTokens"], 35);
            assert_eq!(usage["outputTokens"], 13);
            assert_eq!(usage["usageStatus"], "complete");
            assert_eq!(harness.terminals().len(), 2);

            if first_outcome != "end_turn" {
                // A stale successful p1 reply must not commit cancelled context either.
                harness
                    .session
                    .start_turn(harness.turn_input_with_ordinal(3, "turn three", vec![context]))
                    .await
                    .expect("start turn three");
                let p5 = harness.next_outbound().await;
                assert!(
                    p5["params"]["prompt"]
                        .as_array()
                        .expect("prompt blocks")
                        .iter()
                        .any(|b| b["text"]
                            .as_str()
                            .is_some_and(|s| s.contains("<external_a>val-a</external_a>")))
                );
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn antigravity_steer_success_does_not_commit_unreplied_superseded_delivery() {
    for original_errors in [true, false] {
        let mut harness = MockAgyHarness::open("1.5.20").await;
        let ctx_x = conn_provider::AppContextEntry {
            key: "x".into(),
            text: "val-x".into(),
        };
        let ctx_y = conn_provider::AppContextEntry {
            key: "y".into(),
            text: "val-y".into(),
        };
        harness
            .session
            .start_turn(harness.turn_input("initial with x", vec![ctx_x.clone()]))
            .await
            .expect("start_turn 1");
        let p1 = harness.next_outbound().await;
        tokio::task::yield_now().await;
        let turn_id = harness.current_provider_turn_id();

        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": harness.session_id,
                    "update": {
                        "sessionUpdate": "agent_thought_chunk",
                        "content": {"type": "text", "text": "thinking"}
                    }
                }
            }))
            .await;
        tokio::task::yield_now().await;

        let s_session = harness.session.clone();
        let s_input = harness.steer_input(&turn_id, "s1", "steer with y", vec![ctx_y.clone()]);
        let s_task = tokio::spawn(async move { s_session.steer_turn(s_input).await });
        let p2 = harness.next_outbound().await;

        // Steer succeeds first -> must commit `y`, NOT `x`.
        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "id": p2["id"],
                "result": {"stopReason": "end_turn"}
            }))
            .await;
        assert!(s_task.await.unwrap().is_ok());
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;

        if original_errors {
            harness
                .emit(json!({
                    "jsonrpc": "2.0",
                    "id": p1["id"],
                    "error": {"code": -32603, "message": "superseded prompt failed"}
                }))
                .await;
            tokio::task::yield_now().await;
            tokio::task::yield_now().await;
        } else {
            tokio::time::advance(Duration::from_secs(2) + Duration::from_millis(50)).await;
            tokio::task::yield_now().await;
            tokio::task::yield_now().await;
        }
        assert!(!harness.session.has_turn().await);

        // Turn 2 requesting `x` and `y`: `x` MUST still be sent, while committed `y` is omitted.
        harness
            .session
            .start_turn(harness.turn_input_with_ordinal(2, "turn two", vec![ctx_x, ctx_y]))
            .await
            .expect("start_turn 2");
        let t2 = harness.next_outbound().await;
        let t2_texts: Vec<&str> = t2["params"]["prompt"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|b| b["text"].as_str())
            .collect();
        assert!(
            t2_texts
                .iter()
                .any(|t| t.contains("<external_x>val-x</external_x>")),
            "uncommitted superseded context `x` must be resent (original_errors={original_errors}): {t2_texts:?}"
        );
        assert!(
            !t2_texts.iter().any(|t| t.contains("<external_y>")),
            "committed steer context `y` should not be resent: {t2_texts:?}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn grok_concurrent_interjections_dedup_against_in_flight_interjection() {
    use conn_provider_support::lines::Line;
    use conn_provider_support::process::ProcEvent;

    let (stdin_tx, mut stdin_rx) = mpsc::channel::<String>(64);
    let (events_tx, events_rx) = mpsc::channel::<ProcEvent>(64);
    let (outbound_tx, mut outbound_rx) = mpsc::channel::<Value>(64);
    let agent_inbound = events_tx.clone();
    let sid = "grok-dedup-sess".to_owned();
    tokio::spawn(async move {
        let mut init = false;
        let mut created = false;
        while let Some(raw) = stdin_rx.recv().await {
            let Ok(frame) = serde_json::from_str::<Value>(&raw) else {
                continue;
            };
            if !init && frame["method"] == "initialize" {
                init = true;
                let reply = json!({
                    "jsonrpc": "2.0",
                    "id": frame["id"],
                    "result": {
                        "protocolVersion": 1,
                        "agentInfo": {"name": "Grok", "version": "1.0.0"},
                        "agentCapabilities": {"loadSession": true}
                    }
                });
                let _ = events_tx
                    .send(ProcEvent::Line(Line::Text(reply.to_string())))
                    .await;
                continue;
            }
            if !created && frame["method"] == "session/new" {
                created = true;
                let reply = json!({
                    "jsonrpc": "2.0",
                    "id": frame["id"],
                    "result": {"sessionId": sid}
                });
                let _ = events_tx
                    .send(ProcEvent::Line(Line::Text(reply.to_string())))
                    .await;
                continue;
            }
            if frame["method"] == "session/set_model" {
                let reply = json!({"jsonrpc": "2.0", "id": frame["id"], "result": {}});
                let _ = events_tx
                    .send(ProcEvent::Line(Line::Text(reply.to_string())))
                    .await;
                continue;
            }
            let _ = outbound_tx.send(frame).await;
        }
    });

    let spawned = Arc::new(Mutex::new(Some((stdin_tx, events_rx))));
    let spawner: session::Spawner = Arc::new(move || {
        let (writer, events) = crate::lock(&spawned).take().expect("mock grok spawns once");
        Ok(session::Spawned {
            profile_mcp_log: None,
            writer: writer.into(),
            events,
            stop: Box::new(|_| Box::pin(async {})),
        })
    });
    let config = Config {
        flush_interval: None,
        finalize_debounce: session::FINALIZE_DEBOUNCE,
        #[cfg(feature = "fixture-replay")]
        deferred_finalize_gate: None,
        flavor: &crate::flavor::GROK,
        instance_id: "grok".into(),
        provider_session_id: "s-grok-dedup".into(),
        cwd: "/workspace".into(),
        policy: json!({"runtimeMode": "full-access", "interactionMode": "default"}),
        runtime_mode: "full-access".into(),
        effort: None,
        model: "grok-4".into(),
        mcp_servers: Vec::new(),
        client_version: "0.0.0".into(),
        self_command: "/conn-server".into(),
        attachments_dir: None,
        auth_method: None,
        profile: None,
        app_data: None,
        skill_cli: None,
        default_model: None,
        observer: None,
        tool_results: None,
    };
    let (tx, mut rx) = mpsc::channel::<ProviderEvent>(session::EVENT_CAPACITY);
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    tokio::spawn(async move {
        while let Some(event) = rx.recv().await {
            crate::lock(&sink).push(serde_json::to_value(&event).unwrap());
        }
    });
    let (session, _) = AcpSession::open(config, spawner, Box::new(FixedEnv::default()), tx)
        .await
        .expect("open mock grok session");
    let session = Arc::new(session);
    let provider_thread = session
        .ensure_thread(EnsureThreadInput {
            thread_id: "thread-gd".into(),
            title: None,
            model_selection: from_json(json!({
                "provider": "grok",
                "model": "grok-4",
                "instanceId": "grok"
            }))
            .unwrap(),
            runtime_policy: from_json(json!({
                "runtimeMode": "full-access",
                "interactionMode": "default"
            }))
            .unwrap(),
            existing_provider_thread: None,
        })
        .await
        .expect("ensure_thread");

    let fixture = read_golden("grok", "simple");
    let base_raw = fixture["calls"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["method"] == "startTurn")
        .unwrap()["input"]
        .clone();
    let make_turn = |ordinal: u32, text: &str, app_context: Vec<conn_provider::AppContextEntry>| {
        let mut raw = base_raw.clone();
        raw["runId"] = json!(format!("run-g-{ordinal}"));
        raw["runOrdinal"] = json!(ordinal);
        raw["attemptId"] = json!(format!("attempt-g-{ordinal}"));
        raw["providerTurnOrdinal"] = json!(ordinal);
        raw["providerThread"] = conn_contract::to_json(&provider_thread);
        raw["message"]["messageId"] = json!(format!("msg-g-{ordinal}"));
        raw["message"]["text"] = json!(text);
        raw["modelSelection"] =
            json!({"provider": "grok", "model": "grok-4", "instanceId": "grok"});
        let mut input = crate::testing::turn_input(&raw);
        input.app_context = app_context;
        input
    };
    let ctx_a = conn_provider::AppContextEntry {
        key: "k".into(),
        text: "A".into(),
    };
    let ctx_b = conn_provider::AppContextEntry {
        key: "k".into(),
        text: "B".into(),
    };

    // Turn 1 commits `k = A`.
    session
        .start_turn(make_turn(1, "turn one", vec![ctx_a.clone()]))
        .await
        .expect("start_turn 1");
    let p1 = outbound_rx.recv().await.expect("p1");
    let p1_prompt_id = p1["params"]["_meta"]["promptId"]
        .as_str()
        .unwrap()
        .to_owned();
    agent_inbound
        .send(ProcEvent::Line(Line::Text(
            json!({"jsonrpc": "2.0", "id": p1["id"], "result": {"stopReason": "end_turn"}})
                .to_string(),
        )))
        .await
        .unwrap();
    agent_inbound
        .send(ProcEvent::Line(Line::Text(
            json!({
                "jsonrpc": "2.0",
                "method": "_x.ai/prompt_complete",
                "params": {
                    "sessionId": "grok-dedup-sess",
                    "promptId": p1_prompt_id,
                    "stopReason": "end_turn"
                }
            })
            .to_string(),
        )))
        .await
        .unwrap();
    drain_session_inbound(&agent_inbound, &session).await;
    assert!(!session.has_turn().await);
    wait_for_condition("turn 1 providerTurn id", || {
        crate::lock(&events)
            .iter()
            .any(|e| e["providerTurn"]["id"].as_str().is_some())
    })
    .await;
    let turn1_id = crate::lock(&events)
        .iter()
        .find_map(|e| e["providerTurn"]["id"].as_str().map(str::to_owned))
        .expect("turn 1 id");

    // Turn 2 starts without changing `k`.
    session
        .start_turn(make_turn(2, "turn two", Vec::new()))
        .await
        .expect("start_turn 2");
    let _p2 = outbound_rx.recv().await.expect("p2");
    wait_for_condition("turn 2 providerTurn id", || {
        crate::lock(&events).iter().any(|e| {
            e["providerTurn"]["id"]
                .as_str()
                .is_some_and(|id| id != turn1_id)
        })
    })
    .await;
    let turn2_id = crate::lock(&events)
        .iter()
        .rev()
        .find_map(|e| {
            e["providerTurn"]["id"]
                .as_str()
                .filter(|id| *id != turn1_id)
                .map(str::to_owned)
        })
        .expect("turn 2 id");

    let make_steer =
        |msg_id: &str, text: &str, app_context: Vec<conn_provider::AppContextEntry>| {
            conn_provider::SteerInput {
                thread_id: "thread-gd".into(),
                run_id: "run-g-2".into(),
                provider_thread: provider_thread.clone(),
                provider_turn_id: turn2_id.as_str().into(),
                message: conn_provider::TurnMessage {
                    created_by: conn_contract::OrchestrationV2Actor::User,
                    creation_source: conn_contract::OrchestrationV2CreationSource::Web,
                    scheduled_task_id: None,
                    sender_thread_id: None,
                    message_id: msg_id.into(),
                    text: text.to_owned(),
                    attachments: Vec::new(),
                },
                model_selection: None,
                app_context,
            }
        };

    // Interjection 1 sends `k = B` and stays in flight on the wire.
    let s1 = {
        let session = session.clone();
        let input = make_steer("g1", "switch to B", vec![ctx_b.clone()]);
        tokio::spawn(async move { session.steer_turn(input).await })
    };
    let i1 = outbound_rx.recv().await.expect("interject 1");
    assert_eq!(i1["method"], "_x.ai/interject");
    assert!(
        i1["params"]["text"]
            .as_str()
            .unwrap()
            .contains("<external_k>B</external_k>"),
        "interjection 1 must send B: {i1}"
    );

    // Concurrent interjection 1b also wants `k = B` while interjection 1 (`B`) is still uncommitted:
    // conservative dedup MUST still send `B` so rejecting `i1` does not lose `B`!
    let s1b = {
        let session = session.clone();
        let input = make_steer("g1b", "also wants B", vec![ctx_b]);
        tokio::spawn(async move { session.steer_turn(input).await })
    };
    let i1b = outbound_rx.recv().await.expect("interject 1b");
    assert_eq!(i1b["method"], "_x.ai/interject");
    assert!(
        i1b["params"]["text"]
            .as_str()
            .unwrap()
            .contains("<external_k>B</external_k>"),
        "concurrent interjection wanting uncommitted B must still send B: {i1b}"
    );

    // Concurrent interjection 2 switches `k` back to `A` while in-flight interjections carry `B`:
    // `A` MUST also be sent on the wire.
    let s2 = {
        let session = session.clone();
        let input = make_steer("g2", "revert to A", vec![ctx_a]);
        tokio::spawn(async move { session.steer_turn(input).await })
    };
    let i2 = outbound_rx.recv().await.expect("interject 2");
    assert_eq!(i2["method"], "_x.ai/interject");
    assert!(
        i2["params"]["text"]
            .as_str()
            .unwrap()
            .contains("<external_k>A</external_k>"),
        "interjection 2 reverting from in-flight B back to committed A must send A: {i2}"
    );

    // Reject i1 while queueing i1b and i2.
    agent_inbound
        .send(ProcEvent::Line(Line::Text(
            json!({"jsonrpc": "2.0", "id": i1["id"], "result": {"result": {"status": "rejected"}}})
                .to_string(),
        )))
        .await
        .unwrap();
    for req in [i1b, i2] {
        agent_inbound
            .send(ProcEvent::Line(Line::Text(
                json!({"jsonrpc": "2.0", "id": req["id"], "result": {"result": {"status": "queued"}}})
                    .to_string(),
            )))
            .await
            .unwrap();
    }
    assert!(s1.await.unwrap().is_err());
    assert!(s1b.await.unwrap().is_ok());
    assert!(s2.await.unwrap().is_ok());
}

#[tokio::test]
async fn antigravity_usage_update_during_grace_clears_native_reply_pending_without_120s_delay() {
    let profile = std::env::temp_dir().join(format!(
        "conn-agy-grace-usage-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let mut harness = MockAgyHarness::open_with_profile("1.5.20", Some(profile.clone())).await;
    let log_dir = profile
        .join("antigravity-acp/brain")
        .join(&harness.session_id)
        .join(".system_generated/logs");
    std::fs::create_dir_all(&log_dir).expect("create transcript dir");

    harness
        .session
        .start_turn(harness.turn_input("initial", Vec::new()))
        .await
        .expect("start_turn");
    let p1 = harness.next_outbound().await;
    tokio::task::yield_now().await;
    let turn_id = harness.current_provider_turn_id();

    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": harness.session_id,
                "update": {
                    "sessionUpdate": "agent_thought_chunk",
                    "content": {"type": "text", "text": "thinking"}
                }
            }
        }))
        .await;
    tokio::task::yield_now().await;

    let s_session = harness.session.clone();
    let s_input = harness.steer_input(&turn_id, "s1", "steer", Vec::new());
    let s_task = tokio::spawn(async move { s_session.steer_turn(s_input).await });
    let p2 = harness.next_outbound().await;

    // Seed an unread high-priority system message so `antigravity_work::pending_reply` returns
    // `true` when `p2` settles into the 2s grace hold.
    std::fs::write(
        log_dir.join("transcript.jsonl"),
        "{\"type\":\"SYSTEM_MESSAGE\",\"content\":\"priority=MESSAGE_PRIORITY_HIGH\"}\n",
    )
    .expect("write transcript");

    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "id": p2["id"],
            "result": {
                "stopReason": "end_turn",
                "usage": {"inputTokens": 40, "outputTokens": 10}
            }
        }))
        .await;
    assert!(s_task.await.unwrap().is_ok());

    // Wait briefly for `settle()`'s blocking `pending_reply` read to enter the 2s grace hold.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(harness.session.has_turn().await);
    assert!(harness.terminals().is_empty());

    // `usage_update` arrives during grace and clears `native_reply_pending` on the live mapper.
    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": harness.session_id,
                "update": {"sessionUpdate": "usage_update", "used": 140, "size": 1048576}
            }
        }))
        .await;
    // Superseded p1 completes -> flushes grace immediately without restoring stale `native_reply_pending`
    // (must finalize right away instead of hanging on a 120s open-reply deferred timer!).
    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "id": p1["id"],
            "result": {
                "stopReason": "end_turn",
                "usage": {"inputTokens": 100, "outputTokens": 20}
            }
        }))
        .await;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
    while harness.session.has_turn().await && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        !harness.session.has_turn().await,
        "turn must finalize immediately once usage_update cleared native_reply_pending during grace"
    );
    let terminals = harness.terminals();
    assert_eq!(terminals.len(), 1, "{terminals:?}");
    assert_eq!(terminals[0]["status"], "completed");

    let _ = std::fs::remove_dir_all(&profile);
}

#[tokio::test(start_paused = true)]
async fn antigravity_rejected_start_turn_does_not_mutate_session_mode_or_model() {
    for during_grace in [false, true] {
        let mut harness = MockAgyHarness::open("1.5.20").await;
        harness
            .session
            .start_turn(harness.turn_input("active turn", Vec::new()))
            .await
            .expect("start_turn 1");
        let _p1 = harness.next_outbound().await;
        tokio::task::yield_now().await;
        let turn_id = harness.current_provider_turn_id();

        if during_grace {
            harness
                .emit(json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {
                        "sessionId": harness.session_id,
                        "update": {
                            "sessionUpdate": "agent_thought_chunk",
                            "content": {"type": "text", "text": "thinking"}
                        }
                    }
                }))
                .await;
            tokio::task::yield_now().await;
            let s_session = harness.session.clone();
            let s_input = harness.steer_input(&turn_id, "s1", "steer", Vec::new());
            let s_task = tokio::spawn(async move { s_session.steer_turn(s_input).await });
            let p2 = harness.next_outbound().await;
            harness
                .emit(json!({
                    "jsonrpc": "2.0",
                    "id": p2["id"],
                    "result": {"stopReason": "end_turn"}
                }))
                .await;
            assert!(s_task.await.unwrap().is_ok());
            tokio::task::yield_now().await;
            assert!(harness.session.has_turn().await);
        }

        // Build a Turn 2 request with a DIFFERENT mode (`plan`) and DIFFERENT model (`gemini-other`).
        let mut next = harness.turn_input_with_ordinal(2, "conflicting turn", Vec::new());
        next.runtime_policy = from_json(json!({
            "runtimeMode": "full-access",
            "interactionMode": "plan"
        }))
        .unwrap();
        next.model_selection = from_json(json!({
            "provider": "antigravity",
            "model": "gemini-other",
            "instanceId": "antigravity"
        }))
        .unwrap();

        let err = harness
            .session
            .start_turn(next)
            .await
            .expect_err("start_turn while turn is active must fail");
        assert!(
            err.to_string().contains("still active"),
            "unexpected error (during_grace={during_grace}): {err}"
        );
        assert!(
            harness.outbound.try_recv().is_err(),
            "rejected start_turn must not send mode/model config RPCs (during_grace={during_grace})"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn antigravity_interrupt_during_grace_claims_hold_and_reports_closed_writer() {
    use conn_provider_support::lines::Line;
    use conn_provider_support::process::ProcEvent;

    #[derive(Clone, Copy)]
    enum Mode {
        Stalled,
        Closed,
        StalledThenClose { close_writer: bool },
        StalledWithPermissionThenClose,
        StalledWithPermissionThenEof,
    }

    for mode in [
        Mode::Stalled,
        Mode::Closed,
        Mode::StalledThenClose { close_writer: true },
        Mode::StalledThenClose {
            close_writer: false,
        },
        Mode::StalledWithPermissionThenClose,
        Mode::StalledWithPermissionThenEof,
    ] {
        // Tiny 1-slot writer channel so we can either stall or close the writer before Stop.
        let (stdin_tx, stdin_rx) = mpsc::channel::<String>(1);
        let (events_tx, events_rx) = mpsc::channel::<ProcEvent>(64);
        let session_id = "agy-grace-stop-session".to_owned();
        let sid_handshake = session_id.clone();
        let events_handshake = events_tx.clone();
        let stdin_rx_holder = Arc::new(tokio::sync::Mutex::new(Some(stdin_rx)));
        let handshake_rx = stdin_rx_holder.clone();

        // Handle only the handshake, then return `stdin_rx` to the test for full manual control.
        let handshake = tokio::spawn(async move {
            let mut rx = handshake_rx.lock().await.take().unwrap();
            let mut initialized = false;
            let mut created = false;
            while !(initialized && created) {
                let Some(raw) = rx.recv().await else { break };
                let Ok(frame) = serde_json::from_str::<Value>(&raw) else {
                    continue;
                };
                if !initialized && frame["method"] == "initialize" {
                    initialized = true;
                    let reply = json!({
                        "jsonrpc": "2.0", "id": frame["id"],
                        "result": {
                            "protocolVersion": 1,
                            "agentInfo": {"name": "Antigravity ACP Server", "version": "1.5.20"},
                            "agentCapabilities": {"loadSession": true, "promptCapabilities": {"image": true}}
                        }
                    });
                    let _ = events_handshake
                        .send(ProcEvent::Line(Line::Text(reply.to_string())))
                        .await;
                } else if frame["method"] == "authenticate" {
                    let reply = json!({"jsonrpc": "2.0", "id": frame["id"], "result": {}});
                    let _ = events_handshake
                        .send(ProcEvent::Line(Line::Text(reply.to_string())))
                        .await;
                } else if !created && frame["method"] == "session/new" {
                    created = true;
                    let reply = json!({
                        "jsonrpc": "2.0", "id": frame["id"],
                        "result": {
                            "sessionId": sid_handshake,
                            "modes": {"currentModeId": "default", "availableModes": [{"id": "default", "name": "Default"}]},
                            "configOptions": [{
                                "id": "model", "name": "Model", "category": "model", "type": "select",
                                "currentValue": "gemini-4-neon",
                                "options": [{"value": "gemini-4-neon", "name": "Gemini 4 Neon"}]
                            }]
                        }
                    });
                    let _ = events_handshake
                        .send(ProcEvent::Line(Line::Text(reply.to_string())))
                        .await;
                }
            }
            rx
        });

        let writer_clone = stdin_tx.clone();
        let spawned = Arc::new(Mutex::new(Some((stdin_tx, events_rx))));
        let spawner: session::Spawner = Arc::new(move || {
            let (writer, events) = crate::lock(&spawned).take().expect("spawns once");
            Ok(session::Spawned {
                profile_mcp_log: None,
                writer: writer.into(),
                events,
                stop: Box::new(|_| Box::pin(async {})),
            })
        });
        let config = Config {
            flush_interval: None,
            finalize_debounce: session::FINALIZE_DEBOUNCE,
            #[cfg(feature = "fixture-replay")]
            deferred_finalize_gate: None,
            flavor: &crate::antigravity::ANTIGRAVITY,
            instance_id: "antigravity".into(),
            provider_session_id: "s-grace-stop".into(),
            cwd: "/workspace".into(),
            policy: json!({"runtimeMode": "full-access", "interactionMode": "default"}),
            runtime_mode: "full-access".into(),
            effort: None,
            model: "gemini-4-neon".into(),
            mcp_servers: Vec::new(),
            client_version: "0.0.0".into(),
            self_command: "/conn-server".into(),
            attachments_dir: None,
            auth_method: None,
            profile: None,
            app_data: None,
            skill_cli: None,
            default_model: None,
            observer: None,
            tool_results: None,
        };
        let (tx, mut rx) = mpsc::channel::<ProviderEvent>(session::EVENT_CAPACITY);
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = events.clone();
        tokio::spawn(async move {
            while let Some(event) = rx.recv().await {
                crate::lock(&sink).push(serde_json::to_value(&event).unwrap());
            }
        });
        let (session, _) = AcpSession::open(config, spawner, Box::new(FixedEnv::default()), tx)
            .await
            .expect("open session");
        let session = Arc::new(session);
        let mut stdin_rx = handshake.await.unwrap();
        let provider_thread = session
            .ensure_thread(EnsureThreadInput {
                thread_id: "thread-gs".into(),
                title: None,
                model_selection: from_json(json!({
                    "provider": "antigravity",
                    "model": "gemini-4-neon",
                    "instanceId": "antigravity"
                }))
                .unwrap(),
                runtime_policy: from_json(json!({
                    "runtimeMode": "full-access",
                    "interactionMode": "default"
                }))
                .unwrap(),
                existing_provider_thread: None,
            })
            .await
            .expect("ensure_thread");

        let fixture = antigravity_turn_with_thinking_level();
        let mut raw = fixture["calls"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["method"] == "startTurn")
            .unwrap()["input"]
            .clone();
        raw["providerThread"] = conn_contract::to_json(&provider_thread);
        raw["message"]["text"] = json!("initial");
        raw["message"]["attachments"] = json!([]);
        raw["modelSelection"] = json!({
            "provider": "antigravity",
            "model": "gemini-4-neon",
            "instanceId": "antigravity"
        });
        session
            .start_turn(crate::testing::turn_input(&raw))
            .await
            .expect("start_turn");
        let _p1: Value = serde_json::from_str(&stdin_rx.recv().await.unwrap()).unwrap();
        wait_for_condition("grace-stop providerTurn id", || {
            crate::lock(&events)
                .iter()
                .any(|e| e["providerTurn"]["id"].as_str().is_some())
        })
        .await;
        let turn_id = crate::lock(&events)
            .iter()
            .find_map(|e| e["providerTurn"]["id"].as_str().map(str::to_owned))
            .expect("turn_id");

        events_tx
            .send(ProcEvent::Line(Line::Text(
                json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {
                        "sessionId": session_id,
                        "update": {
                            "sessionUpdate": "agent_thought_chunk",
                            "content": {"type": "text", "text": "thinking"}
                        }
                    }
                })
                .to_string(),
            )))
            .await
            .unwrap();
        drain_session_inbound(&events_tx, &session).await;

        let s_session = session.clone();
        let s_input = conn_provider::SteerInput {
            thread_id: "thread-gs".into(),
            run_id: "run-1".into(),
            provider_thread: provider_thread.clone(),
            provider_turn_id: turn_id.clone().into(),
            message: conn_provider::TurnMessage {
                created_by: conn_contract::OrchestrationV2Actor::User,
                creation_source: conn_contract::OrchestrationV2CreationSource::Web,
                scheduled_task_id: None,
                sender_thread_id: None,
                message_id: "s1".into(),
                text: "steer".into(),
                attachments: Vec::new(),
            },
            model_selection: None,
            app_context: Vec::new(),
        };
        let s_task = tokio::spawn(async move { s_session.steer_turn(s_input).await });
        let p2: Value = serde_json::from_str(&stdin_rx.recv().await.unwrap()).unwrap();

        // Steer finishes before p1 -> enters 2s grace hold.
        events_tx
            .send(ProcEvent::Line(Line::Text(
                json!({"jsonrpc": "2.0", "id": p2["id"], "result": {"stopReason": "end_turn"}})
                    .to_string(),
            )))
            .await
            .unwrap();
        assert!(s_task.await.unwrap().is_ok());
        drain_session_inbound(&events_tx, &session).await;
        assert!(session.has_turn().await);

        match mode {
            Mode::Closed => {
                drop(stdin_rx);
                let res = session
                    .interrupt_turn(conn_provider::InterruptInput {
                        provider_thread,
                        provider_turn_id: turn_id.into(),
                    })
                    .await;
                assert!(
                    matches!(res, Err(conn_provider::ProviderError::SessionStopped)),
                    "closed writer during grace interrupt must return SessionStopped, got {res:?}"
                );
                tokio::task::yield_now().await;
                assert!(!session.has_turn().await);
                let terminals: Vec<Value> = crate::lock(&events)
                    .iter()
                    .filter(|e| e["type"] == "turn.terminal")
                    .cloned()
                    .collect();
                assert_eq!(terminals.len(), 1, "{terminals:?}");
                assert_eq!(terminals[0]["status"], "interrupted");
            }
            Mode::Stalled => {
                // Fill the 1-slot writer queue so `session/cancel` blocks on `writer.send().await`.
                writer_clone.send("blocker".to_owned()).await.unwrap();
                let int_session = session.clone();
                let int_task = tokio::spawn(async move {
                    int_session
                        .interrupt_turn(conn_provider::InterruptInput {
                            provider_thread,
                            provider_turn_id: turn_id.into(),
                        })
                        .await
                });
                tokio::task::yield_now().await;
                tokio::task::yield_now().await;

                // Advance PAST the 2s grace timer while `session/cancel` is stalled on the full writer.
                // Because `interrupt_turn` aborted the grace timer and marked it cancelling before
                // dropping the lock, the grace timer MUST NOT race ahead and settle `completed`!
                tokio::time::advance(Duration::from_secs(3)).await;
                tokio::task::yield_now().await;
                tokio::task::yield_now().await;
                assert!(
                    crate::lock(&events)
                        .iter()
                        .all(|e| e["type"] != "turn.terminal"),
                    "grace timer must not race ahead while session/cancel is blocked on writer"
                );

                // Unblock the writer: drain blocker then verify `session/cancel` arrives and turn settles `interrupted`.
                assert_eq!(stdin_rx.recv().await.as_deref(), Some("blocker"));
                let cancel: Value = serde_json::from_str(&stdin_rx.recv().await.unwrap()).unwrap();
                assert_eq!(cancel["method"], "session/cancel");
                int_task.await.unwrap().expect("interrupt_turn");
                tokio::task::yield_now().await;
                assert!(!session.has_turn().await);
                let terminals: Vec<Value> = crate::lock(&events)
                    .iter()
                    .filter(|e| e["type"] == "turn.terminal")
                    .cloned()
                    .collect();
                assert_eq!(terminals.len(), 1, "{terminals:?}");
                assert_eq!(terminals[0]["status"], "interrupted");
            }
            Mode::StalledThenClose { close_writer } => {
                // Fill the 1-slot writer queue so `session/cancel` blocks on `writer.send().await`.
                writer_clone.send("blocker".to_owned()).await.unwrap();
                let int_session = session.clone();
                let interrupted_turn_id = turn_id.clone();
                let int_task = tokio::spawn(async move {
                    int_session
                        .interrupt_turn(conn_provider::InterruptInput {
                            provider_thread,
                            provider_turn_id: interrupted_turn_id.into(),
                        })
                        .await
                });
                tokio::task::yield_now().await;
                tokio::task::yield_now().await;

                assert!(!int_task.is_finished(), "Stop must be blocked on cancel");

                // Concurrent `close()` runs while `interrupt_turn` is still awaiting the stalled
                // writer: because the cancelling hold remains in `state`, `close()` flushes
                // `interrupted` synchronously instead of dropping the terminal event.
                session.close().await;
                tokio::task::yield_now().await;
                assert!(!session.has_turn().await);
                assert!(!int_task.is_finished(), "close must not await the writer");
                let terminals_after_close: Vec<Value> = crate::lock(&events)
                    .iter()
                    .filter(|e| e["type"] == "turn.terminal")
                    .cloned()
                    .collect();
                assert_eq!(
                    terminals_after_close.len(),
                    1,
                    "close() during stalled grace interrupt must emit interrupted once: {terminals_after_close:?}"
                );
                assert_eq!(terminals_after_close[0]["status"], "interrupted");
                assert_eq!(terminals_after_close[0]["providerTurnId"], turn_id);

                // Resume Stop after teardown with either a failed or successful cancel write.
                // Neither path may consume the settlement again.
                if close_writer {
                    drop(stdin_rx);
                    let res = int_task.await.unwrap();
                    assert!(
                        matches!(res, Err(conn_provider::ProviderError::SessionStopped)),
                        "stalled interrupt after close must return SessionStopped, got {res:?}"
                    );
                } else {
                    assert_eq!(stdin_rx.recv().await.as_deref(), Some("blocker"));
                    let cancel: Value =
                        serde_json::from_str(&stdin_rx.recv().await.unwrap()).unwrap();
                    assert_eq!(cancel["method"], "session/cancel");
                    int_task.await.unwrap().expect("interrupt_turn after close");
                }
                tokio::task::yield_now().await;
                let terminals_final: Vec<Value> = crate::lock(&events)
                    .iter()
                    .filter(|e| e["type"] == "turn.terminal")
                    .cloned()
                    .collect();
                assert_eq!(
                    terminals_final.len(),
                    1,
                    "resumed interrupt must not emit a duplicate terminal: {terminals_final:?}"
                );
                assert_eq!(terminals_final[0]["status"], "interrupted");
            }
            Mode::StalledWithPermissionThenClose | Mode::StalledWithPermissionThenEof => {
                // A permission request arrives during the 2s grace hold so `interrupt_turn` has
                // both a permission-cancellation wire reply AND `session/cancel` to write.
                events_tx
                    .send(ProcEvent::Line(Line::Text(
                        json!({
                            "jsonrpc": "2.0",
                            "id": 999,
                            "method": "session/request_permission",
                            "params": {
                                "sessionId": session_id,
                                "toolCall": {
                                    "toolCallId": "perm-stalled-1",
                                    "title": "Run shell command",
                                    "kind": "execute",
                                    "status": "pending"
                                },
                                "options": [
                                    {"optionId": "allow", "name": "Allow once", "kind": "allow_once"},
                                    {"optionId": "reject", "name": "Reject", "kind": "reject_once"}
                                ]
                            }
                        })
                        .to_string(),
                    )))
                    .await
                    .unwrap();
                drain_session_inbound(&events_tx, &session).await;
                wait_for_condition("stalled-permission runtime_request.updated", || {
                    crate::lock(&events)
                        .iter()
                        .any(|e| e["type"] == "runtime_request.updated")
                })
                .await;
                assert!(session.has_turn().await);

                // Fill the 1-slot writer queue so `interrupt_turn` blocks immediately on the
                // permission-cancellation wire reply. Because `interrupt_turn` releases the state
                // lock BEFORE awaiting wire writes, concurrent `close()` / EOF must NOT deadlock.
                writer_clone.send("blocker".to_owned()).await.unwrap();
                let int_session = session.clone();
                let interrupted_turn_id = turn_id.clone();
                let int_task = tokio::spawn(async move {
                    int_session
                        .interrupt_turn(conn_provider::InterruptInput {
                            provider_thread,
                            provider_turn_id: interrupted_turn_id.into(),
                        })
                        .await
                });
                tokio::task::yield_now().await;
                tokio::task::yield_now().await;
                assert!(
                    !int_task.is_finished(),
                    "Stop must be blocked on stalled permission-cancel reply"
                );

                if matches!(mode, Mode::StalledWithPermissionThenClose) {
                    session.close().await;
                } else {
                    events_tx
                        .send(ProcEvent::Exited(
                            conn_provider_support::process::ExitInfo {
                                code: Some(0),
                                signal: None,
                                stderr_tail: String::new(),
                            },
                        ))
                        .await
                        .unwrap();
                    drain_session_inbound(&events_tx, &session).await;
                }
                wait_for_condition("teardown turn.terminal", || {
                    crate::lock(&events)
                        .iter()
                        .any(|e| e["type"] == "turn.terminal")
                })
                .await;
                assert!(!session.has_turn().await);
                assert!(
                    !int_task.is_finished(),
                    "teardown must not await the writer"
                );
                let terminals_after_teardown: Vec<Value> = crate::lock(&events)
                    .iter()
                    .filter(|e| e["type"] == "turn.terminal")
                    .cloned()
                    .collect();
                assert_eq!(
                    terminals_after_teardown.len(),
                    1,
                    "teardown while interrupt awaits stalled permission-cancel reply must emit interrupted once: {terminals_after_teardown:?}"
                );
                assert_eq!(terminals_after_teardown[0]["status"], "interrupted");
                assert_eq!(terminals_after_teardown[0]["providerTurnId"], turn_id);

                // Unblock `interrupt_turn` by dropping the writer receiver: no duplicate terminal.
                drop(stdin_rx);
                let res = int_task.await.unwrap();
                assert!(
                    matches!(res, Err(conn_provider::ProviderError::SessionStopped)),
                    "stalled permission-cancel interrupt after teardown must return SessionStopped, got {res:?}"
                );
                tokio::task::yield_now().await;
                let terminals_final: Vec<Value> = crate::lock(&events)
                    .iter()
                    .filter(|e| e["type"] == "turn.terminal")
                    .cloned()
                    .collect();
                assert_eq!(
                    terminals_final.len(),
                    1,
                    "resumed interrupt must not emit a duplicate terminal: {terminals_final:?}"
                );
                assert_eq!(terminals_final[0]["status"], "interrupted");
            }
        }
    }
}

#[tokio::test]
async fn antigravity_eof_and_close_during_grace_with_native_reply_pending_emit_completed_synchronously()
 {
    for via_close in [false, true] {
        let profile = std::env::temp_dir().join(format!(
            "conn-agy-teardown-pending-{via_close}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut harness = MockAgyHarness::open_with_profile("1.5.20", Some(profile.clone())).await;
        let log_dir = profile
            .join("antigravity-acp/brain")
            .join(&harness.session_id)
            .join(".system_generated/logs");
        std::fs::create_dir_all(&log_dir).expect("create transcript dir");

        harness
            .session
            .start_turn(harness.turn_input("initial", Vec::new()))
            .await
            .expect("start_turn");
        let _p1 = harness.next_outbound().await;
        tokio::task::yield_now().await;
        let turn_id = harness.current_provider_turn_id();

        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": harness.session_id,
                    "update": {
                        "sessionUpdate": "agent_thought_chunk",
                        "content": {"type": "text", "text": "thinking"}
                    }
                }
            }))
            .await;
        tokio::task::yield_now().await;

        let s_session = harness.session.clone();
        let s_input = harness.steer_input(&turn_id, "s1", "steer", Vec::new());
        let s_task = tokio::spawn(async move { s_session.steer_turn(s_input).await });
        let p2 = harness.next_outbound().await;

        // Seed unread high-priority system message so `native_reply_pending == true` when p2
        // enters the 2s grace hold (and do NOT send any `usage_update` before teardown).
        std::fs::write(
            log_dir.join("transcript.jsonl"),
            "{\"type\":\"SYSTEM_MESSAGE\",\"content\":\"priority=MESSAGE_PRIORITY_HIGH\"}\n",
        )
        .expect("write transcript");

        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "id": p2["id"],
                "result": {
                    "stopReason": "end_turn",
                    "usage": {"inputTokens": 40, "outputTokens": 10}
                }
            }))
            .await;
        assert!(s_task.await.unwrap().is_ok());

        // Wait for `settle()` to complete its blocking `pending_reply` read and enter 2s grace.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(harness.session.has_turn().await);
        assert!(harness.terminals().is_empty());

        if via_close {
            harness.session.close().await;
        } else {
            harness
                .inbound
                .send(conn_provider_support::process::ProcEvent::Exited(
                    conn_provider_support::process::ExitInfo {
                        code: Some(0),
                        signal: None,
                        stderr_tail: String::new(),
                    },
                ))
                .await
                .unwrap();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
            while harness.session.has_turn().await && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;

        let terminals = harness.terminals();
        assert_eq!(
            terminals.len(),
            1,
            "teardown (via_close={via_close}) with native_reply_pending must emit terminal synchronously: {terminals:?}"
        );
        assert_eq!(terminals[0]["status"], "completed");
        let usage = crate::lock(&harness.events)
            .iter()
            .rfind(|e| {
                e["type"] == "provider_turn.updated" && e["providerTurn"]["status"] == "completed"
            })
            .and_then(|e| e["providerTurn"].get("turnTokenUsage"))
            .cloned()
            .expect("expected completed usage on teardown");
        assert_eq!(usage["inputTokens"], 40);
        assert_eq!(usage["outputTokens"], 10);
        assert_eq!(usage["usageStatus"], "partial");

        let _ = std::fs::remove_dir_all(&profile);
    }
}

#[tokio::test(start_paused = true)]
async fn antigravity_teardown_during_grace_with_permission_request_emits_completed_synchronously() {
    for via_close in [false, true] {
        let mut harness = MockAgyHarness::open("1.5.20").await;
        harness
            .session
            .start_turn(harness.turn_input("initial", Vec::new()))
            .await
            .expect("start_turn");
        let _p1 = harness.next_outbound().await;
        tokio::task::yield_now().await;
        let turn_id = harness.current_provider_turn_id();

        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": harness.session_id,
                    "update": {
                        "sessionUpdate": "agent_thought_chunk",
                        "content": {"type": "text", "text": "thinking"}
                    }
                }
            }))
            .await;
        tokio::task::yield_now().await;

        let s_session = harness.session.clone();
        let s_input = harness.steer_input(&turn_id, "s1", "steer", Vec::new());
        let s_task = tokio::spawn(async move { s_session.steer_turn(s_input).await });
        let p2 = harness.next_outbound().await;

        // Steer finishes before p1 -> enters 2s grace hold.
        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "id": p2["id"],
                "result": {
                    "stopReason": "end_turn",
                    "usage": {"inputTokens": 40, "outputTokens": 10}
                }
            }))
            .await;
        assert!(s_task.await.unwrap().is_ok());
        harness.drain().await;
        assert!(harness.session.has_turn().await);
        assert!(harness.terminals().is_empty());

        // A permission request arrives during the 2s grace hold (which would normally defer
        // `prompt_settled`).
        harness
            .emit(json!({
                "jsonrpc": "2.0",
                "id": 999,
                "method": "session/request_permission",
                "params": {
                    "sessionId": harness.session_id,
                    "toolCall": {
                        "toolCallId": "perm-grace-1",
                        "title": "Run shell command",
                        "kind": "execute",
                        "status": "pending"
                    },
                    "options": [
                        {"optionId": "allow", "name": "Allow once", "kind": "allow_once"},
                        {"optionId": "reject", "name": "Reject", "kind": "reject_once"}
                    ]
                }
            }))
            .await;
        harness.drain().await;
        assert!(harness.session.has_turn().await);
        assert!(harness.terminals().is_empty());

        if via_close {
            harness.session.close().await;
        } else {
            harness
                .inbound
                .send(conn_provider_support::process::ProcEvent::Exited(
                    conn_provider_support::process::ExitInfo {
                        code: Some(0),
                        signal: None,
                        stderr_tail: String::new(),
                    },
                ))
                .await
                .unwrap();
            tokio::task::yield_now().await;
            tokio::task::yield_now().await;
            harness.drain().await;
        }
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;

        assert!(!harness.session.has_turn().await);
        let terminals = harness.terminals();
        assert_eq!(
            terminals.len(),
            1,
            "teardown (via_close={via_close}) with pending permission during grace must emit completed synchronously: {terminals:?}"
        );
        assert_eq!(terminals[0]["status"], "completed");
        let usage = crate::lock(&harness.events)
            .iter()
            .rfind(|e| {
                e["type"] == "provider_turn.updated" && e["providerTurn"]["status"] == "completed"
            })
            .and_then(|e| e["providerTurn"].get("turnTokenUsage"))
            .cloned()
            .expect("expected completed usage on teardown");
        assert_eq!(usage["inputTokens"], 40);
        assert_eq!(usage["outputTokens"], 10);
        assert_eq!(usage["usageStatus"], "partial");
    }
}

#[tokio::test(start_paused = true)]
async fn antigravity_detached_tool_update_completes_during_busy_retry_backoff() {
    let mut harness = MockAgyHarness::open("1.5.20").await;

    // Turn 1 starts an outliving command tool and releases it via `await_background_tasks(..., false)`.
    harness
        .session
        .start_turn(harness.turn_input("start background command", Vec::new()))
        .await
        .expect("start turn 1");
    let p1 = harness.next_outbound().await;
    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": harness.session_id,
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "cmd-bg-1",
                    "kind": "execute",
                    "title": "npm run dev",
                    "status": "in_progress",
                    "rawInput": {"CommandLine": "npm run dev", "WaitMsBeforeAsync": 10000}
                }
            }
        }))
        .await;
    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": harness.session_id,
                "update": {
                    "sessionUpdate": "usage_update",
                    "used": 100,
                    "size": 1048576
                }
            }
        }))
        .await;
    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "id": p1["id"],
            "result": {"stopReason": "end_turn"}
        }))
        .await;
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;
    harness.drain().await;
    assert!(
        harness.session.has_turn().await,
        "outliving command holds turn 1 open until released"
    );

    let matched = harness
        .session
        .await_background_tasks(conn_provider::AwaitBackgroundTasksInput {
            provider_thread: harness.provider_thread.clone(),
            task_ids: vec!["task-1".into()],
            awaited: false,
        })
        .await
        .expect("release background task");
    assert_eq!(matched, vec!["task-1"]);
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;
    tokio::time::advance(session::FINALIZE_DEBOUNCE + Duration::from_millis(50)).await;
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;
    harness.drain().await;
    assert!(
        !harness.session.has_turn().await,
        "turn 1 should settle after releasing the outliving command"
    );
    assert_eq!(harness.terminals().len(), 1);
    assert_eq!(harness.terminals()[0]["status"], "completed");

    // Turn 2 hits busy rejection and enters the 1s retry backoff.
    let mut turn2 = harness.turn_input("follow up", Vec::new());
    turn2.run_id = "run-2".into();
    turn2.run_ordinal = 2;
    turn2.message.message_id = "m-2".into();
    harness
        .session
        .start_turn(turn2)
        .await
        .expect("start turn 2");
    let p2 = harness.next_outbound().await;
    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "id": p2["id"],
            "error": {"code": -32603, "message": "Agent is already processing another prompt"}
        }))
        .await;
    harness.drain().await;

    // During Turn 2's busy retry backoff:
    // 1) A completion for Turn 1's detached tool arrives — MUST be routed so its row completes.
    // 2) A stray draining assistant chunk arrives — MUST be dropped and NOT emitted on Turn 2.
    tokio::time::advance(Duration::from_millis(100)).await;
    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": harness.session_id,
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "cmd-bg-1",
                    "status": "completed",
                    "rawOutput": {"stdout": "server exited 0"}
                }
            }
        }))
        .await;
    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": harness.session_id,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": "stray chunk during retry"}
                }
            }
        }))
        .await;
    harness.drain().await;
    tokio::task::yield_now().await;

    let events_snapshot = crate::lock(&harness.events).clone();
    let detached_completed = events_snapshot.iter().any(|e| {
        e["type"] == "turn_item.updated"
            && e["turnItem"]["status"] == "completed"
            && e["turnItem"]["nativeItemRef"]["nativeId"] == "cmd-bg-1"
            && e["turnItem"]["output"] == "server exited 0"
    });
    assert!(
        detached_completed,
        "detached tool from turn 1 must complete during turn 2 busy retry backoff: {events_snapshot:?}"
    );
    assert!(
        !events_snapshot
            .iter()
            .any(|e| e.to_string().contains("stray chunk during retry")),
        "stray draining chunk during retry backoff must still be dropped: {events_snapshot:?}"
    );

    // Advance past 1s backoff: Turn 2 retries and settles cleanly.
    tokio::time::advance(Duration::from_secs(1)).await;
    let p2_retry = harness.next_outbound().await;
    assert_eq!(p2_retry["method"], "session/prompt");
    assert_ne!(p2_retry["id"], p2["id"]);
    harness.emit_user_echo("follow up").await;
    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "id": p2_retry["id"],
            "result": {"stopReason": "end_turn"}
        }))
        .await;
    harness.drain().await;
    tokio::task::yield_now().await;
    assert!(!harness.session.has_turn().await);
    let terminals = harness.terminals();
    assert_eq!(terminals.len(), 2, "{terminals:?}");
    assert_eq!(terminals[1]["status"], "completed");
}

#[tokio::test(start_paused = true)]
async fn antigravity_grace_interrupt_with_full_event_channel_sends_wire_cancels_first() {
    use conn_provider_support::lines::Line;
    use conn_provider_support::process::ProcEvent;

    #[derive(Clone, Copy, Debug)]
    enum AfterWire {
        Drain,
        ConcurrentClose,
        ConcurrentEof,
    }

    for mode in [
        AfterWire::Drain,
        AfterWire::ConcurrentClose,
        AfterWire::ConcurrentEof,
    ] {
        let (stdin_tx, mut stdin_rx) = mpsc::channel::<String>(64);
        let (events_tx, events_rx) = mpsc::channel::<ProcEvent>(64);
        let (outbound_tx, mut outbound_rx) = mpsc::channel::<Value>(64);
        let agent_inbound = events_tx.clone();
        let session_id = "agy-full-ev-grace-stop".to_owned();
        let sid = session_id.clone();

        tokio::spawn(async move {
            let mut initialized = false;
            let mut created = false;
            while let Some(raw) = stdin_rx.recv().await {
                let Ok(frame) = serde_json::from_str::<Value>(&raw) else {
                    continue;
                };
                if !initialized && frame["method"] == "initialize" {
                    initialized = true;
                    let reply = json!({
                        "jsonrpc": "2.0", "id": frame["id"],
                        "result": {
                            "protocolVersion": 1,
                            "agentInfo": {"name": "Antigravity ACP Server", "version": "1.5.20"},
                            "agentCapabilities": {"loadSession": true, "promptCapabilities": {"image": true}}
                        }
                    });
                    let _ = events_tx
                        .send(ProcEvent::Line(Line::Text(reply.to_string())))
                        .await;
                    continue;
                }
                if frame["method"] == "authenticate" {
                    let reply = json!({"jsonrpc": "2.0", "id": frame["id"], "result": {}});
                    let _ = events_tx
                        .send(ProcEvent::Line(Line::Text(reply.to_string())))
                        .await;
                    continue;
                }
                if !created && frame["method"] == "session/new" {
                    created = true;
                    let reply = json!({
                        "jsonrpc": "2.0", "id": frame["id"],
                        "result": {
                            "sessionId": sid,
                            "modes": {"currentModeId": "default", "availableModes": [{"id": "default", "name": "Default"}]},
                            "configOptions": [{
                                "id": "model", "name": "Model", "category": "model", "type": "select",
                                "currentValue": "gemini-4-neon",
                                "options": [{"value": "gemini-4-neon", "name": "Gemini 4 Neon"}]
                            }]
                        }
                    });
                    let _ = events_tx
                        .send(ProcEvent::Line(Line::Text(reply.to_string())))
                        .await;
                    continue;
                }
                let _ = outbound_tx.send(frame).await;
            }
        });

        let stops = Arc::new(Mutex::new(Vec::new()));
        let stop_log = stops.clone();
        let spawned = Arc::new(Mutex::new(Some((stdin_tx, events_rx))));
        let spawner: session::Spawner = Arc::new(move || {
            let (writer, events) = crate::lock(&spawned).take().expect("spawns once");
            let stops = stop_log.clone();
            Ok(session::Spawned {
                profile_mcp_log: None,
                writer: writer.into(),
                events,
                stop: Box::new(move |kind| {
                    Box::pin(async move {
                        crate::lock(&stops).push(kind);
                    })
                }),
            })
        });
        let config = Config {
            flush_interval: None,
            finalize_debounce: session::FINALIZE_DEBOUNCE,
            #[cfg(feature = "fixture-replay")]
            deferred_finalize_gate: None,
            flavor: &crate::antigravity::ANTIGRAVITY,
            instance_id: "antigravity".into(),
            provider_session_id: "s-full-ev-stop".into(),
            cwd: "/workspace".into(),
            policy: json!({"runtimeMode": "full-access", "interactionMode": "default"}),
            runtime_mode: "full-access".into(),
            effort: None,
            model: "gemini-4-neon".into(),
            mcp_servers: Vec::new(),
            client_version: "0.0.0".into(),
            self_command: "/conn-server".into(),
            attachments_dir: None,
            auth_method: None,
            profile: None,
            app_data: None,
            skill_cli: None,
            default_model: None,
            observer: None,
            tool_results: None,
        };
        // 1-slot bounded ProviderEvent channel drained manually so we can stall `events.send().await`.
        let (tx, mut rx) = mpsc::channel::<ProviderEvent>(1);
        let tx_probe = tx.clone();
        let (session, _) = AcpSession::open(config, spawner, Box::new(FixedEnv::default()), tx)
            .await
            .expect("open session");
        let session = Arc::new(session);
        let provider_thread = session
            .ensure_thread(EnsureThreadInput {
                thread_id: "thread-full-stop".into(),
                title: None,
                model_selection: from_json(json!({
                    "provider": "antigravity",
                    "model": "gemini-4-neon",
                    "instanceId": "antigravity"
                }))
                .unwrap(),
                runtime_policy: from_json(json!({
                    "runtimeMode": "full-access",
                    "interactionMode": "default"
                }))
                .unwrap(),
                existing_provider_thread: None,
            })
            .await
            .expect("ensure_thread");

        let fixture = antigravity_turn_with_thinking_level();
        let mut raw = fixture["calls"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["method"] == "startTurn")
            .unwrap()["input"]
            .clone();
        raw["providerThread"] = conn_contract::to_json(&provider_thread);
        raw["message"]["text"] = json!("initial");
        raw["message"]["attachments"] = json!([]);
        raw["modelSelection"] = json!({
            "provider": "antigravity",
            "model": "gemini-4-neon",
            "instanceId": "antigravity"
        });
        let start_session = session.clone();
        let start_task = tokio::spawn(async move {
            start_session
                .start_turn(crate::testing::turn_input(&raw))
                .await
        });
        let mut turn_id: Option<String> = None;
        while !start_task.is_finished() {
            tokio::select! {
                Some(ev) = rx.recv() => {
                    let v = serde_json::to_value(&ev).unwrap();
                    if turn_id.is_none() {
                        turn_id = v["providerTurn"]["id"].as_str().map(str::to_owned);
                    }
                }
                () = tokio::task::yield_now() => {}
            }
        }
        start_task.await.unwrap().expect("start_turn");
        while let Ok(ev) = rx.try_recv() {
            let v = serde_json::to_value(&ev).unwrap();
            if turn_id.is_none() {
                turn_id = v["providerTurn"]["id"].as_str().map(str::to_owned);
            }
        }
        let _p1 = outbound_rx.recv().await.expect("p1");
        let turn_id = turn_id.expect("turn_id");

        // Admit p1 and drain events.
        agent_inbound
            .send(ProcEvent::Line(Line::Text(
                json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {
                        "sessionId": session_id,
                        "update": {
                            "sessionUpdate": "agent_thought_chunk",
                            "content": {"type": "text", "text": "thinking"}
                        }
                    }
                })
                .to_string(),
            )))
            .await
            .unwrap();
        drain_session_inbound_with_rx(&agent_inbound, &session, &mut rx).await;

        // Steer and settle steer before p1 -> enters 2s grace hold.
        let s_session = session.clone();
        let s_input = conn_provider::SteerInput {
            thread_id: "thread-full-stop".into(),
            run_id: "run-1".into(),
            provider_thread: provider_thread.clone(),
            provider_turn_id: turn_id.clone().into(),
            message: conn_provider::TurnMessage {
                created_by: conn_contract::OrchestrationV2Actor::User,
                creation_source: conn_contract::OrchestrationV2CreationSource::Web,
                scheduled_task_id: None,
                sender_thread_id: None,
                message_id: "s1".into(),
                text: "steer".into(),
                attachments: Vec::new(),
            },
            model_selection: None,
            app_context: Vec::new(),
        };
        let s_task = tokio::spawn(async move { s_session.steer_turn(s_input).await });
        let p2 = outbound_rx.recv().await.expect("p2");
        agent_inbound
            .send(ProcEvent::Line(Line::Text(
                json!({"jsonrpc": "2.0", "id": p2["id"], "result": {"stopReason": "end_turn"}})
                    .to_string(),
            )))
            .await
            .unwrap();
        while !s_task.is_finished() {
            tokio::select! {
                Some(_) = rx.recv() => {}
                () = tokio::task::yield_now() => {}
            }
        }
        assert!(s_task.await.unwrap().is_ok());

        // Permission request arrives during grace; drain its creation events so `state.mapper`
        // holds the pending permission and `rx` is empty.
        agent_inbound
            .send(ProcEvent::Line(Line::Text(
                json!({
                    "jsonrpc": "2.0",
                    "id": 999,
                    "method": "session/request_permission",
                    "params": {
                        "sessionId": session_id,
                        "toolCall": {
                            "toolCallId": "perm-full-1",
                            "title": "Run shell command",
                            "kind": "execute",
                            "status": "pending"
                        },
                        "options": [
                            {"optionId": "allow", "name": "Allow once", "kind": "allow_once"},
                            {"optionId": "reject", "name": "Reject", "kind": "reject_once"}
                        ]
                    }
                })
                .to_string(),
            )))
            .await
            .unwrap();
        drain_session_inbound_with_rx(&agent_inbound, &session, &mut rx).await;
        assert!(session.has_turn().await);

        // Fill the 1-slot ProviderEvent channel so the very next `events.send().await` blocks!
        agent_inbound
            .send(ProcEvent::Line(Line::Text(
                json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {
                        "sessionId": session_id,
                        "update": {
                            "sessionUpdate": "session_info_update",
                            "title": "fill-event-slot"
                        }
                    }
                })
                .to_string(),
            )))
            .await
            .unwrap();
        wait_for_condition("event channel full", || tx_probe.capacity() == 0).await;
        assert_eq!(tx_probe.capacity(), 0, "event channel must be full");

        // Call `interrupt_turn` while the bounded event channel is completely full.
        // Because `interrupt_turn` does NOT await event delivery while holding `state`, BOTH wire
        // messages (permission cancel reply AND `session/cancel`) MUST arrive immediately on the
        // wire before ANY event is drained from `rx`!
        let int_session = session.clone();
        let int_turn_id = turn_id.clone();
        let int_task = tokio::spawn(async move {
            int_session
                .interrupt_turn(conn_provider::InterruptInput {
                    provider_thread,
                    provider_turn_id: int_turn_id.into(),
                })
                .await
        });

        let wire1 = tokio::time::timeout(Duration::from_secs(1), outbound_rx.recv())
            .await
            .expect("permission-cancel reply must be sent while event channel is full")
            .expect("wire1 frame");
        assert_eq!(
            wire1["id"], 999,
            "expected permission cancel reply: {wire1}"
        );
        assert_eq!(wire1["result"]["outcome"]["outcome"], "cancelled");

        let wire2 = tokio::time::timeout(Duration::from_secs(1), outbound_rx.recv())
            .await
            .expect("session/cancel must be sent while event channel is full")
            .expect("wire2 frame");
        assert_eq!(wire2["method"], "session/cancel");
        assert_eq!(
            tx_probe.capacity(),
            0,
            "event channel must still be full when both wire cancels have already been sent"
        );

        // Let `interrupt_turn` flush the grace hold onto `pending_events` and block inside
        // `drain_events()` on the full event channel (with `state` UNLOCKED).
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        assert!(
            !int_task.is_finished(),
            "interrupt_turn should be blocked draining the full event channel"
        );
        assert!(
            !session.has_turn().await,
            "state lock must be immediately acquirable while interrupt_turn is blocked in drain_events()"
        );

        let close_task = match mode {
            AfterWire::Drain => None,
            AfterWire::ConcurrentClose => {
                let s = session.clone();
                let task = tokio::spawn(async move {
                    s.close().await;
                });
                wait_for_condition("close() to invoke StopKind::Kill", || {
                    !crate::lock(&stops).is_empty()
                })
                .await;
                assert_eq!(
                    *crate::lock(&stops),
                    vec![session::StopKind::Kill],
                    "close() must acquire state and stop the process immediately while interrupt_turn is blocked on the full event channel"
                );
                assert_eq!(
                    tx_probe.capacity(),
                    0,
                    "event channel must still be full after close() stops the process"
                );
                Some(task)
            }
            AfterWire::ConcurrentEof => {
                agent_inbound
                    .send(ProcEvent::Exited(
                        conn_provider_support::process::ExitInfo {
                            code: Some(0),
                            signal: None,
                            stderr_tail: String::new(),
                        },
                    ))
                    .await
                    .unwrap();
                wait_for_condition("EOF to invoke StopKind::Exited", || {
                    !crate::lock(&stops).is_empty()
                })
                .await;
                assert_eq!(
                    *crate::lock(&stops),
                    vec![session::StopKind::Exited],
                    "EOF must acquire state and stop the runtime immediately while interrupt_turn is blocked on the full event channel"
                );
                assert_eq!(
                    tx_probe.capacity(),
                    0,
                    "event channel must still be full after EOF stops the runtime"
                );
                None
            }
        };

        // Now drain `rx` until `interrupt_turn` (and concurrent `close()` / EOF) complete.
        let mut drained = Vec::new();
        loop {
            while let Ok(ev) = rx.try_recv() {
                drained.push(serde_json::to_value(&ev).unwrap());
            }
            let close_done = close_task.as_ref().is_none_or(|t| t.is_finished());
            if int_task.is_finished() && close_done && !session.has_turn().await {
                break;
            }
            tokio::select! {
                Some(ev) = rx.recv() => {
                    drained.push(serde_json::to_value(&ev).unwrap());
                }
                () = tokio::task::yield_now() => {}
            }
        }
        int_task.await.unwrap().expect("interrupt_turn");
        if let Some(close_task) = close_task {
            close_task.await.unwrap();
        }
        while let Ok(ev) = rx.try_recv() {
            drained.push(serde_json::to_value(&ev).unwrap());
        }

        let terminal_positions: Vec<(usize, &Value)> = drained
            .iter()
            .enumerate()
            .filter(|(_, e)| e["type"] == "turn.terminal")
            .collect();
        assert_eq!(
            terminal_positions.len(),
            1,
            "mode={mode:?}: expected exactly one turn.terminal: {drained:?}"
        );
        let (terminal_idx, terminal_ev) = terminal_positions[0];
        assert_eq!(terminal_ev["status"], "interrupted", "mode={mode:?}");

        let cancelled_rr = drained
            .iter()
            .position(|e| {
                e["type"] == "runtime_request.updated"
                    && e["runtimeRequest"]["status"] == "cancelled"
            })
            .expect("cancelled runtime_request.updated");
        let cancelled_node = drained
            .iter()
            .position(|e| e["type"] == "node.updated" && e["node"]["status"] == "cancelled")
            .expect("cancelled node.updated");
        let cancelled_item = drained
            .iter()
            .position(|e| {
                e["type"] == "turn_item.updated" && e["turnItem"]["status"] == "cancelled"
            })
            .expect("cancelled turn_item.updated");

        assert!(
            cancelled_rr < terminal_idx
                && cancelled_node < terminal_idx
                && cancelled_item < terminal_idx,
            "mode={mode:?}: all 3 permission-cancellation events ({cancelled_rr}, {cancelled_node}, {cancelled_item}) must arrive strictly before turn.terminal ({terminal_idx}): {drained:?}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn grok_kill_process_group_interrupt_with_full_event_channel_sends_reply_and_stops_first() {
    use conn_provider_support::lines::Line;
    use conn_provider_support::process::ProcEvent;

    let (stdin_tx, mut stdin_rx) = mpsc::channel::<String>(64);
    let (events_tx, events_rx) = mpsc::channel::<ProcEvent>(64);
    let (outbound_tx, mut outbound_rx) = mpsc::channel::<Value>(64);
    let agent_inbound = events_tx.clone();
    let session_id = "grok-kill-full-ev".to_owned();
    let sid = session_id.clone();

    tokio::spawn(async move {
        let mut initialized = false;
        let mut created = false;
        while let Some(raw) = stdin_rx.recv().await {
            let Ok(frame) = serde_json::from_str::<Value>(&raw) else {
                continue;
            };
            if !initialized && frame["method"] == "initialize" {
                initialized = true;
                let reply = json!({
                    "jsonrpc": "2.0", "id": frame["id"],
                    "result": {
                        "protocolVersion": 1,
                        "agentInfo": {"name": "grok", "version": "1.0.0"},
                        "agentCapabilities": {"loadSession": true, "promptCapabilities": {"image": true}}
                    }
                });
                let _ = events_tx
                    .send(ProcEvent::Line(Line::Text(reply.to_string())))
                    .await;
                continue;
            }
            if !created && frame["method"] == "session/new" {
                created = true;
                let reply = json!({
                    "jsonrpc": "2.0", "id": frame["id"],
                    "result": {
                        "sessionId": sid,
                        "models": {
                            "currentModelId": "grok-4",
                            "availableModels": [{"modelId": "grok-4", "name": "Grok 4"}]
                        }
                    }
                });
                let _ = events_tx
                    .send(ProcEvent::Line(Line::Text(reply.to_string())))
                    .await;
                continue;
            }
            let _ = outbound_tx.send(frame).await;
        }
    });

    let stops = Arc::new(Mutex::new(Vec::new()));
    let stop_log = stops.clone();
    let spawned = Arc::new(Mutex::new(Some((stdin_tx, events_rx))));
    let spawner: session::Spawner = Arc::new(move || {
        let (writer, events) = crate::lock(&spawned).take().expect("spawns once");
        let stops = stop_log.clone();
        Ok(session::Spawned {
            profile_mcp_log: None,
            writer: writer.into(),
            events,
            stop: Box::new(move |kind| {
                Box::pin(async move {
                    crate::lock(&stops).push(kind);
                })
            }),
        })
    });
    let config = Config {
        flush_interval: None,
        finalize_debounce: session::FINALIZE_DEBOUNCE,
        #[cfg(feature = "fixture-replay")]
        deferred_finalize_gate: None,
        flavor: &crate::flavor::GROK,
        instance_id: "grok".into(),
        provider_session_id: "s-grok-kill".into(),
        cwd: "/workspace".into(),
        policy: json!({"runtimeMode": "approval-required", "interactionMode": "default"}),
        runtime_mode: "approval-required".into(),
        effort: None,
        model: "grok-4".into(),
        mcp_servers: Vec::new(),
        client_version: "0.0.0".into(),
        self_command: "/conn-server".into(),
        attachments_dir: None,
        auth_method: None,
        profile: None,
        app_data: None,
        skill_cli: None,
        default_model: None,
        observer: None,
        tool_results: None,
    };
    let (tx, mut rx) = mpsc::channel::<ProviderEvent>(1);
    let tx_probe = tx.clone();
    let (session, _) = AcpSession::open(config, spawner, Box::new(FixedEnv::default()), tx)
        .await
        .expect("open grok session");
    let session = Arc::new(session);
    let provider_thread = session
        .ensure_thread(EnsureThreadInput {
            thread_id: "thread-grok-kill".into(),
            title: None,
            model_selection: from_json(json!({
                "provider": "grok",
                "model": "grok-4",
                "instanceId": "grok"
            }))
            .unwrap(),
            runtime_policy: from_json(json!({
                "runtimeMode": "approval-required",
                "interactionMode": "default"
            }))
            .unwrap(),
            existing_provider_thread: None,
        })
        .await
        .expect("ensure_thread");

    let fixture = antigravity_turn_with_thinking_level();
    let mut raw = fixture["calls"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["method"] == "startTurn")
        .unwrap()["input"]
        .clone();
    raw["providerThread"] = conn_contract::to_json(&provider_thread);
    raw["message"]["text"] = json!("run command");
    raw["message"]["attachments"] = json!([]);
    raw["modelSelection"] = json!({
        "provider": "grok",
        "model": "grok-4",
        "instanceId": "grok"
    });
    raw["runtimePolicy"] =
        json!({"runtimeMode": "approval-required", "interactionMode": "default"});
    let start_session = session.clone();
    let start_task = tokio::spawn(async move {
        start_session
            .start_turn(crate::testing::turn_input(&raw))
            .await
    });
    let mut turn_id: Option<String> = None;
    while !start_task.is_finished() {
        tokio::select! {
            Some(ev) = rx.recv() => {
                let v = serde_json::to_value(&ev).unwrap();
                if turn_id.is_none() {
                    turn_id = v["providerTurn"]["id"].as_str().map(str::to_owned);
                }
            }
            () = tokio::task::yield_now() => {}
        }
    }
    start_task.await.unwrap().expect("start_turn");
    while let Ok(ev) = rx.try_recv() {
        let v = serde_json::to_value(&ev).unwrap();
        if turn_id.is_none() {
            turn_id = v["providerTurn"]["id"].as_str().map(str::to_owned);
        }
    }
    let _p1 = outbound_rx.recv().await.expect("p1");
    let turn_id = turn_id.expect("turn_id");

    // Emit a permission request so `KillProcessGroup` interrupt has both a permission-cancel reply
    // and 3 cancellation events.
    agent_inbound
        .send(ProcEvent::Line(Line::Text(
            json!({
                "jsonrpc": "2.0",
                "id": 999,
                "method": "session/request_permission",
                "params": {
                    "sessionId": session_id,
                    "toolCall": {
                        "toolCallId": "perm-grok-1",
                        "title": "Run shell command",
                        "kind": "execute",
                        "status": "pending"
                    },
                    "options": [
                        {"optionId": "allow", "name": "Allow once", "kind": "allow_once"},
                        {"optionId": "reject", "name": "Reject", "kind": "reject_once"}
                    ]
                }
            })
            .to_string(),
        )))
        .await
        .unwrap();
    drain_session_inbound_with_rx(&agent_inbound, &session, &mut rx).await;

    // Fill the 1-slot ProviderEvent channel so `events.send().await` blocks!
    agent_inbound
        .send(ProcEvent::Line(Line::Text(
            json!({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": session_id,
                    "update": {
                        "sessionUpdate": "session_info_update",
                        "title": "fill-grok-slot"
                    }
                }
            })
            .to_string(),
        )))
        .await
        .unwrap();
    wait_for_condition("grok event channel full", || tx_probe.capacity() == 0).await;
    assert_eq!(tx_probe.capacity(), 0);

    // Call `interrupt_turn` (`StopStyle::KillProcessGroup`): both the permission-cancel reply AND
    // `StopKind::Terminate` MUST fire immediately while the event channel is still 100% full!
    let int_session = session.clone();
    let int_task = tokio::spawn(async move {
        int_session
            .interrupt_turn(conn_provider::InterruptInput {
                provider_thread,
                provider_turn_id: turn_id.into(),
            })
            .await
    });

    let wire = tokio::time::timeout(Duration::from_secs(1), outbound_rx.recv())
        .await
        .expect("permission-cancel reply must be sent while event channel is full")
        .expect("wire reply");
    assert_eq!(wire["id"], 999);
    assert_eq!(wire["result"]["outcome"]["outcome"], "cancelled");
    wait_for_condition("KillProcessGroup StopKind::Terminate", || {
        !crate::lock(&stops).is_empty()
    })
    .await;
    assert_eq!(
        *crate::lock(&stops),
        vec![session::StopKind::Terminate],
        "KillProcessGroup must stop the process group immediately while event channel is full"
    );
    assert_eq!(tx_probe.capacity(), 0);

    // Drain `rx` and verify all 3 cancellation events arrive strictly before `turn.terminal`.
    let mut drained = Vec::new();
    while !int_task.is_finished() {
        tokio::select! {
            Some(ev) = rx.recv() => {
                drained.push(serde_json::to_value(&ev).unwrap());
            }
            () = tokio::task::yield_now() => {}
        }
    }
    int_task.await.unwrap().expect("interrupt_turn");
    while let Ok(ev) = rx.try_recv() {
        drained.push(serde_json::to_value(&ev).unwrap());
    }

    let terminals: Vec<(usize, &Value)> = drained
        .iter()
        .enumerate()
        .filter(|(_, e)| e["type"] == "turn.terminal")
        .collect();
    assert_eq!(terminals.len(), 1, "{drained:?}");
    let (terminal_idx, terminal_ev) = terminals[0];
    assert_eq!(terminal_ev["status"], "interrupted");
    let cancelled_rr = drained
        .iter()
        .position(|e| {
            e["type"] == "runtime_request.updated" && e["runtimeRequest"]["status"] == "cancelled"
        })
        .expect("cancelled runtime_request");
    let cancelled_node = drained
        .iter()
        .position(|e| e["type"] == "node.updated" && e["node"]["status"] == "cancelled")
        .expect("cancelled node");
    let cancelled_item = drained
        .iter()
        .position(|e| e["type"] == "turn_item.updated" && e["turnItem"]["status"] == "cancelled")
        .expect("cancelled item");
    assert!(
        cancelled_rr < terminal_idx
            && cancelled_node < terminal_idx
            && cancelled_item < terminal_idx,
        "all 3 permission-cancellation events must precede turn.terminal: {drained:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn antigravity_stalled_wire_cancel_defers_cancellation_events_until_cancel_sent() {
    use conn_provider_support::lines::Line;
    use conn_provider_support::process::ProcEvent;

    for grace_mode in [true, false] {
        // 1-slot writer channel so `interrupt_turn` stalls on the permission-cancel reply BEFORE
        // `session/cancel` is sent.
        let (stdin_tx, stdin_rx) = mpsc::channel::<String>(1);
        let (events_tx, events_rx) = mpsc::channel::<ProcEvent>(64);
        let session_id = "agy-defer-cancel-events".to_owned();
        let sid_handshake = session_id.clone();
        let events_handshake = events_tx.clone();
        let stdin_rx_holder = Arc::new(tokio::sync::Mutex::new(Some(stdin_rx)));
        let handshake_rx = stdin_rx_holder.clone();

        let handshake = tokio::spawn(async move {
            let mut rx = handshake_rx.lock().await.take().unwrap();
            let mut initialized = false;
            let mut created = false;
            while !(initialized && created) {
                let Some(raw) = rx.recv().await else { break };
                let Ok(frame) = serde_json::from_str::<Value>(&raw) else {
                    continue;
                };
                if !initialized && frame["method"] == "initialize" {
                    initialized = true;
                    let reply = json!({
                        "jsonrpc": "2.0", "id": frame["id"],
                        "result": {
                            "protocolVersion": 1,
                            "agentInfo": {"name": "Antigravity ACP Server", "version": "1.5.20"},
                            "agentCapabilities": {"loadSession": true, "promptCapabilities": {"image": true}}
                        }
                    });
                    let _ = events_handshake
                        .send(ProcEvent::Line(Line::Text(reply.to_string())))
                        .await;
                } else if frame["method"] == "authenticate" {
                    let reply = json!({"jsonrpc": "2.0", "id": frame["id"], "result": {}});
                    let _ = events_handshake
                        .send(ProcEvent::Line(Line::Text(reply.to_string())))
                        .await;
                } else if !created && frame["method"] == "session/new" {
                    created = true;
                    let reply = json!({
                        "jsonrpc": "2.0", "id": frame["id"],
                        "result": {
                            "sessionId": sid_handshake,
                            "modes": {"currentModeId": "default", "availableModes": [{"id": "default", "name": "Default"}]},
                            "configOptions": [{
                                "id": "model", "name": "Model", "category": "model", "type": "select",
                                "currentValue": "gemini-4-neon",
                                "options": [{"value": "gemini-4-neon", "name": "Gemini 4 Neon"}]
                            }]
                        }
                    });
                    let _ = events_handshake
                        .send(ProcEvent::Line(Line::Text(reply.to_string())))
                        .await;
                }
            }
            rx
        });

        let writer_clone = stdin_tx.clone();
        let spawned = Arc::new(Mutex::new(Some((stdin_tx, events_rx))));
        let spawner: session::Spawner = Arc::new(move || {
            let (writer, events) = crate::lock(&spawned).take().expect("spawns once");
            Ok(session::Spawned {
                profile_mcp_log: None,
                writer: writer.into(),
                events,
                stop: Box::new(|_| Box::pin(async {})),
            })
        });
        let config = Config {
            flush_interval: None,
            finalize_debounce: session::FINALIZE_DEBOUNCE,
            #[cfg(feature = "fixture-replay")]
            deferred_finalize_gate: None,
            flavor: &crate::antigravity::ANTIGRAVITY,
            instance_id: "antigravity".into(),
            provider_session_id: "s-defer-cancel".into(),
            cwd: "/workspace".into(),
            policy: json!({"runtimeMode": "full-access", "interactionMode": "default"}),
            runtime_mode: "full-access".into(),
            effort: None,
            model: "gemini-4-neon".into(),
            mcp_servers: Vec::new(),
            client_version: "0.0.0".into(),
            self_command: "/conn-server".into(),
            attachments_dir: None,
            auth_method: None,
            profile: None,
            app_data: None,
            skill_cli: None,
            default_model: None,
            observer: None,
            tool_results: None,
        };
        let (tx, mut rx) = mpsc::channel::<ProviderEvent>(session::EVENT_CAPACITY);
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = events.clone();
        tokio::spawn(async move {
            while let Some(event) = rx.recv().await {
                crate::lock(&sink).push(serde_json::to_value(&event).unwrap());
            }
        });
        let (session, _) = AcpSession::open(config, spawner, Box::new(FixedEnv::default()), tx)
            .await
            .expect("open session");
        let session = Arc::new(session);
        let mut stdin_rx = handshake.await.unwrap();
        let provider_thread = session
            .ensure_thread(EnsureThreadInput {
                thread_id: "thread-dc".into(),
                title: None,
                model_selection: from_json(json!({
                    "provider": "antigravity",
                    "model": "gemini-4-neon",
                    "instanceId": "antigravity"
                }))
                .unwrap(),
                runtime_policy: from_json(json!({
                    "runtimeMode": "full-access",
                    "interactionMode": "default"
                }))
                .unwrap(),
                existing_provider_thread: None,
            })
            .await
            .expect("ensure_thread");

        let fixture = antigravity_turn_with_thinking_level();
        let mut raw = fixture["calls"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["method"] == "startTurn")
            .unwrap()["input"]
            .clone();
        raw["providerThread"] = conn_contract::to_json(&provider_thread);
        raw["message"]["text"] = json!("initial");
        raw["message"]["attachments"] = json!([]);
        raw["modelSelection"] = json!({
            "provider": "antigravity",
            "model": "gemini-4-neon",
            "instanceId": "antigravity"
        });
        session
            .start_turn(crate::testing::turn_input(&raw))
            .await
            .expect("start_turn");
        let p1: Value = serde_json::from_str(&stdin_rx.recv().await.unwrap()).unwrap();
        wait_for_condition("stalled-wire providerTurn id", || {
            crate::lock(&events)
                .iter()
                .any(|e| e["providerTurn"]["id"].as_str().is_some())
        })
        .await;
        let turn_id = crate::lock(&events)
            .iter()
            .find_map(|e| e["providerTurn"]["id"].as_str().map(str::to_owned))
            .expect("turn_id");

        events_tx
            .send(ProcEvent::Line(Line::Text(
                json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {
                        "sessionId": session_id,
                        "update": {
                            "sessionUpdate": "agent_thought_chunk",
                            "content": {"type": "text", "text": "thinking"}
                        }
                    }
                })
                .to_string(),
            )))
            .await
            .unwrap();
        drain_session_inbound(&events_tx, &session).await;

        if grace_mode {
            // Steer and settle steer before p1 -> enters 2s grace hold with p1 still in flight.
            let s_session = session.clone();
            let s_input = conn_provider::SteerInput {
                thread_id: "thread-dc".into(),
                run_id: "run-1".into(),
                provider_thread: provider_thread.clone(),
                provider_turn_id: turn_id.clone().into(),
                message: conn_provider::TurnMessage {
                    created_by: conn_contract::OrchestrationV2Actor::User,
                    creation_source: conn_contract::OrchestrationV2CreationSource::Web,
                    scheduled_task_id: None,
                    sender_thread_id: None,
                    message_id: "s1".into(),
                    text: "steer".into(),
                    attachments: Vec::new(),
                },
                model_selection: None,
                app_context: Vec::new(),
            };
            let s_task = tokio::spawn(async move { s_session.steer_turn(s_input).await });
            let p2: Value = serde_json::from_str(&stdin_rx.recv().await.unwrap()).unwrap();
            events_tx
                .send(ProcEvent::Line(Line::Text(
                    json!({
                        "jsonrpc": "2.0",
                        "id": p2["id"],
                        "result": {
                            "stopReason": "end_turn",
                            "usage": {"inputTokens": 40, "outputTokens": 10}
                        }
                    })
                    .to_string(),
                )))
                .await
                .unwrap();
            assert!(s_task.await.unwrap().is_ok());
            drain_session_inbound(&events_tx, &session).await;
        }

        // Send a permission request so `interrupt_turn` has both a permission-cancel reply and
        // `session/cancel` to write.
        events_tx
            .send(ProcEvent::Line(Line::Text(
                json!({
                    "jsonrpc": "2.0",
                    "id": 999,
                    "method": "session/request_permission",
                    "params": {
                        "sessionId": session_id,
                        "toolCall": {
                            "toolCallId": "perm-defer-1",
                            "title": "Run shell command",
                            "kind": "execute",
                            "status": "pending"
                        },
                        "options": [
                            {"optionId": "allow", "name": "Allow once", "kind": "allow_once"},
                            {"optionId": "reject", "name": "Reject", "kind": "reject_once"}
                        ]
                    }
                })
                .to_string(),
            )))
            .await
            .unwrap();
        drain_session_inbound(&events_tx, &session).await;
        wait_for_condition("permission runtime_request.updated", || {
            crate::lock(&events)
                .iter()
                .any(|e| e["type"] == "runtime_request.updated")
        })
        .await;
        assert!(
            crate::lock(&events)
                .iter()
                .any(|e| e["type"] == "runtime_request.updated"),
            "permission request must be registered before calling interrupt_turn"
        );

        // Fill the 1-slot writer so `interrupt_turn` blocks on the permission-cancel reply BEFORE
        // `session/cancel` is written.
        writer_clone.send("blocker".to_owned()).await.unwrap();
        let int_session = session.clone();
        let int_turn_id = turn_id.clone();
        let int_task = tokio::spawn(async move {
            int_session
                .interrupt_turn(conn_provider::InterruptInput {
                    provider_thread,
                    provider_turn_id: int_turn_id.into(),
                })
                .await
        });
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        assert!(!int_task.is_finished());

        if grace_mode {
            // (a) Grace path: late superseded reply for p1 arrives while `session/cancel` has NOT
            // been sent yet. Usage must be recorded, but neither cancellation events nor
            // `turn.terminal` may be emitted until `session/cancel` is sent!
            events_tx
                .send(ProcEvent::Line(Line::Text(
                    json!({
                        "jsonrpc": "2.0",
                        "id": p1["id"],
                        "result": {
                            "stopReason": "end_turn",
                            "usage": {"inputTokens": 30, "outputTokens": 5}
                        }
                    })
                    .to_string(),
                )))
                .await
                .unwrap();
            drain_session_inbound(&events_tx, &session).await;

            let mid_events = crate::lock(&events).clone();
            assert!(
                mid_events.iter().all(|e| e["type"] != "turn.terminal"),
                "late superseded reply must not emit turn.terminal before session/cancel is sent: {mid_events:?}"
            );
            assert!(
                mid_events
                    .iter()
                    .all(|e| e["runtimeRequest"]["status"] != "cancelled"),
                "late superseded reply must not emit permission cancellation events before session/cancel is sent: {mid_events:?}"
            );

            // Unblock writer: permission-cancel reply + session/cancel go out, then flush runs.
            assert_eq!(stdin_rx.recv().await.as_deref(), Some("blocker"));
            let reply: Value = serde_json::from_str(&stdin_rx.recv().await.unwrap()).unwrap();
            assert_eq!(reply["id"], 999, "unexpected first wire frame: {reply}");
            let cancel: Value = serde_json::from_str(&stdin_rx.recv().await.unwrap()).unwrap();
            assert_eq!(cancel["method"], "session/cancel");
            int_task.await.unwrap().expect("interrupt_turn");
            wait_for_condition("grace interrupt turn.terminal", || {
                crate::lock(&events)
                    .iter()
                    .any(|e| e["type"] == "turn.terminal")
            })
            .await;

            let final_events = crate::lock(&events).clone();
            let terminal_idx = final_events
                .iter()
                .position(|e| e["type"] == "turn.terminal")
                .expect("expected turn.terminal");
            assert_eq!(final_events[terminal_idx]["status"], "interrupted");
            let cancelled_rr = final_events
                .iter()
                .position(|e| {
                    e["type"] == "runtime_request.updated"
                        && e["runtimeRequest"]["status"] == "cancelled"
                })
                .expect("cancelled runtime_request");
            assert!(cancelled_rr < terminal_idx);
            let usage = final_events
                .iter()
                .rfind(|e| {
                    e["type"] == "provider_turn.updated"
                        && e["providerTurn"]["status"] == "interrupted"
                })
                .and_then(|e| e["providerTurn"].get("turnTokenUsage"))
                .cloned()
                .expect("merged late usage on interrupted turn");
            assert_eq!(usage["inputTokens"], 70);
            assert_eq!(usage["outputTokens"], 15);
            assert_eq!(usage["usageStatus"], "partial");
        } else {
            // (b) Non-grace path: a concurrent root `session/update` arrives while `session/cancel`
            // has NOT been sent yet. Its own event delivers, while stashed permission-cancellation
            // events MUST NOT be published ahead of `session/cancel`!
            events_tx
                .send(ProcEvent::Line(Line::Text(
                    json!({
                        "jsonrpc": "2.0",
                        "method": "session/update",
                        "params": {
                            "sessionId": session_id,
                            "update": {
                                "sessionUpdate": "session_info_update",
                                "title": "concurrent-during-cancel"
                            }
                        }
                    })
                    .to_string(),
                )))
                .await
                .unwrap();
            drain_session_inbound(&events_tx, &session).await;
            wait_for_condition("concurrent-during-cancel event", || {
                crate::lock(&events)
                    .iter()
                    .any(|e| e.to_string().contains("concurrent-during-cancel"))
            })
            .await;

            let mid_events = crate::lock(&events).clone();
            assert!(
                mid_events
                    .iter()
                    .all(|e| e["runtimeRequest"]["status"] != "cancelled"),
                "concurrent deliver() must not publish cancellation events before session/cancel is sent: {mid_events:?}"
            );

            // Unblock writer: permission-cancel reply + session/cancel go out -> cancellation
            // events publish now, before the agent's cancelled prompt reply settles `turn.terminal`.
            assert_eq!(stdin_rx.recv().await.as_deref(), Some("blocker"));
            let reply: Value = serde_json::from_str(&stdin_rx.recv().await.unwrap()).unwrap();
            assert_eq!(reply["id"], 999, "unexpected first wire frame: {reply}");
            let cancel: Value = serde_json::from_str(&stdin_rx.recv().await.unwrap()).unwrap();
            assert_eq!(cancel["method"], "session/cancel");
            wait_for_condition("cancelled runtime_request after session/cancel", || {
                crate::lock(&events)
                    .iter()
                    .any(|e| e["runtimeRequest"]["status"] == "cancelled")
            })
            .await;

            // Agent replies cancelled to p1 -> `turn.terminal` arrives strictly after cancellations.
            events_tx
                .send(ProcEvent::Line(Line::Text(
                    json!({"jsonrpc": "2.0", "id": p1["id"], "result": {"stopReason": "cancelled"}})
                        .to_string(),
                )))
                .await
                .unwrap();
            int_task.await.unwrap().expect("interrupt_turn");
            wait_for_condition("non-grace interrupt turn.terminal", || {
                crate::lock(&events)
                    .iter()
                    .any(|e| e["type"] == "turn.terminal")
            })
            .await;

            let final_events = crate::lock(&events).clone();
            let terminal_idx = final_events
                .iter()
                .position(|e| e["type"] == "turn.terminal")
                .expect("expected turn.terminal");
            assert_eq!(final_events[terminal_idx]["status"], "interrupted");
            let cancelled_rr = final_events
                .iter()
                .position(|e| {
                    e["type"] == "runtime_request.updated"
                        && e["runtimeRequest"]["status"] == "cancelled"
                })
                .expect("cancelled runtime_request");
            assert!(cancelled_rr < terminal_idx);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn antigravity_dropping_interrupt_future_still_completes_cancel_and_settlement() {
    use conn_provider_support::lines::Line;
    use conn_provider_support::process::ProcEvent;

    for grace_mode in [true, false] {
        // 1-slot writer channel so the owner task stalls on wire writes while the caller drops
        // the `interrupt_turn` future.
        let (stdin_tx, stdin_rx) = mpsc::channel::<String>(1);
        let (events_tx, events_rx) = mpsc::channel::<ProcEvent>(64);
        let session_id = "agy-drop-interrupt-future".to_owned();
        let sid_handshake = session_id.clone();
        let events_handshake = events_tx.clone();
        let stdin_rx_holder = Arc::new(tokio::sync::Mutex::new(Some(stdin_rx)));
        let handshake_rx = stdin_rx_holder.clone();

        let handshake = tokio::spawn(async move {
            let mut rx = handshake_rx.lock().await.take().unwrap();
            let mut initialized = false;
            let mut created = false;
            while !(initialized && created) {
                let Some(raw) = rx.recv().await else { break };
                let Ok(frame) = serde_json::from_str::<Value>(&raw) else {
                    continue;
                };
                if !initialized && frame["method"] == "initialize" {
                    initialized = true;
                    let reply = json!({
                        "jsonrpc": "2.0", "id": frame["id"],
                        "result": {
                            "protocolVersion": 1,
                            "agentInfo": {"name": "Antigravity ACP Server", "version": "1.5.20"},
                            "agentCapabilities": {"loadSession": true, "promptCapabilities": {"image": true}}
                        }
                    });
                    let _ = events_handshake
                        .send(ProcEvent::Line(Line::Text(reply.to_string())))
                        .await;
                } else if frame["method"] == "authenticate" {
                    let reply = json!({"jsonrpc": "2.0", "id": frame["id"], "result": {}});
                    let _ = events_handshake
                        .send(ProcEvent::Line(Line::Text(reply.to_string())))
                        .await;
                } else if !created && frame["method"] == "session/new" {
                    created = true;
                    let reply = json!({
                        "jsonrpc": "2.0", "id": frame["id"],
                        "result": {
                            "sessionId": sid_handshake,
                            "modes": {"currentModeId": "default", "availableModes": [{"id": "default", "name": "Default"}]},
                            "configOptions": [{
                                "id": "model", "name": "Model", "category": "model", "type": "select",
                                "currentValue": "gemini-4-neon",
                                "options": [{"value": "gemini-4-neon", "name": "Gemini 4 Neon"}]
                            }]
                        }
                    });
                    let _ = events_handshake
                        .send(ProcEvent::Line(Line::Text(reply.to_string())))
                        .await;
                }
            }
            rx
        });

        let writer_clone = stdin_tx.clone();
        let spawned = Arc::new(Mutex::new(Some((stdin_tx, events_rx))));
        let spawner: session::Spawner = Arc::new(move || {
            let (writer, events) = crate::lock(&spawned).take().expect("spawns once");
            Ok(session::Spawned {
                profile_mcp_log: None,
                writer: writer.into(),
                events,
                stop: Box::new(|_| Box::pin(async {})),
            })
        });
        let config = Config {
            flush_interval: None,
            finalize_debounce: session::FINALIZE_DEBOUNCE,
            #[cfg(feature = "fixture-replay")]
            deferred_finalize_gate: None,
            flavor: &crate::antigravity::ANTIGRAVITY,
            instance_id: "antigravity".into(),
            provider_session_id: "s-drop-int".into(),
            cwd: "/workspace".into(),
            policy: json!({"runtimeMode": "full-access", "interactionMode": "default"}),
            runtime_mode: "full-access".into(),
            effort: None,
            model: "gemini-4-neon".into(),
            mcp_servers: Vec::new(),
            client_version: "0.0.0".into(),
            self_command: "/conn-server".into(),
            attachments_dir: None,
            auth_method: None,
            profile: None,
            app_data: None,
            skill_cli: None,
            default_model: None,
            observer: None,
            tool_results: None,
        };
        let (tx, mut rx) = mpsc::channel::<ProviderEvent>(session::EVENT_CAPACITY);
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = events.clone();
        tokio::spawn(async move {
            while let Some(event) = rx.recv().await {
                crate::lock(&sink).push(serde_json::to_value(&event).unwrap());
            }
        });
        let (session, _) = AcpSession::open(config, spawner, Box::new(FixedEnv::default()), tx)
            .await
            .expect("open session");
        let session = Arc::new(session);
        let mut stdin_rx = handshake.await.unwrap();
        let provider_thread = session
            .ensure_thread(EnsureThreadInput {
                thread_id: "thread-drop-int".into(),
                title: None,
                model_selection: from_json(json!({
                    "provider": "antigravity",
                    "model": "gemini-4-neon",
                    "instanceId": "antigravity"
                }))
                .unwrap(),
                runtime_policy: from_json(json!({
                    "runtimeMode": "full-access",
                    "interactionMode": "default"
                }))
                .unwrap(),
                existing_provider_thread: None,
            })
            .await
            .expect("ensure_thread");

        let fixture = antigravity_turn_with_thinking_level();
        let mut raw = fixture["calls"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["method"] == "startTurn")
            .unwrap()["input"]
            .clone();
        raw["providerThread"] = conn_contract::to_json(&provider_thread);
        raw["message"]["text"] = json!("initial");
        raw["message"]["attachments"] = json!([]);
        raw["modelSelection"] = json!({
            "provider": "antigravity",
            "model": "gemini-4-neon",
            "instanceId": "antigravity"
        });
        session
            .start_turn(crate::testing::turn_input(&raw))
            .await
            .expect("start_turn");
        let p1: Value = serde_json::from_str(&stdin_rx.recv().await.unwrap()).unwrap();
        wait_for_condition("drop-interrupt providerTurn id", || {
            crate::lock(&events)
                .iter()
                .any(|e| e["providerTurn"]["id"].as_str().is_some())
        })
        .await;
        let turn_id = crate::lock(&events)
            .iter()
            .find_map(|e| e["providerTurn"]["id"].as_str().map(str::to_owned))
            .expect("turn_id");

        events_tx
            .send(ProcEvent::Line(Line::Text(
                json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {
                        "sessionId": session_id,
                        "update": {
                            "sessionUpdate": "agent_thought_chunk",
                            "content": {"type": "text", "text": "thinking"}
                        }
                    }
                })
                .to_string(),
            )))
            .await
            .unwrap();
        drain_session_inbound(&events_tx, &session).await;

        if grace_mode {
            let s_session = session.clone();
            let s_input = conn_provider::SteerInput {
                thread_id: "thread-drop-int".into(),
                run_id: "run-1".into(),
                provider_thread: provider_thread.clone(),
                provider_turn_id: turn_id.clone().into(),
                message: conn_provider::TurnMessage {
                    created_by: conn_contract::OrchestrationV2Actor::User,
                    creation_source: conn_contract::OrchestrationV2CreationSource::Web,
                    scheduled_task_id: None,
                    sender_thread_id: None,
                    message_id: "s1".into(),
                    text: "steer".into(),
                    attachments: Vec::new(),
                },
                model_selection: None,
                app_context: Vec::new(),
            };
            let s_task = tokio::spawn(async move { s_session.steer_turn(s_input).await });
            let p2: Value = serde_json::from_str(&stdin_rx.recv().await.unwrap()).unwrap();
            events_tx
                .send(ProcEvent::Line(Line::Text(
                    json!({"jsonrpc": "2.0", "id": p2["id"], "result": {"stopReason": "end_turn"}})
                        .to_string(),
                )))
                .await
                .unwrap();
            assert!(s_task.await.unwrap().is_ok());
            drain_session_inbound(&events_tx, &session).await;
        }

        events_tx
            .send(ProcEvent::Line(Line::Text(
                json!({
                    "jsonrpc": "2.0",
                    "id": 999,
                    "method": "session/request_permission",
                    "params": {
                        "sessionId": session_id,
                        "toolCall": {
                            "toolCallId": "perm-drop-1",
                            "title": "Run shell command",
                            "kind": "execute",
                            "status": "pending"
                        },
                        "options": [
                            {"optionId": "allow", "name": "Allow once", "kind": "allow_once"},
                            {"optionId": "reject", "name": "Reject", "kind": "reject_once"}
                        ]
                    }
                })
                .to_string(),
            )))
            .await
            .unwrap();
        drain_session_inbound(&events_tx, &session).await;
        wait_for_condition("drop-interrupt permission runtime_request.updated", || {
            crate::lock(&events)
                .iter()
                .any(|e| e["type"] == "runtime_request.updated")
        })
        .await;

        // Fill the 1-slot writer, spawn `interrupt_turn`, then ABORT the caller's future!
        writer_clone.send("blocker".to_owned()).await.unwrap();
        let int_session = session.clone();
        let int_task = tokio::spawn(async move {
            int_session
                .interrupt_turn(conn_provider::InterruptInput {
                    provider_thread,
                    provider_turn_id: turn_id.into(),
                })
                .await
        });
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        assert!(!int_task.is_finished());
        int_task.abort();
        let _ = int_task.await;

        // While the writer is still stalled, a concurrent update (non-grace) or late superseded
        // reply (grace) must NOT prematurely publish cancellation events even though the caller
        // dropped its `interrupt_turn` future!
        if grace_mode {
            events_tx
                .send(ProcEvent::Line(Line::Text(
                    json!({"jsonrpc": "2.0", "id": p1["id"], "result": {"stopReason": "end_turn"}})
                        .to_string(),
                )))
                .await
                .unwrap();
            drain_session_inbound(&events_tx, &session).await;
        } else {
            events_tx
                .send(ProcEvent::Line(Line::Text(
                    json!({
                        "jsonrpc": "2.0",
                        "method": "session/update",
                        "params": {
                            "sessionId": session_id,
                            "update": {
                                "sessionUpdate": "session_info_update",
                                "title": "after-caller-drop"
                            }
                        }
                    })
                    .to_string(),
                )))
                .await
                .unwrap();
            drain_session_inbound(&events_tx, &session).await;
            wait_for_condition("after-caller-drop event", || {
                crate::lock(&events)
                    .iter()
                    .any(|e| e.to_string().contains("after-caller-drop"))
            })
            .await;
        }
        assert!(
            crate::lock(&events)
                .iter()
                .all(|e| e["runtimeRequest"]["status"] != "cancelled"),
            "dropping interrupt_turn caller must not release SendingGuard or emit cancellations before session/cancel: grace_mode={grace_mode}"
        );

        // Unblock the writer: the detached owner task still writes BOTH wire frames and completes
        // settlement cleanly!
        assert_eq!(stdin_rx.recv().await.as_deref(), Some("blocker"));
        let reply: Value = serde_json::from_str(&stdin_rx.recv().await.unwrap()).unwrap();
        assert_eq!(reply["id"], 999);
        assert_eq!(reply["result"]["outcome"]["outcome"], "cancelled");
        let cancel: Value = serde_json::from_str(&stdin_rx.recv().await.unwrap()).unwrap();
        assert_eq!(cancel["method"], "session/cancel");

        if !grace_mode {
            wait_for_condition("cancelled runtime_request after unblock", || {
                crate::lock(&events)
                    .iter()
                    .any(|e| e["runtimeRequest"]["status"] == "cancelled")
            })
            .await;
            events_tx
                .send(ProcEvent::Line(Line::Text(
                    json!({"jsonrpc": "2.0", "id": p1["id"], "result": {"stopReason": "cancelled"}})
                        .to_string(),
                )))
                .await
                .unwrap();
            drain_session_inbound(&events_tx, &session).await;
        }
        wait_for_condition("detached cancel owner turn.terminal", || {
            crate::lock(&events)
                .iter()
                .any(|e| e["type"] == "turn.terminal")
        })
        .await;
        assert!(
            !session.has_turn().await,
            "detached cancel owner must settle turn even after caller dropped future (grace_mode={grace_mode})"
        );
        let final_events = crate::lock(&events).clone();
        let terminal_idx = final_events
            .iter()
            .position(|e| e["type"] == "turn.terminal")
            .expect("expected turn.terminal");
        assert_eq!(final_events[terminal_idx]["status"], "interrupted");
        let cancelled_rr = final_events
            .iter()
            .position(|e| {
                e["type"] == "runtime_request.updated"
                    && e["runtimeRequest"]["status"] == "cancelled"
            })
            .expect("cancelled runtime_request");
        assert!(cancelled_rr < terminal_idx);
    }
}

#[tokio::test(start_paused = true)]
async fn antigravity_cancel_events_wait_for_stdin_flush_ack_not_just_channel_enqueue() {
    use conn_provider_support::lines::Line;
    use conn_provider_support::process::{ProcEvent, StdinWrite, StdinWriter};

    for grace_mode in [true, false] {
        // Direct `StdinWrite` channel so the test controls exactly when `write_all + flush` acks!
        let (stdin_tx, mut stdin_rx) = mpsc::channel::<StdinWrite>(64);
        let (events_tx, events_rx) = mpsc::channel::<ProcEvent>(64);
        let session_id = "agy-flush-ack-cancel".to_owned();
        let sid_handshake = session_id.clone();
        let events_handshake = events_tx.clone();

        let handshake = tokio::spawn(async move {
            let mut initialized = false;
            let mut created = false;
            while !(initialized && created) {
                let Some(StdinWrite { line, flushed }) = stdin_rx.recv().await else {
                    break;
                };
                if let Some(ack) = flushed {
                    let _ = ack.send(true);
                }
                let Ok(frame) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if !initialized && frame["method"] == "initialize" {
                    initialized = true;
                    let reply = json!({
                        "jsonrpc": "2.0", "id": frame["id"],
                        "result": {
                            "protocolVersion": 1,
                            "agentInfo": {"name": "Antigravity ACP Server", "version": "1.5.20"},
                            "agentCapabilities": {"loadSession": true, "promptCapabilities": {"image": true}}
                        }
                    });
                    let _ = events_handshake
                        .send(ProcEvent::Line(Line::Text(reply.to_string())))
                        .await;
                } else if frame["method"] == "authenticate" {
                    let reply = json!({"jsonrpc": "2.0", "id": frame["id"], "result": {}});
                    let _ = events_handshake
                        .send(ProcEvent::Line(Line::Text(reply.to_string())))
                        .await;
                } else if !created && frame["method"] == "session/new" {
                    created = true;
                    let reply = json!({
                        "jsonrpc": "2.0", "id": frame["id"],
                        "result": {
                            "sessionId": sid_handshake,
                            "modes": {"currentModeId": "default", "availableModes": [{"id": "default", "name": "Default"}]},
                            "configOptions": [{
                                "id": "model", "name": "Model", "category": "model", "type": "select",
                                "currentValue": "gemini-4-neon",
                                "options": [{"value": "gemini-4-neon", "name": "Gemini 4 Neon"}]
                            }]
                        }
                    });
                    let _ = events_handshake
                        .send(ProcEvent::Line(Line::Text(reply.to_string())))
                        .await;
                }
            }
            stdin_rx
        });

        let spawned = Arc::new(Mutex::new(Some((
            StdinWriter::from_channel(stdin_tx),
            events_rx,
        ))));
        let spawner: session::Spawner = Arc::new(move || {
            let (writer, events) = crate::lock(&spawned).take().expect("spawns once");
            Ok(session::Spawned {
                profile_mcp_log: None,
                writer,
                events,
                stop: Box::new(|_| Box::pin(async {})),
            })
        });
        let config = Config {
            flush_interval: None,
            finalize_debounce: session::FINALIZE_DEBOUNCE,
            #[cfg(feature = "fixture-replay")]
            deferred_finalize_gate: None,
            flavor: &crate::antigravity::ANTIGRAVITY,
            instance_id: "antigravity".into(),
            provider_session_id: "s-flush-ack".into(),
            cwd: "/workspace".into(),
            policy: json!({"runtimeMode": "full-access", "interactionMode": "default"}),
            runtime_mode: "full-access".into(),
            effort: None,
            model: "gemini-4-neon".into(),
            mcp_servers: Vec::new(),
            client_version: "0.0.0".into(),
            self_command: "/conn-server".into(),
            attachments_dir: None,
            auth_method: None,
            profile: None,
            app_data: None,
            skill_cli: None,
            default_model: None,
            observer: None,
            tool_results: None,
        };
        let (tx, mut rx) = mpsc::channel::<ProviderEvent>(session::EVENT_CAPACITY);
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = events.clone();
        tokio::spawn(async move {
            while let Some(event) = rx.recv().await {
                crate::lock(&sink).push(serde_json::to_value(&event).unwrap());
            }
        });
        let (session, _) = AcpSession::open(config, spawner, Box::new(FixedEnv::default()), tx)
            .await
            .expect("open session");
        let session = Arc::new(session);
        let mut stdin_rx = handshake.await.unwrap();
        let provider_thread = session
            .ensure_thread(EnsureThreadInput {
                thread_id: "thread-flush-ack".into(),
                title: None,
                model_selection: from_json(json!({
                    "provider": "antigravity",
                    "model": "gemini-4-neon",
                    "instanceId": "antigravity"
                }))
                .unwrap(),
                runtime_policy: from_json(json!({
                    "runtimeMode": "full-access",
                    "interactionMode": "default"
                }))
                .unwrap(),
                existing_provider_thread: None,
            })
            .await
            .expect("ensure_thread");

        let fixture = antigravity_turn_with_thinking_level();
        let mut raw = fixture["calls"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["method"] == "startTurn")
            .unwrap()["input"]
            .clone();
        raw["providerThread"] = conn_contract::to_json(&provider_thread);
        raw["message"]["text"] = json!("initial");
        raw["message"]["attachments"] = json!([]);
        raw["modelSelection"] = json!({
            "provider": "antigravity",
            "model": "gemini-4-neon",
            "instanceId": "antigravity"
        });
        session
            .start_turn(crate::testing::turn_input(&raw))
            .await
            .expect("start_turn");
        let p1_write = stdin_rx.recv().await.unwrap();
        if let Some(ack) = p1_write.flushed {
            let _ = ack.send(true);
        }
        let p1: Value = serde_json::from_str(&p1_write.line).unwrap();
        wait_for_condition("flush-ack providerTurn id", || {
            crate::lock(&events)
                .iter()
                .any(|e| e["providerTurn"]["id"].as_str().is_some())
        })
        .await;
        let turn_id = crate::lock(&events)
            .iter()
            .find_map(|e| e["providerTurn"]["id"].as_str().map(str::to_owned))
            .expect("turn_id");

        events_tx
            .send(ProcEvent::Line(Line::Text(
                json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {
                        "sessionId": session_id,
                        "update": {
                            "sessionUpdate": "agent_thought_chunk",
                            "content": {"type": "text", "text": "thinking"}
                        }
                    }
                })
                .to_string(),
            )))
            .await
            .unwrap();
        drain_session_inbound(&events_tx, &session).await;

        if grace_mode {
            let s_session = session.clone();
            let s_input = conn_provider::SteerInput {
                thread_id: "thread-flush-ack".into(),
                run_id: "run-1".into(),
                provider_thread: provider_thread.clone(),
                provider_turn_id: turn_id.clone().into(),
                message: conn_provider::TurnMessage {
                    created_by: conn_contract::OrchestrationV2Actor::User,
                    creation_source: conn_contract::OrchestrationV2CreationSource::Web,
                    scheduled_task_id: None,
                    sender_thread_id: None,
                    message_id: "s1".into(),
                    text: "steer".into(),
                    attachments: Vec::new(),
                },
                model_selection: None,
                app_context: Vec::new(),
            };
            let s_task = tokio::spawn(async move { s_session.steer_turn(s_input).await });
            let p2_write = stdin_rx.recv().await.unwrap();
            if let Some(ack) = p2_write.flushed {
                let _ = ack.send(true);
            }
            let p2: Value = serde_json::from_str(&p2_write.line).unwrap();
            events_tx
                .send(ProcEvent::Line(Line::Text(
                    json!({"jsonrpc": "2.0", "id": p2["id"], "result": {"stopReason": "end_turn"}})
                        .to_string(),
                )))
                .await
                .unwrap();
            assert!(s_task.await.unwrap().is_ok());
            drain_session_inbound(&events_tx, &session).await;
        }

        events_tx
            .send(ProcEvent::Line(Line::Text(
                json!({
                    "jsonrpc": "2.0",
                    "id": 999,
                    "method": "session/request_permission",
                    "params": {
                        "sessionId": session_id,
                        "toolCall": {
                            "toolCallId": "perm-flush-1",
                            "title": "Run shell command",
                            "kind": "execute",
                            "status": "pending"
                        },
                        "options": [
                            {"optionId": "allow", "name": "Allow once", "kind": "allow_once"},
                            {"optionId": "reject", "name": "Reject", "kind": "reject_once"}
                        ]
                    }
                })
                .to_string(),
            )))
            .await
            .unwrap();
        drain_session_inbound(&events_tx, &session).await;
        wait_for_condition("flush-ack permission runtime_request.updated", || {
            crate::lock(&events)
                .iter()
                .any(|e| e["type"] == "runtime_request.updated")
        })
        .await;

        let int_session = session.clone();
        let int_task = tokio::spawn(async move {
            int_session
                .interrupt_turn(conn_provider::InterruptInput {
                    provider_thread,
                    provider_turn_id: turn_id.into(),
                })
                .await
        });

        // Receive permission-cancel reply and ack its flush -> `session/cancel` is sent next.
        let reply_write = stdin_rx.recv().await.unwrap();
        let reply_frame: Value = serde_json::from_str(&reply_write.line).unwrap();
        assert_eq!(reply_frame["id"], 999);
        let reply_ack = reply_write
            .flushed
            .expect("permission-cancel reply must request flush ack");
        reply_ack.send(true).unwrap();

        // Receive `session/cancel` from the writer channel, but DO NOT ack its flush yet!
        let cancel_write = stdin_rx.recv().await.unwrap();
        let cancel_frame: Value = serde_json::from_str(&cancel_write.line).unwrap();
        assert_eq!(cancel_frame["method"], "session/cancel");
        let cancel_ack = cancel_write
            .flushed
            .expect("session/cancel must request flush ack");

        // Even though `session/cancel` has already been enqueued and dequeued from the writer
        // channel, `write_all + flush` has NOT completed yet, so cancellation events MUST NOT be
        // published yet!
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert!(
            crate::lock(&events)
                .iter()
                .all(|e| e["runtimeRequest"]["status"] != "cancelled"),
            "cancellation events must wait for session/cancel stdin flush ack (grace_mode={grace_mode})"
        );
        assert!(
            crate::lock(&events)
                .iter()
                .all(|e| e["type"] != "turn.terminal"),
            "turn.terminal must wait for session/cancel stdin flush ack (grace_mode={grace_mode})"
        );

        // Now resolve the flush ack (simulating `stdin.write_all + flush` completing).
        cancel_ack.send(true).unwrap();
        if !grace_mode {
            wait_for_condition("cancelled runtime_request after flush ack", || {
                crate::lock(&events)
                    .iter()
                    .any(|e| e["runtimeRequest"]["status"] == "cancelled")
            })
            .await;
            events_tx
                .send(ProcEvent::Line(Line::Text(
                    json!({"jsonrpc": "2.0", "id": p1["id"], "result": {"stopReason": "cancelled"}})
                        .to_string(),
                )))
                .await
                .unwrap();
        }
        int_task.await.unwrap().expect("interrupt_turn");
        wait_for_condition("flush-ack turn.terminal", || {
            crate::lock(&events)
                .iter()
                .any(|e| e["type"] == "turn.terminal")
        })
        .await;

        let final_events = crate::lock(&events).clone();
        let terminal_idx = final_events
            .iter()
            .position(|e| e["type"] == "turn.terminal")
            .expect("expected turn.terminal");
        assert_eq!(final_events[terminal_idx]["status"], "interrupted");
        let cancelled_rr = final_events
            .iter()
            .position(|e| {
                e["type"] == "runtime_request.updated"
                    && e["runtimeRequest"]["status"] == "cancelled"
            })
            .expect("cancelled runtime_request");
        assert!(cancelled_rr < terminal_idx);
    }
}

#[tokio::test(start_paused = true)]
async fn grok_kill_process_group_bounds_wedged_permission_reply_flush_before_terminate() {
    use conn_provider_support::lines::Line;
    use conn_provider_support::process::{ProcEvent, StdinWrite, StdinWriter};

    let (stdin_tx, mut stdin_rx) = mpsc::channel::<StdinWrite>(64);
    let (events_tx, events_rx) = mpsc::channel::<ProcEvent>(64);
    let session_id = "grok-wedged-flush-kill".to_owned();
    let sid_handshake = session_id.clone();
    let events_handshake = events_tx.clone();

    let handshake = tokio::spawn(async move {
        let mut initialized = false;
        let mut created = false;
        while !(initialized && created) {
            let Some(StdinWrite { line, flushed }) = stdin_rx.recv().await else {
                break;
            };
            if let Some(ack) = flushed {
                let _ = ack.send(true);
            }
            let Ok(frame) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if !initialized && frame["method"] == "initialize" {
                initialized = true;
                let reply = json!({
                    "jsonrpc": "2.0", "id": frame["id"],
                    "result": {
                        "protocolVersion": 1,
                        "agentInfo": {"name": "grok", "version": "1.0.0"},
                        "agentCapabilities": {"loadSession": true, "promptCapabilities": {"image": true}}
                    }
                });
                let _ = events_handshake
                    .send(ProcEvent::Line(Line::Text(reply.to_string())))
                    .await;
            } else if !created && frame["method"] == "session/new" {
                created = true;
                let reply = json!({
                    "jsonrpc": "2.0", "id": frame["id"],
                    "result": {
                        "sessionId": sid_handshake,
                        "models": {
                            "currentModelId": "grok-4",
                            "availableModels": [{"modelId": "grok-4", "name": "Grok 4"}]
                        }
                    }
                });
                let _ = events_handshake
                    .send(ProcEvent::Line(Line::Text(reply.to_string())))
                    .await;
            }
        }
        stdin_rx
    });

    let stops = Arc::new(Mutex::new(Vec::new()));
    let stop_log = stops.clone();
    let spawned = Arc::new(Mutex::new(Some((
        StdinWriter::from_channel(stdin_tx),
        events_rx,
    ))));
    let spawner: session::Spawner = Arc::new(move || {
        let (writer, events) = crate::lock(&spawned).take().expect("spawns once");
        let stops = stop_log.clone();
        Ok(session::Spawned {
            profile_mcp_log: None,
            writer,
            events,
            stop: Box::new(move |kind| {
                Box::pin(async move {
                    crate::lock(&stops).push(kind);
                })
            }),
        })
    });
    let config = Config {
        flush_interval: None,
        finalize_debounce: session::FINALIZE_DEBOUNCE,
        #[cfg(feature = "fixture-replay")]
        deferred_finalize_gate: None,
        flavor: &crate::flavor::GROK,
        instance_id: "grok".into(),
        provider_session_id: "s-grok-wedged".into(),
        cwd: "/workspace".into(),
        policy: json!({"runtimeMode": "approval-required", "interactionMode": "default"}),
        runtime_mode: "approval-required".into(),
        effort: None,
        model: "grok-4".into(),
        mcp_servers: Vec::new(),
        client_version: "0.0.0".into(),
        self_command: "/conn-server".into(),
        attachments_dir: None,
        auth_method: None,
        profile: None,
        app_data: None,
        skill_cli: None,
        default_model: None,
        observer: None,
        tool_results: None,
    };
    let (tx, mut rx) = mpsc::channel::<ProviderEvent>(session::EVENT_CAPACITY);
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    tokio::spawn(async move {
        while let Some(event) = rx.recv().await {
            crate::lock(&sink).push(serde_json::to_value(&event).unwrap());
        }
    });
    let (session, _) = AcpSession::open(config, spawner, Box::new(FixedEnv::default()), tx)
        .await
        .expect("open grok session");
    let session = Arc::new(session);
    let mut stdin_rx = handshake.await.unwrap();
    let provider_thread = session
        .ensure_thread(EnsureThreadInput {
            thread_id: "thread-grok-wedged".into(),
            title: None,
            model_selection: from_json(json!({
                "provider": "grok",
                "model": "grok-4",
                "instanceId": "grok"
            }))
            .unwrap(),
            runtime_policy: from_json(json!({
                "runtimeMode": "approval-required",
                "interactionMode": "default"
            }))
            .unwrap(),
            existing_provider_thread: None,
        })
        .await
        .expect("ensure_thread");

    let fixture = antigravity_turn_with_thinking_level();
    let mut raw = fixture["calls"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["method"] == "startTurn")
        .unwrap()["input"]
        .clone();
    raw["providerThread"] = conn_contract::to_json(&provider_thread);
    raw["message"]["text"] = json!("run command");
    raw["message"]["attachments"] = json!([]);
    raw["modelSelection"] = json!({
        "provider": "grok",
        "model": "grok-4",
        "instanceId": "grok"
    });
    raw["runtimePolicy"] =
        json!({"runtimeMode": "approval-required", "interactionMode": "default"});
    session
        .start_turn(crate::testing::turn_input(&raw))
        .await
        .expect("start_turn");
    let _p1 = stdin_rx.recv().await.unwrap();
    wait_for_condition("grok wedged-flush providerTurn id", || {
        crate::lock(&events)
            .iter()
            .any(|e| e["providerTurn"]["id"].as_str().is_some())
    })
    .await;
    let turn_id = crate::lock(&events)
        .iter()
        .find_map(|e| e["providerTurn"]["id"].as_str().map(str::to_owned))
        .expect("turn_id");

    // Emit a pending permission request so `StopStyle::KillProcessGroup` attempts `reply_flushed`.
    events_tx
        .send(ProcEvent::Line(Line::Text(
            json!({
                "jsonrpc": "2.0",
                "id": 999,
                "method": "session/request_permission",
                "params": {
                    "sessionId": session_id,
                    "toolCall": {
                        "toolCallId": "perm-wedged-1",
                        "title": "Run shell command",
                        "kind": "execute",
                        "status": "pending"
                    },
                    "options": [
                        {"optionId": "allow", "name": "Allow once", "kind": "allow_once"},
                        {"optionId": "reject", "name": "Reject", "kind": "reject_once"}
                    ]
                }
            })
            .to_string(),
        )))
        .await
        .unwrap();
    drain_session_inbound(&events_tx, &session).await;
    wait_for_condition(
        "grok wedged-flush permission runtime_request.updated",
        || {
            crate::lock(&events)
                .iter()
                .any(|e| e["type"] == "runtime_request.updated")
        },
    )
    .await;

    let int_session = session.clone();
    let int_task = tokio::spawn(async move {
        int_session
            .interrupt_turn(conn_provider::InterruptInput {
                provider_thread,
                provider_turn_id: turn_id.into(),
            })
            .await
    });

    // Receive the permission-cancel write and deliberately keep its flush ack wedged (never acked).
    let wedged_write = stdin_rx.recv().await.unwrap();
    let wedged_frame: Value = serde_json::from_str(&wedged_write.line).unwrap();
    assert_eq!(wedged_frame["id"], 999);
    let _held_ack = wedged_write
        .flushed
        .expect("KillProcessGroup reply must request flush ack");

    // Before the timeout expires, `StopKind::Terminate` has not fired yet.
    tokio::task::yield_now().await;
    assert!(crate::lock(&stops).is_empty());

    // Advance past `KILL_REPLY_FLUSH_TIMEOUT` (250ms): Stop must NOT wedge forever — it proceeds
    // to `StopKind::Terminate` and drains `turn.terminal` (`interrupted`).
    tokio::time::advance(Duration::from_millis(300)).await;
    int_task.await.unwrap().expect("interrupt_turn");
    wait_for_condition("grok wedged-flush turn.terminal", || {
        crate::lock(&events)
            .iter()
            .any(|e| e["type"] == "turn.terminal")
    })
    .await;

    assert_eq!(*crate::lock(&stops), vec![session::StopKind::Terminate]);
    let final_events = crate::lock(&events).clone();
    let terminal_idx = final_events
        .iter()
        .position(|e| e["type"] == "turn.terminal")
        .expect("expected turn.terminal");
    assert_eq!(final_events[terminal_idx]["status"], "interrupted");
    let cancelled_rr = final_events
        .iter()
        .position(|e| {
            e["type"] == "runtime_request.updated" && e["runtimeRequest"]["status"] == "cancelled"
        })
        .expect("cancelled runtime_request");
    assert!(cancelled_rr < terminal_idx);
}

#[tokio::test(start_paused = true)]
async fn antigravity_non_blocking_mid_turn_steer_without_echo_returns_on_dispatch() {
    let mut harness = MockAgyHarness::open("1.5.25").await;
    harness
        .session
        .start_turn(harness.turn_input("initial prompt", Vec::new()))
        .await
        .expect("start_turn");
    let p1 = harness.next_outbound().await;
    tokio::task::yield_now().await;
    let turn_id = harness.current_provider_turn_id();
    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": harness.session_id,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": "first answer"}
                }
            }
        }))
        .await;
    tokio::task::yield_now().await;

    // `steer_turn` must return `Ok(())` immediately once `session/prompt` is dispatched,
    // without blocking on `user_message_chunk` echo or `p1`'s `end_turn`.
    let steer = harness.steer_input(&turn_id, "steer-1", "follow up", Vec::new());
    harness
        .session
        .steer_turn(steer)
        .await
        .expect("non-blocking steer_turn must return Ok immediately on dispatch");
    let p2 = harness.next_outbound().await;
    assert_eq!(p2["method"], "session/prompt");

    // Finish both prompts cleanly.
    harness
        .emit(json!({"jsonrpc": "2.0", "id": p1["id"], "result": {"stopReason": "end_turn"}}))
        .await;
    harness
        .emit(json!({"jsonrpc": "2.0", "id": p2["id"], "result": {"stopReason": "end_turn"}}))
        .await;
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;
    assert!(!harness.session.has_turn().await);
}

#[tokio::test(start_paused = true)]
async fn antigravity_busy_steer_retries_until_agy_accepts_it() {
    let mut harness = MockAgyHarness::open("1.5.25").await;
    harness
        .session
        .start_turn(harness.turn_input("initial prompt", Vec::new()))
        .await
        .expect("start_turn");
    let p1 = harness.next_outbound().await;
    tokio::task::yield_now().await;
    let turn_id = harness.current_provider_turn_id();
    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": harness.session_id,
                "update": {
                    "sessionUpdate": "agent_thought_chunk",
                    "content": {"type": "text", "text": "working"}
                }
            }
        }))
        .await;
    tokio::task::yield_now().await;

    harness
        .session
        .steer_turn(harness.steer_input(&turn_id, "steer-busy", "retry me", Vec::new()))
        .await
        .expect("steer_turn dispatches");
    let p2 = harness.next_outbound().await;

    // Peer replies with transient busy error.
    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "id": p2["id"],
            "error": {"code": -32603, "message": "Agent is already processing another prompt"}
        }))
        .await;
    tokio::task::yield_now().await;

    // Advance past the 250ms retry backoff -> a retry `session/prompt` is sent.
    tokio::time::advance(Duration::from_millis(300)).await;
    let p2_retry = harness.next_outbound().await;
    assert_eq!(p2_retry["method"], "session/prompt");
    assert_ne!(p2_retry["id"], p2["id"]);

    // Peer accepts retry and completes the turn.
    harness
        .emit(json!({"jsonrpc": "2.0", "id": p1["id"], "result": {"stopReason": "end_turn"}}))
        .await;
    harness
        .emit(json!({"jsonrpc": "2.0", "id": p2_retry["id"], "result": {"stopReason": "end_turn"}}))
        .await;
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;
    assert!(!harness.session.has_turn().await);
}

#[tokio::test(start_paused = true)]
async fn antigravity_refusal_does_not_latch_queue_steers_for_later_steers() {
    let mut harness = MockAgyHarness::open("1.5.25").await;
    harness
        .session
        .start_turn(harness.turn_input("initial prompt", Vec::new()))
        .await
        .expect("start_turn");
    let p1 = harness.next_outbound().await;
    tokio::task::yield_now().await;
    let turn_id = harness.current_provider_turn_id();
    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": harness.session_id,
                "update": {
                    "sessionUpdate": "agent_thought_chunk",
                    "content": {"type": "text", "text": "thinking"}
                }
            }
        }))
        .await;
    tokio::task::yield_now().await;

    harness
        .session
        .steer_turn(harness.steer_input(&turn_id, "s1", "first steer", Vec::new()))
        .await
        .expect("first steer dispatches");
    let p2 = harness.next_outbound().await;
    harness
        .emit(json!({"jsonrpc": "2.0", "id": p2["id"], "result": {"stopReason": "refusal"}}))
        .await;
    harness.drain().await;
    // The refused steer is not lost: the engine queues it on `steer.declined`.
    assert_eq!(declined_steers(&harness), ["s1"]);

    // A second steer in the same turn must still dispatch (no permanent `queue_steers` latch).
    harness
        .session
        .steer_turn(harness.steer_input(&turn_id, "s2", "second steer", Vec::new()))
        .await
        .expect("second steer must not be blocked by refusal latch");
    let p3 = harness.next_outbound().await;
    assert_eq!(p3["method"], "session/prompt");

    harness
        .emit(json!({"jsonrpc": "2.0", "id": p1["id"], "result": {"stopReason": "end_turn"}}))
        .await;
    harness
        .emit(json!({"jsonrpc": "2.0", "id": p3["id"], "result": {"stopReason": "end_turn"}}))
        .await;
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;
    assert!(!harness.session.has_turn().await);
}

#[tokio::test(start_paused = true)]
async fn antigravity_mid_reply_steer_boundary_orders_steer_after_prior_answer() {
    let mut harness = MockAgyHarness::open("1.5.25").await;
    harness
        .session
        .start_turn(harness.turn_input("initial prompt", Vec::new()))
        .await
        .expect("start_turn");
    let p1 = harness.next_outbound().await;
    tokio::task::yield_now().await;
    let turn_id = harness.current_provider_turn_id();

    // 1. Agent begins streaming its first answer.
    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": harness.session_id,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": "First answer"}
                }
            }
        }))
        .await;
    tokio::task::yield_now().await;

    // 2. Steer arrives mid-reply -> emits `steer.updated` with status `pending`.
    harness
        .session
        .steer_turn(harness.steer_input(&turn_id, "steer-mid", "follow up", Vec::new()))
        .await
        .expect("steer dispatches");
    let p2 = harness.next_outbound().await;
    harness.drain().await;
    assert!(
        crate::lock(&harness.events).iter().any(|e| {
            e["type"] == "steer.updated"
                && e["messageId"] == "steer-mid"
                && e["status"] == "pending"
        }),
        "mid-reply steer must emit pending steer.updated"
    );

    // 3. `usage_update` ends the first reply and anchors `completed_pre_steer_reply`.
    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": harness.session_id,
                "update": {"sessionUpdate": "usage_update", "used": 100, "size": 1000}
            }
        }))
        .await;
    tokio::task::yield_now().await;

    // 4. Post-boundary output begins -> prior reply is marked `phase: "final_answer"` and
    //    `steer.updated` `completed` with `atPromptStart: true` is emitted before the new reply.
    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": harness.session_id,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": "Second answer"}
                }
            }
        }))
        .await;
    harness
        .emit(json!({"jsonrpc": "2.0", "id": p1["id"], "result": {"stopReason": "end_turn"}}))
        .await;
    harness
        .emit(json!({"jsonrpc": "2.0", "id": p2["id"], "result": {"stopReason": "end_turn"}}))
        .await;
    tokio::task::yield_now().await;
    tokio::task::yield_now().await;
    harness.drain().await;

    let events = crate::lock(&harness.events).clone();
    let final_first_idx = events
        .iter()
        .position(|e| {
            e["type"] == "turn_item.updated"
                && e["turnItem"]["type"] == "assistant_message"
                && e["turnItem"]["text"] == "First answer"
                && e["turnItem"]["phase"] == "final_answer"
        })
        .expect("first answer must be finalized with phase = final_answer");
    let steer_completed_idx = events
        .iter()
        .position(|e| {
            e["type"] == "steer.updated"
                && e["messageId"] == "steer-mid"
                && e["status"] == "completed"
                && e["atPromptStart"] == true
        })
        .expect("deferred steer must complete with atPromptStart = true");
    let second_answer_idx = events
        .iter()
        .position(|e| {
            e["type"] == "turn_item.updated"
                && e["turnItem"]["type"] == "assistant_message"
                && e["turnItem"]["text"] == "Second answer"
        })
        .expect("second answer must be emitted");
    assert!(
        final_first_idx < steer_completed_idx && steer_completed_idx < second_answer_idx,
        "expected first(final_answer) < steer(completed, atPromptStart) < second"
    );
}

fn declined_steers(harness: &MockAgyHarness) -> Vec<String> {
    crate::lock(&harness.events)
        .iter()
        .filter(|e| e["type"] == "steer.declined")
        .map(|e| e["messageId"].as_str().unwrap_or_default().to_owned())
        .collect()
}

async fn agy_turn_with_thought(harness: &mut MockAgyHarness) -> (Value, String) {
    harness
        .session
        .start_turn(harness.turn_input("initial prompt", Vec::new()))
        .await
        .expect("start_turn");
    let p1 = harness.next_outbound().await;
    tokio::task::yield_now().await;
    let turn_id = harness.current_provider_turn_id();
    harness
        .emit(json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": harness.session_id,
                "update": {
                    "sessionUpdate": "agent_thought_chunk",
                    "content": {"type": "text", "text": "working"}
                }
            }
        }))
        .await;
    harness.drain().await;
    (p1, turn_id)
}

fn agy_busy_reply(id: &Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {"code": -32603, "message": "Agent is already processing another prompt"}
    })
}

/// Steer A gets a busy reply; steer B arrives during A's retry backoff. B must not displace
/// A: it is refused (the engine queues it behind A), and A alone is re-sent, exactly once.
#[tokio::test(start_paused = true)]
async fn antigravity_second_steer_during_busy_retry_queues_and_first_is_resent_once() {
    let mut harness = MockAgyHarness::open("1.5.25").await;
    let (p1, turn_id) = agy_turn_with_thought(&mut harness).await;

    harness
        .session
        .steer_turn(harness.steer_input(&turn_id, "steer-a", "steer A text", Vec::new()))
        .await
        .expect("steer A dispatches");
    let pa = harness.next_outbound().await;
    assert!(pa.to_string().contains("steer A text"));
    harness.emit(agy_busy_reply(&pa["id"])).await;
    harness.drain().await;

    // B within the 250 ms backoff: refused, so the engine queues it behind A.
    let b = harness
        .session
        .steer_turn(harness.steer_input(&turn_id, "steer-b", "steer B text", Vec::new()))
        .await;
    assert!(b.is_err(), "steer B must wait for A, not displace it");

    tokio::time::advance(Duration::from_secs(6)).await;
    harness.drain().await;
    let mut prompts = Vec::new();
    while let Ok(frame) = harness.outbound.try_recv() {
        if frame["method"] == "session/prompt" {
            prompts.push(frame);
        }
    }
    assert_eq!(prompts.len(), 1, "only A is re-sent: {prompts:?}");
    let retry = &prompts[0];
    assert!(retry.to_string().contains("steer A text"));
    assert!(!retry.to_string().contains("steer B text"));

    harness
        .emit(json!({"jsonrpc": "2.0", "id": p1["id"], "result": {"stopReason": "end_turn"}}))
        .await;
    harness
        .emit(json!({"jsonrpc": "2.0", "id": retry["id"], "result": {"stopReason": "end_turn"}}))
        .await;
    harness.drain().await;
    assert!(!harness.session.has_turn().await);
    assert!(declined_steers(&harness).is_empty());
}

/// A steer that agy keeps answering busy past `STEER_BUSY_RETRY_LIMIT` falls back to the
/// queue (`steer.declined`) instead of retrying forever.
#[tokio::test(start_paused = true)]
async fn antigravity_busy_steer_retry_is_bounded_and_falls_back_to_the_queue() {
    let mut harness = MockAgyHarness::open("1.5.25").await;
    let (p1, turn_id) = agy_turn_with_thought(&mut harness).await;

    harness
        .session
        .steer_turn(harness.steer_input(&turn_id, "steer-busy", "busy steer", Vec::new()))
        .await
        .expect("steer dispatches");
    let first = harness.next_outbound().await;
    harness.emit(agy_busy_reply(&first["id"])).await;
    harness.drain().await;

    // Still busy after the retry limit: the steer is declined, not re-sent again.
    tokio::time::advance(Duration::from_secs(121)).await;
    let retry = harness.next_outbound().await;
    assert_eq!(retry["method"], "session/prompt");
    assert!(declined_steers(&harness).is_empty());
    harness.emit(agy_busy_reply(&retry["id"])).await;
    harness.drain().await;
    assert_eq!(declined_steers(&harness), ["steer-busy"]);
    tokio::time::advance(Duration::from_secs(1)).await;
    harness.drain().await;
    assert!(harness.outbound.try_recv().is_err(), "no further retry");

    harness
        .emit(json!({"jsonrpc": "2.0", "id": p1["id"], "result": {"stopReason": "end_turn"}}))
        .await;
    harness.drain().await;
    assert!(!harness.session.has_turn().await);
}
