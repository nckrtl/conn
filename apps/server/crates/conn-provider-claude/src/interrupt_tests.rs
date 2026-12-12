//! Interrupt as `ClaudeAdapterV2.interruptTurn` does it, against a fake SDK host: `interrupt`,
//! then `close`, then a wait for the CLI to exit; the next turn starts only after that, in a
//! new query that resumes. Needs `node`; skipped without it. No CLI, no model.

use std::{path::Path, time::Duration};

use conn_provider::{InterruptInput, ProviderError, Session};
use tokio::sync::mpsc;

use crate::helper::{Helper, HelperCommand, claude_host};
use crate::live_tests::{Scratch, is_terminal, new_thread, turn, until};
use crate::{ClaudeConfig, ClaudeSession};

/// A host that answers every request and logs the commands it gets. With `exit_on_close`, a
/// `close` ends the session 300 ms later, as an SDK query ends when its CLI exits; without
/// it, the CLI never exits.
const FAKE_HOST: &str = r#"
import * as fs from "node:fs";
import { createInterface } from "node:readline";
const [LOG, EXIT_ON_CLOSE, FN_DELAY, HANG_INIT] = [__LOG__, __EXIT__, __DELAY__, __HANG_INIT__];
const log = (text) => fs.appendFileSync(LOG, `${text}\n`);
const write = (o) => process.stdout.write(`${JSON.stringify(o)}\n`);
const reply = (id, value) => write({ ch: "reply", id, ok: true, value });
const sessions = new Map();
write({ ch: "host", t: "ready", protocol: 1, node: process.versions.node });
createInterface({ input: process.stdin }).on("line", (line) => {
  const cmd = JSON.parse(line);
  switch (cmd.t) {
    case "open":
      sessions.set(cmd.sessionId, { driver: cmd.driver, instanceId: cmd.instanceId, sessionId: cmd.sessionId });
      if (cmd.options.systemPrompt?.append?.includes("DEVICE_TEST_INSTRUCTIONS"))
        log(`device prompt; child context=${cmd.subagentStartContext ?? "absent"}`);
      log(`open resume=${cmd.options.resume ?? "-"}`);
      // A resume Claude Code reports gone while the query still boots.
      if (cmd.options.resume && fs.existsSync(LOG + ".missing-on-open")) {
        const session = sessions.get(cmd.sessionId);
        const stderrOnly = fs.readFileSync(LOG + ".missing-on-open", "utf8") === "stderr";
        if (!stderrOnly)
          setTimeout(() => write({ch:"sdk",t:"msg",...session,m:{type:"result",subtype:"error_during_execution",is_error:true,result:"",num_turns:0,errors:[`No conversation found with session ID: ${cmd.options.resume}`],duration_ms:1,duration_api_ms:1,total_cost_usd:0,usage:{},modelUsage:{}}}), 20);
        setTimeout(() => write({ch:"sdk",t:"end",...session,exit:{code:1,signal:null},...(stderrOnly ? {stderr:`No conversation found with session ID: ${cmd.options.resume}\n`} : {})}), 60);
      }
      break;
    case "input":
      log("input");
      fs.appendFileSync(LOG + ".inputs", `${JSON.stringify(cmd.message)}\n`);
      // The turn completes, then the SDK refuses the steer that raced it.
      if (JSON.stringify(cmd.message).includes("refuse after done")) {
        write({ch:"sdk",t:"msg",...sessions.get(cmd.sessionId),m:{type:"result",subtype:"success",is_error:false,result:"done",duration_ms:1,duration_api_ms:1,num_turns:1,total_cost_usd:0,usage:{},modelUsage:{},session_id:cmd.message.session_id}});
        setTimeout(() => write({ ch: "reply", id: cmd.id, ok: false, error: { message: "the turn ended" } }), 100);
        break;
      }
      // A full prompt queue: the SDK refuses the message.
      if (JSON.stringify(cmd.message).includes("refuse me")) {
        write({ ch: "reply", id: cmd.id, ok: false, error: { message: "prompt queue is full" } });
        break;
      }
      reply(cmd.id, null);
      if (["workflow", "workflow-background"].includes(cmd.message.message.content)) {
        write({ch:"sdk", t:"msg", ...sessions.get(cmd.sessionId), m:{type:"system",subtype:"task_started",task_id:"wf1",tool_use_id:"run1",task_type:"local_workflow",workflow_name:"Review",description:"Review",prompt:"workflow()"}});
      }
      if (cmd.message.message.content === "workflow-background") {
        write({ch:"sdk", t:"msg", ...sessions.get(cmd.sessionId), m:{type:"result",subtype:"success",is_error:false,result:"started",duration_ms:1,duration_api_ms:1,num_turns:1,total_cost_usd:0,usage:{},modelUsage:{},session_id:"fake"}});
      }
      if (cmd.message.message.content === "goal-hook" || cmd.message.message.content === "ordinary-hook") {
        if (cmd.message.message.content === "goal-hook")
          write({ch:"sdk",t:"msg",...sessions.get(cmd.sessionId),m:{type:"assistant",parent_tool_use_id:null,message:{model:"<synthetic>",content:[{type:"text",text:"Goal set: wait for child"}]}}});
        write({ch:"sdk",t:"request",...sessions.get(cmd.sessionId),kind:"stopHook",id:"stop-hook",args:{}});
      }
      if (cmd.message.message.content === "session-cron-set" || cmd.message.message.content === "session-cron-clear") {
        const crons = cmd.message.message.content === "session-cron-set"
          ? [{id:"35f28405",schedule:"13 0 * * *",recurring:false,prompt:"Start the overnight task."}]
          : [];
        write({ch:"sdk",t:"request",...sessions.get(cmd.sessionId),kind:"stopHook",id:"stop-hook",args:{session_crons:crons}});
      }
      if (cmd.message.message.content === "adopt-session-id") {
        const session = sessions.get(cmd.sessionId);
        write({ch:"sdk",t:"msg",...session,m:{type:"system",subtype:"init",session_id:"adopted-session-2",uuid:"00000000-0000-4000-8000-000000000701"}});
        write({ch:"sdk",t:"msg",...session,m:{type:"result",subtype:"success",is_error:false,result:"adopted",duration_ms:1,duration_api_ms:1,num_turns:1,total_cost_usd:0,usage:{},modelUsage:{},session_id:"adopted-session-2"}});
      }
      if (cmd.message.message.content === "after-adopt") {
        const session = sessions.get(cmd.sessionId);
        write({ch:"sdk",t:"msg",...session,m:{type:"result",subtype:"success",is_error:false,result:"reused",duration_ms:1,duration_api_ms:1,num_turns:1,total_cost_usd:0,usage:{},modelUsage:{},session_id:"adopted-session-2"}});
      }
      if (cmd.message.message.content === "request-silence" || cmd.message.message.content === "retry-silence") {
        const m=cmd.message.message.content === "request-silence" ? {subtype:"status",status:"requesting"} : {subtype:"api_retry",attempt:1,error:"overloaded",error_status:503};
        write({ch:"sdk",t:"msg",...sessions.get(cmd.sessionId),m:{type:"system",...m}});
      }
      // A fresh CLI that exits before init, one that exits after init, a first result that fails
      // before init while the stream stays open, and a resume Claude Code reports gone.
      if (cmd.message.message.content === "exit-before-init") {
        const session = sessions.get(cmd.sessionId);
        setTimeout(() => write({ch:"sdk",t:"end",...session,exit:{code:1,signal:null},error:{message:"exit 1",telemetryMessage:"Claude Code process exited with code 1"}}), 20);
      }
      if (cmd.message.message.content === "exit-after-init") {
        const session = sessions.get(cmd.sessionId);
        write({ch:"sdk",t:"msg",...session,m:{type:"system",subtype:"init",session_id:cmd.message.session_id,uuid:"00000000-0000-4000-8000-000000000621"}});
        setTimeout(() => write({ch:"sdk",t:"end",...session,exit:{code:1,signal:null}}), 20);
      }
      if (cmd.message.message.content === "pre-init-error-result")
        write({ch:"sdk",t:"msg",...sessions.get(cmd.sessionId),m:{type:"result",subtype:"error_during_execution",is_error:true,result:"",num_turns:0,errors:["startup failed"],duration_ms:1,duration_api_ms:1,total_cost_usd:0,usage:{},modelUsage:{}}});
      if (cmd.message.message.content === "conversation-missing") {
        const session = sessions.get(cmd.sessionId);
        write({ch:"sdk",t:"msg",...session,m:{type:"result",subtype:"error_during_execution",is_error:true,result:"",num_turns:0,errors:[`No conversation found with session ID: ${cmd.message.session_id}`],duration_ms:1,duration_api_ms:1,total_cost_usd:0,usage:{},modelUsage:{}}});
        setTimeout(() => write({ch:"sdk",t:"end",...session,exit:{code:1,signal:null}}), 20);
      }
      if (cmd.message.message.content === "conversation-missing-stderr") {
        const session = sessions.get(cmd.sessionId);
        setTimeout(() => write({ch:"sdk",t:"end",...session,exit:{code:1,signal:null},stderr:`No conversation found with session ID: ${cmd.message.session_id}\n`}), 20);
      }
      // Offline, each attempt fails fast, so the CLI reports one retry after another, then goes silent.
      if (cmd.message.message.content === "retry-repeatedly") {
        const session = sessions.get(cmd.sessionId);
        for (let attempt = 1; attempt <= 6; attempt++)
          setTimeout(() => write({ch:"sdk",t:"msg",...session,m:{type:"system",subtype:"api_retry",attempt,max_retries:400,retry_delay_ms:60000,error:"unknown",error_status:null}}), (attempt - 1) * 60);
      }
      if (cmd.message.message.content === "audit_stream") {
        const frame = (m) => write({ch:"sdk", t:"msg", ...sessions.get(cmd.sessionId), m});
        const stream = (event) => frame({type:"stream_event",parent_tool_use_id:null,event});
        stream({type:"message_start",message:{id:"m",type:"message",role:"assistant",content:[],model:"local"}});
        stream({type:"content_block_start",index:0,content_block:{type:"text",text:""}});
        let n=0;
        const next=setInterval(() => {
          stream({type:"content_block_delta",index:0,delta:{type:"text_delta",text:"x"}});
          if (++n===40) {
            clearInterval(next);
            stream({type:"content_block_stop",index:0});
            frame({type:"result",subtype:"success",is_error:false,result:"ok",duration_ms:1,duration_api_ms:1,num_turns:1,total_cost_usd:0,usage:{},modelUsage:{}});
          }
        },10);
      }
      if (cmd.message.message.content === "/clear") {
        const frame = (m) => write({ch:"sdk", t:"msg", ...sessions.get(cmd.sessionId), m});
        frame({type:"system",subtype:"init",session_id:"cleared-native-session",uuid:"00000000-0000-4000-8000-000000000501"});
        frame({type:"result",subtype:"success",is_error:false,result:"",duration_ms:1,duration_api_ms:1,num_turns:0,total_cost_usd:0,usage:{},modelUsage:{}});
      }
      if (fs.existsSync(LOG + ".frames")) {
        for (const frame of JSON.parse(fs.readFileSync(LOG + ".frames", "utf8")))
          write({ch:"sdk",t:"msg",...sessions.get(cmd.sessionId),m:{...frame,session_id:cmd.message.session_id}});
      }
      break;
    case "call":
      log(`call ${cmd.method}`);
      if (cmd.method === "stopTask") log(`stop ${JSON.stringify(cmd.args)}`);
      if (cmd.method === "stopTask" && fs.existsSync(LOG + ".hang-stop")) break;
      // A CLI still booting: `initializationResult` does not answer.
      if (["mcpServerStatus", "readMcpResource", "callMcpTool", "listPermissionRules"].includes(cmd.method)) log(`mcp ${JSON.stringify(cmd)}`);
      if (fs.existsSync(LOG + ".errors")) {
        const error = JSON.parse(fs.readFileSync(LOG + ".errors","utf8"))[cmd.method];
        if (error) {write({ch:"reply",id:cmd.id,ok:false,error:{message:error}});break;}
      }
      if (cmd.method === "initializationResult" && !HANG_INIT) reply(cmd.id, {});
      else if (cmd.method === "mcpServerStatus") reply(cmd.id, fs.existsSync(LOG + ".servers") ? JSON.parse(fs.readFileSync(LOG + ".servers","utf8")) : [{name:"weather",status:"connected",tools:[{name:"show",_meta:{ui:{resourceUri:"ui://weather"}},annotations:{readOnly:true}}]}]);
      else if (cmd.method === "setMcpServers" && fs.existsSync(LOG + ".mcp")) reply(cmd.id, JSON.parse(fs.readFileSync(LOG + ".mcp","utf8")));
      else if (cmd.method === "listPermissionRules") reply(cmd.id, fs.existsSync(LOG + ".rules") ? JSON.parse(fs.readFileSync(LOG + ".rules","utf8")) : []);
      else if (cmd.method === "callMcpTool") reply(cmd.id, {content:[{type:"text",text:"sunny"}],_meta:{stub:true}});
      else if (cmd.method === "readMcpResource") reply(cmd.id, {contents:[{uri:cmd.args[1],mimeType:"text/html;profile=mcp-app",text:"<h1>Weather</h1>"}]});
      else if (!(HANG_INIT && cmd.method === "initializationResult")) reply(cmd.id, null);
      break;
    case "abort": {
      log("abort");
      const session = sessions.get(cmd.sessionId);
      if (session !== undefined)
        setTimeout(() => {
          log("end");
          write({ ch: "sdk", t: "end", ...session });
        }, 100);
      break;
    }
    case "response":
      if(cmd.id==="stop-hook") {
        log("hook "+JSON.stringify(cmd.value));
        write({ch:"sdk",t:"msg",...sessions.get(cmd.sessionId),m:{type:"result",subtype:"success",is_error:false,result:"done"}});
      }
      break;
    case "fn":
      log(`fn ${cmd.name}`);
      setTimeout(
        () => reply(cmd.id, cmd.name === "resolveSettings" ? { effective: {}, provenance: {}, sources: [] } : null),
        FN_DELAY,
      );
      break;
    case "close": {
      log("close");
      const session = sessions.get(cmd.sessionId);
      if (EXIT_ON_CLOSE && session !== undefined)
        setTimeout(() => {
          log("end");
          write({ ch: "sdk", t: "end", ...session });
        }, 300);
      break;
    }
    case "shutdown":
      process.exit(0);
  }
});
process.stdin.on("end", () => process.exit(0));
"#;

fn node_available() -> bool {
    std::process::Command::new("node")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

fn fake_host(dir: &Path, exit_on_close: bool) -> (Helper, std::path::PathBuf) {
    fake_host_with_delay(dir, exit_on_close, 0)
}

/// `fn_delay_ms` holds each function reply, as a cold SDK host holds `resolveSettings` while
/// it loads the SDK.
fn fake_host_with_delay(
    dir: &Path,
    exit_on_close: bool,
    fn_delay_ms: u64,
) -> (Helper, std::path::PathBuf) {
    let log = dir.join("host.log");
    let script = dir.join("fake-host.mjs");
    let text = FAKE_HOST
        .replace("__LOG__", &serde_json::to_string(&log).unwrap())
        .replace("__EXIT__", if exit_on_close { "true" } else { "false" })
        .replace("__DELAY__", &fn_delay_ms.to_string())
        .replace("__HANG_INIT__", "false");
    std::fs::write(&script, text).unwrap();
    (
        claude_host(HelperCommand::from_path(&script), "claudeAgent"),
        log,
    )
}

/// A Claude home that does not exist: a session reads `settings.json` from its home, and the
/// default is `~/.claude`, the real one of whoever runs the tests.
fn no_home_config() -> ClaudeConfig {
    ClaudeConfig {
        home_path: Some(std::env::temp_dir().join("conn-claude-interrupt-tests-no-home")),
        ..ClaudeConfig::default()
    }
}

fn session(helper: &Helper) -> (ClaudeSession, mpsc::Receiver<conn_provider::ProviderEvent>) {
    let (tx, events) = mpsc::channel(crate::session::EVENT_CAPACITY);
    let session = ClaudeSession::open(
        "provider-session-interrupt".into(),
        "claudeAgent",
        no_home_config(),
        helper.clone(),
        tx,
        vec![],
        Default::default(),
    );
    (session, events)
}

async fn running_turn_id(events: &mut mpsc::Receiver<conn_provider::ProviderEvent>) -> String {
    let seen = until(events, |e| e["type"] == "provider_turn.updated").await;
    seen.last().unwrap()["providerTurn"]["id"]
        .as_str()
        .unwrap()
        .to_string()
}

#[tokio::test(flavor = "current_thread")]
async fn main_device_prompt_is_not_sent_as_subagent_start_context() {
    if !node_available() {
        return;
    }
    let scratch = Scratch::new("main-device-prompt");
    let (helper, log) = fake_host(&scratch.0, true);
    let (tx, _events) = mpsc::channel(crate::session::EVENT_CAPACITY);
    let session = ClaudeSession::open(
        "provider-session-device".into(),
        "claudeAgent",
        ClaudeConfig {
            device_instructions: Some("DEVICE_TEST_INSTRUCTIONS".into()),
            ..no_home_config()
        },
        helper,
        tx,
        vec![conn_provider::McpServer {
            device_tools: true,
            name: "conn".into(),
            url: "http://127.0.0.1:9/mcp".into(),
            headers: vec![],
        }],
        Default::default(),
    );
    let cwd = scratch.cwd();
    let thread = new_thread(&session, "full-access", &cwd).await;
    session
        .start_turn(turn(1, &thread, "one", "full-access", &cwd))
        .await
        .unwrap();
    assert!(
        std::fs::read_to_string(log)
            .unwrap()
            .lines()
            .any(|line| line == "device prompt; child context=absent")
    );
    session.close().await;
}

#[tokio::test(flavor = "current_thread")]
async fn interrupt_closes_the_query_and_the_next_turn_resumes_after_the_exit() {
    if !node_available() {
        eprintln!("skipped: no node");
        return;
    }
    let scratch = Scratch::new("interrupt-close");
    let (helper, log) = fake_host(&scratch.0, true);
    let (session, mut events) = session(&helper);
    let cwd = scratch.cwd();
    let thread = new_thread(&session, "full-access", &cwd).await;
    session
        .start_turn(turn(1, &thread, "one", "full-access", &cwd))
        .await
        .unwrap();
    let turn_id = running_turn_id(&mut events).await;

    // The next turn is sent while the Stop runs, as T3's outbox queues it behind the Stop.
    let (interrupted, started) = tokio::join!(
        session.interrupt_turn(InterruptInput {
            provider_thread: thread.clone(),
            provider_turn_id: turn_id.as_str().into(),
        }),
        session.start_turn(turn(2, &thread, "two", "full-access", &cwd)),
    );
    interrupted.unwrap();
    started.unwrap();
    let seen = until(&mut events, is_terminal).await;
    assert_eq!(seen.last().unwrap()["status"], "interrupted");

    let lines: Vec<String> = std::fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    let at = |line: &str| lines.iter().position(|l| l == line);
    let opens: Vec<&String> = lines.iter().filter(|l| l.starts_with("open ")).collect();
    assert_eq!(opens.len(), 2, "{lines:?}");
    assert_eq!(opens.first().map(|l| l.as_str()), Some("open resume=-"));
    assert!(
        opens.get(1).is_some_and(|l| l.as_str() != "open resume=-"),
        "turn 2 resumes: {lines:?}"
    );
    let (interrupt, close, end) = (at("call interrupt"), at("close"), at("end"));
    let second_open = lines.iter().rposition(|l| l.starts_with("open "));
    assert!(
        interrupt < close && close < end && end < second_open,
        "interrupt, close, exit, then the new query: {lines:?}"
    );
    session.close().await;
}

#[tokio::test(flavor = "current_thread")]
async fn interrupt_times_out_when_the_cli_does_not_exit() {
    if !node_available() {
        eprintln!("skipped: no node");
        return;
    }
    let scratch = Scratch::new("interrupt-timeout");
    let (helper, _log) = fake_host(&scratch.0, false);
    let (session, mut events) = session(&helper);
    let session = session.with_stop_confirm_timeout(Duration::from_millis(300));
    let cwd = scratch.cwd();
    let thread = new_thread(&session, "full-access", &cwd).await;
    session
        .start_turn(turn(1, &thread, "one", "full-access", &cwd))
        .await
        .unwrap();
    let turn_id = running_turn_id(&mut events).await;
    let result = session
        .interrupt_turn(InterruptInput {
            provider_thread: thread.clone(),
            provider_turn_id: turn_id.as_str().into(),
        })
        .await;
    assert!(
        matches!(
            result,
            Err(ProviderError::InterruptTimeout { timeout_ms: 300 })
        ),
        "{result:?}"
    );
    // The turn stays open: the agent may still run, and the user decides with Force stop.
    assert!(session.live_query().is_some());
    while let Ok(event) = events.try_recv() {
        let value = serde_json::to_value(&event).unwrap();
        assert!(!is_terminal(&value), "the turn ended: {value}");
    }
    // Stopping the host ends the query; the turn then ends as interrupted.
    helper.stop().await;
    let seen = until(&mut events, is_terminal).await;
    assert_eq!(seen.last().unwrap()["status"], "interrupted");
}

/// T3 emits the provider turn right after `query()`. A cold SDK host holds `resolveSettings`
/// (here 1.5 s); the turn must show as running before that, and the host must still get the
/// same commands in the same order: `resolveSettings`, then `open`, then the prompt.
#[tokio::test(flavor = "current_thread")]
async fn a_cold_start_shows_the_turn_before_the_host_answers() {
    if !node_available() {
        eprintln!("skipped: no node");
        return;
    }
    let scratch = Scratch::new("cold-start-turn");
    let (helper, log) = fake_host_with_delay(&scratch.0, true, 1_500);
    let (session, mut events) = session(&helper);
    let cwd = scratch.cwd();
    let thread = new_thread(&session, "full-access", &cwd).await;
    let started = std::time::Instant::now();
    let (result, shown_after) = tokio::join!(
        async {
            let result = session
                .start_turn(turn(1, &thread, "one", "full-access", &cwd))
                .await;
            (result, started.elapsed())
        },
        async {
            let seen = until(&mut events, |e| e["type"] == "provider_turn.updated").await;
            assert_eq!(seen.last().unwrap()["providerTurn"]["status"], "running");
            started.elapsed()
        },
    );
    let (result, returned_after) = result;
    result.unwrap();
    assert!(
        shown_after < Duration::from_millis(1_000)
            && returned_after >= Duration::from_millis(1_400),
        "the turn showed after {shown_after:?}, the start returned after {returned_after:?}"
    );
    let lines: Vec<String> = std::fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(
        lines,
        ["fn resolveSettings", "open resume=-", "input"],
        "the host sees what it saw before"
    );
    session.close().await;
}

/// A turn opened before its query fails when the query cannot start, and the start returns
/// the error.
#[tokio::test(flavor = "current_thread")]
async fn a_cold_start_that_cannot_open_fails_the_early_turn() {
    let scratch = Scratch::new("cold-start-fail");
    let helper = claude_host(
        HelperCommand::from_path(scratch.0.join("missing-host.mjs")),
        "claudeAgent",
    );
    let (session, mut events) = session(&helper);
    let cwd = scratch.cwd();
    let thread = new_thread(&session, "approval-required", &cwd).await;
    let result = session
        .start_turn(turn(1, &thread, "one", "approval-required", &cwd))
        .await;
    assert!(result.is_err(), "{result:?}");
    let seen = until(&mut events, is_terminal).await;
    assert_eq!(seen.last().unwrap()["status"], "failed");
    assert!(
        seen.iter()
            .any(|e| e["type"] == "provider_turn.updated"
                && e["providerTurn"]["status"] == "running")
    );
}

/// The engine steers once the provider turn runs; on a cold start that is before the query
/// exists. The steer waits for the start and then reaches the query after the prompt.
#[tokio::test(flavor = "current_thread")]
async fn a_steer_during_a_cold_start_waits_for_the_query() {
    if !node_available() {
        eprintln!("skipped: no node");
        return;
    }
    let scratch = Scratch::new("cold-start-steer");
    let (helper, log) = fake_host_with_delay(&scratch.0, true, 800);
    let (session, mut events) = session(&helper);
    let cwd = scratch.cwd();
    let thread = new_thread(&session, "full-access", &cwd).await;
    let (started, steered) = tokio::join!(
        session.start_turn(turn(1, &thread, "one", "full-access", &cwd)),
        async {
            let turn_id = running_turn_id(&mut events).await;
            session
                .steer_turn(conn_provider::SteerInput {
                    thread_id: "thread-live".into(),
                    run_id: "run-1".into(),
                    provider_thread: thread.clone(),
                    provider_turn_id: turn_id.as_str().into(),
                    message: conn_provider::TurnMessage {
                        created_by: conn_contract::OrchestrationV2Actor::User,
                        creation_source: conn_contract::OrchestrationV2CreationSource::Web,
                        scheduled_task_id: None,
                        sender_thread_id: None,
                        message_id: "message-steer".into(),
                        text: "two".into(),
                        attachments: vec![],
                    },
                    model_selection: None,
                    app_context: vec![],
                })
                .await
        },
    );
    started.unwrap();
    steered.unwrap();
    let lines: Vec<String> = std::fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(
        lines,
        ["fn resolveSettings", "open resume=-", "input", "input"]
    );
    session.close().await;
}

/// Stop during the CLI's boot (the session has MCP servers, so the start waits for
/// `initializationResult`, as T3's `openQuery`): the engine abandons the start, and the query
/// is aborted (the host ends the prompt stream, SIGKILLs the CLI, waits, disposes) instead of
/// closed. The early turn ends `interrupted`, no prompt is sent, and the next start opens a new
/// query. Before: the start held `turn_control` until the boot ended (up to 5 minutes).
#[tokio::test(flavor = "current_thread")]
async fn an_abandoned_start_aborts_the_booting_query() {
    if !node_available() {
        eprintln!("skipped: no node");
        return;
    }
    let scratch = Scratch::new("abandon-boot");
    let (helper, log) = fake_host(&scratch.0, true);
    let script = scratch.0.join("fake-host.mjs");
    let text = std::fs::read_to_string(&script)
        .unwrap()
        // HANG_INIT is the last value of the first line's list.
        .replace(", false];", ", true];");
    std::fs::write(&script, text).unwrap();
    let (tx, mut events) = mpsc::channel(crate::session::EVENT_CAPACITY);
    let session = ClaudeSession::open(
        "provider-session-abandon".into(),
        "claudeAgent",
        no_home_config(),
        helper.clone(),
        tx,
        vec![conn_provider::McpServer {
            device_tools: false,
            name: "t3".into(),
            url: "http://127.0.0.1:9/mcp".into(),
            headers: vec![],
        }],
        Default::default(),
    );
    let cwd = scratch.cwd();
    let thread = new_thread(&session, "full-access", &cwd).await;
    let started = std::time::Instant::now();
    let (result, ()) = tokio::join!(
        session.start_turn(turn(1, &thread, "one", "full-access", &cwd)),
        async {
            running_turn_id(&mut events).await;
            // Wait for the boot call, then Stop.
            for _ in 0..100 {
                if std::fs::read_to_string(&log)
                    .unwrap_or_default()
                    .contains("call initializationResult")
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            session
                .abandon_turn_start(conn_provider::AbandonTurnStartInput {
                    thread_id: "thread-live".into(),
                    run_id: "run-1".into(),
                })
                .await;
        }
    );
    assert!(result.is_err(), "{result:?}");
    assert!(started.elapsed() < Duration::from_secs(5));
    let seen = until(&mut events, is_terminal).await;
    assert_eq!(seen.last().unwrap()["status"], "interrupted");
    let lines: Vec<String> = std::fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(
        lines,
        [
            "fn resolveSettings",
            "open resume=-",
            "call initializationResult",
            "abort",
            "end"
        ],
        "aborted, never closed or prompted"
    );
    assert!(session.live_query().is_none());
    session.close().await;
}

#[tokio::test(flavor = "current_thread")]
async fn individual_native_agent_stop_leaves_its_sibling_and_parent_running() {
    use serde_json::json;
    if !node_available() {
        return;
    }
    let dir = Scratch::new("one-native-agent");
    let (helper, log) = fake_host(&dir.0, true);
    let (session, mut events) = session(&helper);
    let cwd = dir.cwd();
    let thread = new_thread(&session, "full-access", &cwd).await;
    let frame = |id: &str| json!({"type":"system","subtype":"task_started","task_id":id,"tool_use_id":format!("launch-{id}"),"task_type":"local_agent","subagent_type":"general-purpose","description":"work","prompt":"work","is_backgrounded":true});
    std::fs::write(
        format!("{}.frames", log.display()),
        json!([frame("one"), frame("two")]).to_string(),
    )
    .unwrap();
    session
        .start_turn(turn(1, &thread, "agents", "full-access", &cwd))
        .await
        .unwrap();
    for _ in 0..2 {
        until(&mut events, |e| e["type"] == "subagent.updated").await;
    }
    session
        .stop_task(conn_provider::StopTaskInput {
            provider_thread: thread,
            task_id: "one".into(),
        })
        .await
        .unwrap();
    let text = std::fs::read_to_string(&log).unwrap();
    assert!(text.contains("stop [\"one\"]"), "{text}");
    assert!(
        !text.contains("stop [\"two\"]") && !text.contains("call interrupt"),
        "{text}"
    );
    session.close().await;
    helper.stop_if_idle().await;
}

#[tokio::test(flavor = "current_thread")]
async fn workflow_stop_calls_the_sdk_without_interrupting_the_turn() {
    use conn_provider::StopTaskInput;
    if !node_available() {
        return;
    }
    let dir = Scratch::new("workflow-stop");
    let (helper, log) = fake_host(&dir.0, true);
    let (session, mut events) = session(&helper);
    let cwd = dir.cwd();
    let thread = new_thread(&session, "full-access", &cwd).await;
    let input = turn(1, &thread, "workflow", "full-access", &cwd);
    session.start_turn(input).await.unwrap();
    let _ = until(&mut events, |e| e["type"] == "subagent.updated").await;
    session
        .stop_task(StopTaskInput {
            provider_thread: thread.clone(),
            task_id: "unknown".into(),
        })
        .await
        .unwrap_err();
    session
        .stop_task(StopTaskInput {
            provider_thread: thread,
            task_id: "wf1".into(),
        })
        .await
        .unwrap();
    let text = std::fs::read_to_string(log).unwrap();
    assert!(text.contains("stop [\"wf1\"]"), "{text}");
    assert!(!text.contains("call interrupt"), "{text}");
    session.close().await;
    helper.stop_if_idle().await;
}

#[tokio::test(flavor = "current_thread")]
async fn replacing_a_query_settles_its_workflow_and_refuses_a_stale_stop() {
    use conn_provider::StopTaskInput;
    if !node_available() {
        return;
    }
    let dir = Scratch::new("workflow-replacement");
    let (helper, log) = fake_host(&dir.0, true);
    let (session, mut events) = session(&helper);
    let cwd = dir.cwd();
    let thread = new_thread(&session, "full-access", &cwd).await;
    session
        .start_turn(turn(1, &thread, "workflow-background", "full-access", &cwd))
        .await
        .unwrap();
    let seen = until(&mut events, is_terminal).await;
    assert!(seen.iter().any(|e| e["subagent"]["status"] == "running"));
    // A changed policy forces a new CLI for the same native thread.
    session
        .start_turn(turn(2, &thread, "replacement", "approval-required", &cwd))
        .await
        .unwrap();
    let error = session
        .stop_task(StopTaskInput {
            provider_thread: thread,
            task_id: "wf1".into(),
        })
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("No running native task belongs to this provider thread"),
        "{error}"
    );
    let seen = until(&mut events, |e| {
        e["type"] == "provider_turn.updated" && e["providerTurn"]["status"] == "running"
    })
    .await;
    assert!(
        seen.iter().any(|e| e["subagent"]["status"] == "failed"),
        "{seen:?}"
    );
    assert!(
        !seen.iter().any(is_terminal),
        "the replacement stays running: {seen:?}"
    );
    let text = std::fs::read_to_string(log).unwrap();
    assert_eq!(
        text.lines()
            .filter(|line| line.starts_with("open "))
            .count(),
        2,
        "{text}"
    );
    assert!(!text.contains("call stopTask"), "{text}");
    session.close().await;
    helper.stop_if_idle().await;
}

#[tokio::test(flavor = "current_thread")]
async fn releasing_a_query_cancels_its_background_workflow() {
    use conn_provider::{RollbackTarget, RollbackThreadInput};
    if !node_available() {
        return;
    }
    let dir = Scratch::new("workflow-release");
    let (helper, _) = fake_host(&dir.0, true);
    let (session, mut events) = session(&helper);
    let cwd = dir.cwd();
    let thread = new_thread(&session, "full-access", &cwd).await;
    session
        .start_turn(turn(1, &thread, "workflow-background", "full-access", &cwd))
        .await
        .unwrap();
    until(&mut events, is_terminal).await;
    session
        .rollback_thread(RollbackThreadInput {
            provider_thread: thread,
            target: RollbackTarget::ThreadStart {
                checkpoint_id: "checkpoint-start".into(),
            },
            provider_thread_turns: vec![],
        })
        .await
        .unwrap();
    let mut settled = false;
    while let Ok(event) = events.try_recv() {
        let event = conn_contract::to_json(&event);
        settled |= event["subagent"]["status"] == "cancelled";
    }
    assert!(
        settled,
        "release must settle its query's workflow before returning"
    );
    assert!(!session.has_pending_background_work());
    session.close().await;
    helper.stop_if_idle().await;
}

#[tokio::test(flavor = "current_thread")]
async fn mcp_apps_use_the_live_query_and_honor_permission_rules() {
    use conn_provider::mcp_apps::{Operation, Request};
    use serde_json::json;
    let scratch = Scratch::new("mcp-apps");
    let (helper, log) = fake_host(&scratch.0, true);
    let recording: serde_json::Value =
        serde_json::from_str(include_str!("../testdata/mcp-app.json")).unwrap();
    std::fs::write(
        log.with_extension("log.frames"),
        serde_json::to_vec(&recording["frames"]).unwrap(),
    )
    .unwrap();
    let (session, mut events) = session(&helper);
    let cwd = scratch.cwd();
    let thread = new_thread(&session, "full-access", &cwd).await;
    let request = |operation| Request {
        provider_thread: thread.clone(),
        server: "weather".into(),
        operation,
    };
    assert!(matches!(
        session.mcp_app_request(request(Operation::ListTools)).await,
        Err(ProviderError::SessionStopped)
    ));
    session
        .start_turn(turn(1, &thread, "one", "full-access", &cwd))
        .await
        .unwrap();
    until(&mut events, is_terminal).await;
    let tools = session
        .mcp_app_request(request(Operation::ListTools))
        .await
        .unwrap();
    assert_eq!(tools[0]["annotations"]["readOnlyHint"], true);
    let source = session
        .mcp_app_source(
            json!({"toolName":"mcp__weather__show","runId":"run-1","status":"completed"}),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(source.resource_uri, "ui://weather");
    let result = session
        .mcp_app_request(request(Operation::CallTool {
            tool: "show".into(),
            arguments: json!({"city":"Amsterdam"}),
        }))
        .await
        .unwrap();
    assert_eq!(result["content"][0]["text"], "sunny");
    let result = session
        .mcp_app_request(request(Operation::ReadResource {
            uri: "ui://weather".into(),
        }))
        .await
        .unwrap();
    assert_eq!(result["contents"][0]["uri"], "ui://weather");
    for (method, operation, detail) in [
        (
            "mcpServerStatus",
            Operation::ListTools,
            "Failed to list Claude MCP tools.",
        ),
        (
            "callMcpTool",
            Operation::CallTool {
                tool: "show".into(),
                arguments: json!({}),
            },
            "Claude MCP tool call failed.",
        ),
        (
            "readMcpResource",
            Operation::ReadResource {
                uri: "ui://weather".into(),
            },
            "Claude MCP resource read failed.",
        ),
    ] {
        std::fs::write(
            log.with_extension("log.errors"),
            json!({method:"SDK rejected the native control request"}).to_string(),
        )
        .unwrap();
        let error = session
            .mcp_app_request(request(operation))
            .await
            .unwrap_err();
        assert!(
            matches!(error,ProviderError::Protocol {detail:ref got} if got == detail),
            "{error}"
        );
    }
    std::fs::remove_file(log.with_extension("log.errors")).unwrap();
    let mut other = conn_contract::to_json(&thread);
    other["nativeThreadRef"]["nativeId"] = json!("another-thread");
    assert!(matches!(
        session
            .read_mcp_app_document(Request {
                provider_thread: conn_contract::from_json(other).unwrap(),
                server: "weather".into(),
                operation: Operation::ReadResource {
                    uri: "ui://weather".into()
                }
            })
            .await,
        Err(ProviderError::SessionStopped)
    ));
    std::fs::write(
        log.with_extension("log.rules"),
        json!([{"behavior":"deny","rule":"mcp__alias__tool"}]).to_string(),
    )
    .unwrap();
    let tools = session
        .mcp_app_request(request(Operation::ListTools))
        .await
        .unwrap();
    assert!(tools[0]["annotations"].get("readOnlyHint").is_none());
    assert!(
        session
            .mcp_app_request(request(Operation::CallTool {
                tool: "show".into(),
                arguments: json!({})
            }))
            .await
            .unwrap_err()
            .to_string()
            .contains("deny rule")
    );
    std::fs::write(log.with_extension("log.rules"), "[]").unwrap();
    std::fs::write(log.with_extension("log.servers"),json!([{"name":"weather","status":"connected","tools":[{"name":"show.weather"},{"name":"show_weather","_meta":{"ui":{"resourceUri":"ui://weather"}}}]}]).to_string()).unwrap();
    assert!(
        session
            .mcp_app_request(request(Operation::CallTool {
                tool: "show.weather".into(),
                arguments: json!({})
            }))
            .await
            .unwrap_err()
            .to_string()
            .contains("same Claude tool name")
    );
    assert!(
        session
            .mcp_app_source(json!({"toolName":"mcp__weather__show_weather","runId":"run-1","status":"completed"}))
            .await
            .unwrap()
            .is_none()
    );
    std::fs::write(
        log.with_extension("log.servers"),
        json!([{"name":"weather"},{"name":"weather__other"}]).to_string(),
    )
    .unwrap();
    assert!(
        session
            .mcp_app_request(request(Operation::ListTools))
            .await
            .unwrap_err()
            .to_string()
            .contains("overlap")
    );
    let transcript = std::fs::read_to_string(&log).unwrap();
    assert_eq!(
        transcript
            .lines()
            .filter(|line| line.contains("call callMcpTool"))
            .count(),
        2
    );
    assert!(transcript.contains("mcp__weather__show"));
    assert_eq!(
        transcript
            .lines()
            .filter(|line| *line == "call initializationResult")
            .count(),
        0,
        "App callbacks use streamed capabilities without SDK initialization calls"
    );
    session.close().await;
    helper.stop().await;
}

#[tokio::test(flavor = "current_thread")]
async fn mcp_apps_require_each_streamed_capability_and_skip_subagent_sources() {
    use conn_provider::mcp_apps::{Operation, Request};
    use serde_json::{Value, json};
    let recording: Value = serde_json::from_str(include_str!("../testdata/mcp-app.json")).unwrap();
    for missing in 0..4 {
        let scratch = Scratch::new("mcp-init");
        let (helper, log) = fake_host(&scratch.0, true);
        let mut frames = recording["frames"].clone();
        if missing < 3 {
            frames[0]["capabilities"]
                .as_array_mut()
                .unwrap()
                .remove(missing);
        }
        let mut duplicate = recording["frames"][0].clone();
        if missing == 3 {
            duplicate["capabilities"] = json!([]);
        }
        frames.as_array_mut().unwrap().insert(1, duplicate);
        std::fs::write(
            log.with_extension("log.frames"),
            serde_json::to_vec(&frames).unwrap(),
        )
        .unwrap();
        let (session, mut events) = session(&helper);
        let cwd = scratch.cwd();
        let thread = new_thread(&session, "full-access", &cwd).await;
        session
            .start_turn(turn(1, &thread, "one", "full-access", &cwd))
            .await
            .unwrap();
        until(&mut events, is_terminal).await;
        let result = session
            .mcp_app_request(Request {
                provider_thread: thread,
                server: "weather".into(),
                operation: Operation::ListTools,
            })
            .await;
        assert_eq!(
            result.is_ok(),
            missing == 3,
            "capability index {missing}: {result:?}"
        );
        let before = std::fs::read_to_string(&log).unwrap();
        let source = session
            .mcp_app_source(
                json!({"toolName":"mcp__weather__show","runId":null,"status":"completed"}),
            )
            .await
            .unwrap();
        assert!(source.is_none(), "subagents cannot capture an App");
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            before,
            "subagent capture makes no SDK call"
        );
        assert_eq!(
            before
                .lines()
                .filter(|line| *line == "call initializationResult")
                .count(),
            0
        );
        session.close().await;
        helper.stop().await;
    }
}

/// MCP app notes reach Claude's prompt as quoted app data, as T3's `withClaudeAppContext`
/// sends them: again after an interrupted turn, not again once a completed turn took them in,
/// and again after compaction.
#[tokio::test(flavor = "current_thread")]
async fn mcp_app_notes_reach_the_claude_prompt_until_a_turn_takes_them_in() {
    if !node_available() {
        eprintln!("skipped: no node");
        return;
    }
    let scratch = Scratch::new("app-context");
    let (helper, log) = fake_host(&scratch.0, true);
    let (session, mut events) = session(&helper);
    let cwd = scratch.cwd();
    let thread = new_thread(&session, "full-access", &cwd).await;
    let note = "<external_mcp_app_item-1>Created Jira issue PROJ-42</external_mcp_app_item-1>";
    let inputs = log.with_extension("log.inputs");
    let last_input = || -> serde_json::Value {
        let text = std::fs::read_to_string(&inputs).unwrap();
        serde_json::from_str(text.lines().last().unwrap()).unwrap()
    };
    let with_note = |n: u32, text: &str| {
        let mut input = turn(n, &thread, text, "full-access", &cwd);
        input.app_context.push(conn_provider::AppContextEntry {
            key: "mcp_app_item-1".into(),
            text: "Created Jira issue PROJ-42".into(),
        });
        input
    };
    let result = serde_json::json!({"type":"result","subtype":"success","is_error":false,
        "result":"done","duration_ms":1,"duration_api_ms":1,"num_turns":1,"total_cost_usd":0,
        "usage":{},"modelUsage":{}});
    let set_frames = |frames: serde_json::Value| {
        std::fs::write(log.with_extension("log.frames"), frames.to_string()).unwrap();
    };

    // The first turn carries the note before the prompt, and is interrupted.
    session
        .start_turn(with_note(1, "What did the app report?"))
        .await
        .unwrap();
    let turn_id = running_turn_id(&mut events).await;
    assert_eq!(
        last_input()["message"]["content"],
        serde_json::json!([{"type":"text","text":note},
            {"type":"text","text":"What did the app report?"}])
    );
    session
        .interrupt_turn(InterruptInput {
            provider_thread: thread.clone(),
            provider_turn_id: turn_id.as_str().into(),
        })
        .await
        .unwrap();
    assert_eq!(
        until(&mut events, is_terminal).await.last().unwrap()["status"],
        "interrupted"
    );

    // The interrupted turn never took the note in, so the next turn offers it again.
    set_frames(serde_json::json!([result]));
    session.start_turn(with_note(2, "Again?")).await.unwrap();
    assert!(last_input().to_string().contains("PROJ-42"));
    assert_eq!(
        until(&mut events, is_terminal).await.last().unwrap()["status"],
        "completed"
    );

    // A completed turn put it in the history: an unchanged note is not sent again.
    set_frames(serde_json::json!([
        {"type":"system","subtype":"compact_boundary","compact_metadata":{"trigger":"auto","pre_tokens":10}},
        result
    ]));
    session.start_turn(with_note(3, "And now?")).await.unwrap();
    assert_eq!(last_input()["message"]["content"], "And now?");
    assert_eq!(
        until(&mut events, is_terminal).await.last().unwrap()["status"],
        "completed"
    );

    // Compaction dropped it from the history, so it goes again.
    set_frames(serde_json::json!([]));
    session
        .start_turn(with_note(4, "After compaction?"))
        .await
        .unwrap();
    assert!(last_input().to_string().contains("PROJ-42"));
    let turn_id = running_turn_id(&mut events).await;

    // A steer sends what the running turn has not offered, once (T3's steer path).
    let steer = |text: &str, note: &str| conn_provider::SteerInput {
        thread_id: "thread-live".into(),
        run_id: "run-4".into(),
        provider_thread: thread.clone(),
        provider_turn_id: turn_id.as_str().into(),
        message: conn_provider::TurnMessage {
            created_by: conn_contract::OrchestrationV2Actor::User,
            creation_source: conn_contract::OrchestrationV2CreationSource::Web,
            scheduled_task_id: None,
            sender_thread_id: None,
            message_id: format!("steer-{text}").as_str().into(),
            text: text.into(),
            attachments: vec![],
        },
        model_selection: None,
        app_context: vec![conn_provider::AppContextEntry {
            key: "mcp_app_item-1".into(),
            text: note.into(),
        }],
    };
    session
        .steer_turn(steer("same", "Created Jira issue PROJ-42"))
        .await
        .unwrap();
    assert_eq!(last_input()["message"]["content"], "same");
    session
        .steer_turn(steer("new", "Created Jira issue PROJ-44"))
        .await
        .unwrap();
    assert!(last_input().to_string().contains("PROJ-44"));
    session
        .steer_turn(steer("again", "Created Jira issue PROJ-44"))
        .await
        .unwrap();
    assert_eq!(last_input()["message"]["content"], "again");
    // A steer the SDK refused offered nothing: its retry carries the note again.
    assert!(
        session
            .steer_turn(steer("refuse me", "Created Jira issue PROJ-46"))
            .await
            .is_err()
    );
    session
        .steer_turn(steer("retry", "Created Jira issue PROJ-46"))
        .await
        .unwrap();
    assert!(
        last_input().to_string().contains("PROJ-46"),
        "{}",
        last_input()
    );

    // Pass-4 gate finding 5: the app removed note 1. A steer that carries note 2 replaces the
    // turn's offer with the app's notes, so note 1 coming back is sent again (T3's
    // `commitOffer`).
    let mut only_two = steer("drop one", "unused");
    only_two.app_context = vec![conn_provider::AppContextEntry {
        key: "mcp_app_item-2".into(),
        text: "Opened PR #9".into(),
    }];
    session.steer_turn(only_two.clone()).await.unwrap();
    assert!(last_input().to_string().contains("Opened PR #9"));
    let mut both = steer("both", "Created Jira issue PROJ-46");
    both.app_context.extend(only_two.app_context);
    session.steer_turn(both).await.unwrap();
    let sent = last_input().to_string();
    assert!(
        sent.contains("PROJ-46") && !sent.contains("Opened PR #9"),
        "{sent}"
    );

    // Round-2 gate finding 6: the turn completes, then the SDK refuses a steer it raced. The
    // refused note never reached Claude, so the next turn sends it.
    assert!(
        session
            .steer_turn(steer("refuse after done", "Created Jira issue PROJ-47"))
            .await
            .is_err()
    );
    assert_eq!(
        until(&mut events, is_terminal).await.last().unwrap()["status"],
        "completed"
    );
    let mut next = with_note(5, "After the refusal?");
    next.app_context[0].text = "Created Jira issue PROJ-47".into();
    session.start_turn(next).await.unwrap();
    assert!(
        last_input().to_string().contains("PROJ-47"),
        "{}",
        last_input()
    );
    session.close().await;
}

/// Claude reports `conn` unavailable at registration (a session resumed before `/mcp` was
/// ready): the session asks the SDK to reconnect it once, and not again on later turns.
#[tokio::test(flavor = "current_thread")]
async fn an_unavailable_conn_server_is_reconnected_once() {
    if !node_available() {
        eprintln!("skipped: no node");
        return;
    }
    let scratch = Scratch::new("mcp-reconnect");
    let (helper, log) = fake_host(&scratch.0, true);
    std::fs::write(
        log.with_extension("log.mcp"),
        r#"{"added":["conn"],"removed":[],"errors":{"conn":"connection refused"}}"#,
    )
    .unwrap();
    // Each turn ends, so the second one reuses the query.
    std::fs::write(
        log.with_extension("log.frames"),
        r#"[{"type":"result","subtype":"success","is_error":false,"result":"ok","duration_ms":1,"duration_api_ms":1,"num_turns":1,"total_cost_usd":0,"usage":{},"modelUsage":{}}]"#,
    )
    .unwrap();
    let (tx, mut events) = mpsc::channel(crate::session::EVENT_CAPACITY);
    let session = ClaudeSession::open(
        "provider-session-reconnect".into(),
        "claudeAgent",
        no_home_config(),
        helper.clone(),
        tx,
        vec![conn_provider::McpServer {
            device_tools: false,
            name: crate::launch::T3_MCP_SERVER.into(),
            url: "http://127.0.0.1:9/mcp".into(),
            headers: vec![],
        }],
        Default::default(),
    );
    let cwd = scratch.cwd();
    let thread = new_thread(&session, "full-access", &cwd).await;
    for (n, text) in [(1, "one"), (2, "two")] {
        session
            .start_turn(turn(n, &thread, text, "full-access", &cwd))
            .await
            .unwrap();
        until(&mut events, is_terminal).await;
    }
    let lines = std::fs::read_to_string(&log).unwrap();
    assert_eq!(lines.matches("open ").count(), 1, "{lines}");
    let calls: Vec<String> = std::fs::read_to_string(&log)
        .unwrap()
        .lines()
        .filter(|l| l.starts_with("call ") && l.contains("Mcp"))
        .map(str::to_string)
        .collect();
    assert_eq!(
        calls,
        ["call setMcpServers", "call reconnectMcpServer"],
        "one registration, one reconnect, nothing on the reused query"
    );
}

fn api_error() -> serde_json::Value {
    serde_json::json!({"type":"result","subtype":"success","is_error":true,"terminal_reason":"api_error",
        "result":"Root turn failed","duration_ms":1,"duration_api_ms":1,"num_turns":1,"usage":{},
        "modelUsage":{},"total_cost_usd":0})
}

/// The last `subagent.updated` status for a native task id.
fn workflow_status(seen: &[serde_json::Value], task_id: &str) -> serde_json::Value {
    seen.iter()
        .rev()
        .find(|e| e["subagent"]["nativeTaskRef"]["nativeId"] == task_id)
        .map(|e| e["subagent"]["status"].clone())
        .unwrap_or_default()
}

/// The spawned `stopTask` reaches the host a moment after the terminal event; under a loaded
/// test run that moment can pass a second. The host logs `call stopTask` before its `stop`
/// line, so wait for the `stop` line itself.
async fn logged_stops(log: &Path) -> Vec<String> {
    for _ in 0..1000 {
        let text = std::fs::read_to_string(log).unwrap_or_default();
        if text.lines().any(|l| l.starts_with("stop ")) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .filter(|l| l.starts_with("stop "))
        .map(str::to_string)
        .collect()
}

/// `ClaudeAdapterV2`: a root that fails stops its run's live workflow through the query and
/// settles the coordinator `failed`; a later manual Stop finds nothing running.
#[tokio::test(flavor = "current_thread")]
async fn a_failed_root_stops_its_runs_workflow() {
    use conn_provider::StopTaskInput;
    if !node_available() {
        return;
    }
    let dir = Scratch::new("failed-root-workflow");
    let (helper, log) = fake_host(&dir.0, true);
    let (session, mut events) = session(&helper);
    let cwd = dir.cwd();
    let thread = new_thread(&session, "full-access", &cwd).await;
    std::fs::write(
        log.with_extension("log.frames"),
        serde_json::json!([api_error()]).to_string(),
    )
    .unwrap();
    session
        .start_turn(turn(1, &thread, "workflow", "full-access", &cwd))
        .await
        .unwrap();
    let seen = until(&mut events, is_terminal).await;
    assert_eq!(seen.last().unwrap()["status"], "failed");
    assert_eq!(workflow_status(&seen, "wf1"), "failed");
    assert_eq!(logged_stops(&log).await, ["stop [\"wf1\"]"]);
    session
        .stop_task(StopTaskInput {
            provider_thread: thread,
            task_id: "wf1".into(),
        })
        .await
        .unwrap_err();
    session.close().await;
    helper.stop_if_idle().await;
}

/// An SDK that never answers `stopTask` must not hold the root's settlement.
#[tokio::test(flavor = "current_thread")]
async fn an_unanswered_workflow_stop_lets_the_root_settle() {
    if !node_available() {
        return;
    }
    let dir = Scratch::new("failed-root-hung-stop");
    let (helper, log) = fake_host(&dir.0, true);
    let (session, mut events) = session(&helper);
    let cwd = dir.cwd();
    let thread = new_thread(&session, "full-access", &cwd).await;
    std::fs::write(log.with_extension("log.hang-stop"), "").unwrap();
    std::fs::write(
        log.with_extension("log.frames"),
        serde_json::json!([api_error()]).to_string(),
    )
    .unwrap();
    session
        .start_turn(turn(1, &thread, "workflow", "full-access", &cwd))
        .await
        .unwrap();
    let seen = tokio::time::timeout(Duration::from_secs(5), until(&mut events, is_terminal))
        .await
        .expect("the root settles while stopTask is unanswered");
    assert_eq!(seen.last().unwrap()["status"], "failed");
    assert_eq!(workflow_status(&seen, "wf1"), "failed");
    assert_eq!(logged_stops(&log).await, ["stop [\"wf1\"]"]);
    session.close().await;
    helper.stop_if_idle().await;
}

/// A completed root keeps its background workflow running, and a failed later run leaves
/// the earlier run's workflow alone.
#[tokio::test(flavor = "current_thread")]
async fn a_failed_root_leaves_another_runs_workflow_running() {
    if !node_available() {
        return;
    }
    let dir = Scratch::new("failed-root-other-run");
    let (helper, log) = fake_host(&dir.0, true);
    let (session, mut events) = session(&helper);
    let cwd = dir.cwd();
    let thread = new_thread(&session, "full-access", &cwd).await;
    session
        .start_turn(turn(1, &thread, "workflow-background", "full-access", &cwd))
        .await
        .unwrap();
    let seen = until(&mut events, is_terminal).await;
    assert_eq!(seen.last().unwrap()["status"], "completed");
    assert_eq!(workflow_status(&seen, "wf1"), "running");
    std::fs::write(
        log.with_extension("log.frames"),
        serde_json::json!([api_error()]).to_string(),
    )
    .unwrap();
    session
        .start_turn(turn(2, &thread, "two", "full-access", &cwd))
        .await
        .unwrap();
    let seen = until(&mut events, is_terminal).await;
    assert_eq!(seen.last().unwrap()["status"], "failed");
    assert_eq!(workflow_status(&seen, "wf1"), serde_json::Value::Null);
    assert!(session.has_pending_background_work());
    let text = std::fs::read_to_string(&log).unwrap();
    assert!(!text.contains("call stopTask"), "{text}");
    session.close().await;
    helper.stop_if_idle().await;
}

/// A stopped root closes its query; the workflow ends `cancelled` without a `stopTask`.
#[tokio::test(flavor = "current_thread")]
async fn an_interrupted_root_cancels_its_workflow_without_stop_task() {
    if !node_available() {
        return;
    }
    let dir = Scratch::new("interrupted-root-workflow");
    let (helper, log) = fake_host(&dir.0, true);
    let (session, mut events) = session(&helper);
    let cwd = dir.cwd();
    let thread = new_thread(&session, "full-access", &cwd).await;
    session
        .start_turn(turn(1, &thread, "workflow", "full-access", &cwd))
        .await
        .unwrap();
    let turn_id = running_turn_id(&mut events).await;
    let mut seen = until(&mut events, |e| e["type"] == "subagent.updated").await;
    session
        .interrupt_turn(InterruptInput {
            provider_thread: thread.clone(),
            provider_turn_id: turn_id.as_str().into(),
        })
        .await
        .unwrap();
    seen.extend(until(&mut events, is_terminal).await);
    assert_eq!(seen.last().unwrap()["status"], "interrupted");
    assert_eq!(workflow_status(&seen, "wf1"), "cancelled");
    let text = std::fs::read_to_string(&log).unwrap();
    assert!(!text.contains("call stopTask"), "{text}");
    session.close().await;
    helper.stop_if_idle().await;
}

const MEMBER_ANSWER: &str = "Reviewed both migrations. The second one needs an index.";

/// A member transcript's assistant line, as Claude writes it.
fn member_line(uuid: &str, message_id: &str, text: &str) -> String {
    let line = serde_json::json!({"type":"assistant","effort":"high","uuid":uuid,"message":{
        "id":message_id,"role":"assistant","stop_reason":"end_turn","content":[{"type":"text","text":text}]}});
    format!("{line}\n")
}

/// A `workflow_agent` progress entry for the one member, `a1`.
fn member_entry(state: &str, attempt: u64, result: Option<&str>) -> serde_json::Value {
    let mut entry = serde_json::json!({"type":"workflow_agent","index":0,"label":"Reviewer",
        "state":state,"attempt":attempt,"startedAt":attempt * 10,"model":"claude-sonnet-4-6",
        "agentId":"a1","promptPreview":"Inspect code"});
    if state == "done" {
        entry["lastProgressAt"] = serde_json::json!(attempt * 10 + 5);
    }
    if let Some(result) = result {
        entry["resultPreview"] = serde_json::json!(result);
    }
    entry
}

/// Where the member's transcript sits, and how the session finds Claude's config folder.
enum MemberFile {
    /// `<config>/projects/workflow/agent-a1.jsonl`, the config folder as the `homePath` setting.
    Written(String),
    /// No transcript.
    Missing,
    /// A FIFO in the transcript's place. A writer waits for a reader and sends an answer.
    Fifo,
    /// The transcript under a relative `CLAUDE_CONFIG_DIR` in the instance environment, which
    /// the CLI resolves from the session cwd.
    RelativeConfig(String),
}

/// The assistant messages (id, text) a workflow member's child thread got, in order. The
/// member reports `progress` (one frame per entry), then the workflow and root complete.
async fn member_messages(
    name: &str,
    file: MemberFile,
    progress: &[serde_json::Value],
) -> Vec<(String, String)> {
    member_messages_flushed(name, file, progress, None).await.1
}

/// [`member_messages`], and with `flush`, a transcript line appended once the turn ended: the
/// messages until the terminal event, then all of them once one shows `flush`'s text.
async fn member_messages_flushed(
    name: &str,
    file: MemberFile,
    progress: &[serde_json::Value],
    flush: Option<(&str, &str)>,
) -> (Vec<(String, String)>, Vec<(String, String)>) {
    use serde_json::{Value, json};
    let dir = Scratch::new(name);
    let relative = matches!(file, MemberFile::RelativeConfig(_));
    let config = dir
        .0
        .join(if relative { "claude-config" } else { "config" });
    let transcripts = config.join("projects/workflow");
    std::fs::create_dir_all(&transcripts).unwrap();
    let transcript = transcripts.join("agent-a1.jsonl");
    match &file {
        MemberFile::Written(text) | MemberFile::RelativeConfig(text) => {
            std::fs::write(&transcript, text).unwrap();
        }
        MemberFile::Missing => {}
        MemberFile::Fifo => {
            let made = std::process::Command::new("mkfifo")
                .arg(&transcript)
                .status()
                .unwrap();
            assert!(made.success());
            let fifo = transcript.clone();
            // Never joined: with no reader it waits until the test process ends.
            std::thread::spawn(move || {
                use std::io::Write;
                if let Ok(mut pipe) = std::fs::OpenOptions::new().write(true).open(fifo) {
                    let _ =
                        pipe.write_all(member_line("pipe", "msg_pipe", "From a pipe").as_bytes());
                }
            });
        }
    }

    let (helper, log) = fake_host(&dir.0, true);
    let (tx, mut events) = mpsc::channel(crate::session::EVENT_CAPACITY);
    let config = if relative {
        ClaudeConfig {
            instance_env: vec![("CLAUDE_CONFIG_DIR".to_owned(), "claude-config".to_owned())].into(),
            ..ClaudeConfig::default()
        }
    } else {
        ClaudeConfig {
            home_path: Some(config),
            ..ClaudeConfig::default()
        }
    };
    let session = ClaudeSession::open(
        "provider-sixth".into(),
        "claudeAgent",
        config,
        helper.clone(),
        tx,
        vec![],
        Default::default(),
    );
    let cwd = dir.cwd();
    let thread = new_thread(&session, "full-access", &cwd).await;
    let mut frames = Vec::new();
    for line in include_str!("../testdata/cli/e16_workflow.ndjson").lines() {
        let envelope: Value = serde_json::from_str(line).unwrap();
        let mut msg = envelope["msg"].clone();
        if envelope["dir"] != "in" || msg["subtype"] == "task_progress" {
            continue;
        }
        if msg["uuid"] == "wf-4" {
            msg["tool_use_result"]["transcriptDir"] = json!(transcripts);
            frames.push(msg);
            for (n, entry) in progress.iter().enumerate() {
                frames.push(
                    json!({"type":"system","subtype":"task_progress","uuid":format!("member-{n}"),
                    "task_id":"wf1","tool_use_id":"tool-workflow","description":"Review",
                    "workflow_progress":[entry]}),
                );
            }
            continue;
        }
        let done = msg["uuid"] == "wf-7";
        frames.push(msg);
        if done {
            break;
        }
    }
    frames.push(json!({"type":"result","subtype":"success","is_error":false,"result":"Review complete",
        "duration_ms":1,"duration_api_ms":1,"num_turns":1,"usage":{},"modelUsage":{},"total_cost_usd":0}));
    std::fs::write(log.with_extension("log.frames"), json!(frames).to_string()).unwrap();
    session
        .start_turn(turn(1, &thread, "inspect", "full-access", &cwd))
        .await
        .unwrap();
    let mut seen = until(&mut events, is_terminal).await;
    assert_eq!(seen.last().unwrap()["status"], "completed");
    let at_terminal = seen.len();
    if let Some((line, text)) = flush {
        use std::io::Write;
        let mut handle = std::fs::OpenOptions::new()
            .append(true)
            .open(&transcript)
            .unwrap();
        handle.write_all(line.as_bytes()).unwrap();
        // Bounded: without the reread the text never comes.
        let flushed = until(&mut events, |e| e["message"]["text"] == text);
        if let Ok(more) = tokio::time::timeout(Duration::from_secs(10), flushed).await {
            seen.extend(more);
        }
    }
    let coordinator = seen
        .iter()
        .rev()
        .find(|e| e["subagent"]["workflow"]["runHandles"]["transcriptDir"] == json!(transcripts))
        .unwrap();
    let member = &coordinator["subagent"]["workflow"]["agents"][0];
    assert_eq!(member["agentId"], "a1");
    let messages = |events: &[serde_json::Value]| -> Vec<(String, String)> {
        events
            .iter()
            .map(|e| &e["message"])
            .filter(|m| m["threadId"] == member["childThreadId"] && m["role"] == "assistant")
            .map(|m| {
                (
                    m["id"].as_str().unwrap().to_owned(),
                    m["text"].as_str().unwrap().to_owned(),
                )
            })
            .collect()
    };
    let (before, all) = (messages(&seen[..at_terminal]), messages(&seen));
    session.close().await;
    helper.stop_if_idle().await;
    (before, all)
}

fn texts(messages: Vec<(String, String)>) -> Vec<String> {
    messages.into_iter().map(|(_, text)| text).collect()
}

/// The member settles once, with the excerpt "Looks good".
fn settles_once() -> [serde_json::Value; 2] {
    [
        member_entry("start", 1, None),
        member_entry("done", 1, Some("Looks good")),
    ]
}

/// `ClaudeAdapterV2`'s member transcript reader: a settled workflow member's child shows the
/// answer from its transcript, not the progress excerpt that contradicts it.
#[tokio::test(flavor = "current_thread")]
async fn a_settled_workflow_member_shows_its_transcript_answer() {
    if !node_available() {
        return;
    }
    let written = MemberFile::Written(member_line("wf-line-1", "msg_a1", MEMBER_ANSWER));
    let shown = member_messages("member-transcript", written, &settles_once()).await;
    assert_eq!(texts(shown), [MEMBER_ANSWER]);
    // Without a readable transcript the progress excerpt stands in, once.
    let shown = member_messages("member-excerpt", MemberFile::Missing, &settles_once()).await;
    assert_eq!(
        texts(shown),
        ["Partial answer from workflow progress:\n\nLooks good"]
    );
}

/// `readContainedWorkflowFile` opens the leaf with `O_NONBLOCK` and reads only a regular file:
/// a FIFO in the transcript's place neither blocks the session nor feeds it an answer.
#[tokio::test(flavor = "current_thread")]
async fn a_transcript_that_is_not_a_regular_file_is_not_read() {
    if !node_available() {
        return;
    }
    let shown = member_messages("member-fifo", MemberFile::Fifo, &settles_once()).await;
    assert_eq!(
        texts(shown),
        ["Partial answer from workflow progress:\n\nLooks good"]
    );
}

/// `!textShown && !resultShown`: a member that settled with nothing to show shows the excerpt
/// that arrives later, once.
#[tokio::test(flavor = "current_thread")]
async fn a_late_excerpt_is_shown_once() {
    if !node_available() {
        return;
    }
    let progress = [
        member_entry("start", 1, None),
        member_entry("done", 1, None),
        member_entry("done", 1, Some("Late excerpt")),
        member_entry("done", 1, Some("Changed excerpt")),
    ];
    let shown = member_messages("member-late-excerpt", MemberFile::Missing, &progress).await;
    assert_eq!(
        texts(shown),
        ["Partial answer from workflow progress:\n\nLate excerpt"]
    );
}

/// `ClaudeAdapterV2.test.ts` "reads a settled workflow member's transcript to its end past the
/// read cap": 80 long early messages, then `FINAL ANSWER`. All 81 show, in order, and no
/// excerpt.
#[tokio::test(flavor = "current_thread")]
async fn a_long_transcript_keeps_its_final_answer() {
    if !node_available() {
        return;
    }
    let filler = "x".repeat(16 * 1024);
    let mut transcript: String = (0..80)
        .map(|n| {
            member_line(
                &format!("line-early-{n}"),
                &format!("msg_early_{n}"),
                &format!("{n} {filler}"),
            )
        })
        .collect();
    transcript.push_str(&member_line("line-final", "msg_final", "FINAL ANSWER"));
    let shown = member_messages(
        "member-long-transcript",
        MemberFile::Written(transcript),
        &settles_once(),
    )
    .await;
    let mut expected: Vec<String> = (0..80).map(|n| format!("{n} {filler}")).collect();
    expected.push("FINAL ANSWER".to_owned());
    assert_eq!(texts(shown), expected);
}

/// Transcript lines keep their item ids across attempts (`nativeItemId: line.uuid`): a retry
/// that reads the same transcript updates the answer instead of adding a second one.
#[tokio::test(flavor = "current_thread")]
async fn a_retry_does_not_duplicate_transcript_answers() {
    if !node_available() {
        return;
    }
    let progress = [
        member_entry("start", 1, None),
        member_entry("done", 1, Some("First")),
        member_entry("start", 2, None),
        member_entry("done", 2, Some("Second")),
    ];
    let written = MemberFile::Written(member_line("wf-line-1", "msg_a1", MEMBER_ANSWER));
    let shown = member_messages("member-retry", written, &progress).await;
    let mut ids: Vec<&str> = shown.iter().map(|(id, _)| id.as_str()).collect();
    ids.dedup();
    assert_eq!(ids.len(), 1, "{shown:?}");
    assert_eq!(shown.last().unwrap().1, MEMBER_ANSWER);
}

/// `ClaudeAdapterV2` reads transcripts under the query's own `CLAUDE_CONFIG_DIR`, resolved from
/// the session cwd when relative.
#[tokio::test(flavor = "current_thread")]
async fn transcripts_are_read_under_the_querys_config_dir() {
    if !node_available() {
        return;
    }
    let file = MemberFile::RelativeConfig(member_line("wf-line-1", "msg_a1", MEMBER_ANSWER));
    let shown = member_messages("member-relative-config", file, &settles_once()).await;
    assert_eq!(texts(shown), [MEMBER_ANSWER]);
}

/// The final flush window does not hold the query: while a member's reread waits out the
/// window, the driver keeps taking frames (the root settles first), and the reread then shows
/// the line Claude flushed in the meantime instead of the excerpt.
#[tokio::test(flavor = "current_thread")]
async fn the_flush_wait_keeps_the_driver_draining() {
    if !node_available() {
        return;
    }
    // Settled a second from now, so the window is still open when the coordinator ends.
    let mut done = member_entry("done", 1, Some("Looks good"));
    done["lastProgressAt"] = serde_json::json!(conn_support::time::now_ms() + 1000);
    let mut pre_tool = member_line("wf-line-1", "msg_a1", "Let me look.");
    pre_tool = pre_tool.replace("end_turn", "tool_use");
    let final_line = member_line("wf-line-2", "msg_a2", "FINAL ANSWER");
    let (before, all) = member_messages_flushed(
        "member-flush-drain",
        MemberFile::Written(pre_tool),
        &[member_entry("start", 1, None), done],
        Some((&final_line, "FINAL ANSWER")),
    )
    .await;
    assert_eq!(texts(before), ["Let me look."]);
    assert_eq!(texts(all), ["Let me look.", "FINAL ANSWER"]);
}

#[tokio::test(flavor = "current_thread")]
async fn continuous_deltas_flush_before_result_and_clear_updates_the_resume_id() {
    let dir = Scratch::new("audit-stream-continuous");
    let (helper, _) = fake_host(&dir.0, true);
    let (session, mut events) = session(&helper);
    let cwd = dir.cwd();
    let thread = new_thread(&session, "full-access", &cwd).await;
    session
        .start_turn(turn(1, &thread, "audit_stream", "full-access", &cwd))
        .await
        .unwrap();
    let seen = until(&mut events, is_terminal).await;
    let messages: Vec<_> = seen
        .iter()
        .filter(|e| e["type"] == "message.updated")
        .map(|e| (&e["message"]["streaming"], &e["message"]["text"]))
        .collect();
    assert!(
        messages
            .iter()
            .any(|(_, t)| t.as_str().is_some_and(|s| s.len() == 40))
    );
    assert!(
        messages
            .iter()
            .any(|(streaming, text)| streaming.as_bool() == Some(true)
                && text.as_str().is_some_and(|t| t.len() < 40))
    );
    session
        .start_turn(turn(2, &thread, "/clear", "full-access", &cwd))
        .await
        .unwrap();
    let seen = until(&mut events, is_terminal).await;
    let retained = seen
        .iter()
        .rev()
        .find(|e| e["type"] == "provider_thread.updated")
        .unwrap();
    assert_eq!(
        retained["providerThread"]["nativeThreadRef"]["nativeId"],
        "cleared-native-session"
    );
    session.close().await;
    helper.stop_if_idle().await;
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires npm ci in helpers/sdk-host"]
async fn native_sdk_fork_rollback_keeps_the_remapped_head() {
    use conn_contract::{from_json, to_json};
    use conn_provider::{ForkThreadInput, RollbackTarget, RollbackThreadInput};
    use serde_json::json;
    let dir = Scratch::new("audit-sdk-fork");
    let home = dir.0.join("testclaude");
    let helperpath =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../helpers/sdk-host/index.mjs");
    let cmd = HelperCommand::from_path(helperpath);
    let helper = claude_host(cmd.clone(), "claudeAgent");
    let (tx, _rx) = mpsc::channel(crate::session::EVENT_CAPACITY);
    let config = ClaudeConfig {
        home_path: Some(home.clone()),
        helper: cmd,
        ..Default::default()
    };
    let session = ClaudeSession::open(
        "session".into(),
        "claudeAgent",
        config,
        helper.clone(),
        tx,
        vec![],
        Default::default(),
    );
    let thread = new_thread(&session, "full-access", &dir.cwd()).await;
    let j = to_json(&thread);
    let native = j["nativeThreadRef"]["nativeId"].as_str().unwrap();
    let project = home.join("projects/-repo");
    std::fs::create_dir_all(&project).unwrap();
    let u = "aaaaaaaa-0000-4000-8000-000000000001";
    let a = "aaaaaaaa-0000-4000-8000-000000000002";
    let entries = [
        json!({"type":"user","uuid":u,"parentUuid":null,"sessionId":native,"cwd":"/repo","isSidechain":false,"timestamp":"2026-10-01T00:00:00.000Z","message":{"role":"user","content":"inherited question"}}),
        json!({"type":"assistant","uuid":a,"parentUuid":u,"sessionId":native,"cwd":"/repo","isSidechain":false,"timestamp":"2026-10-01T00:00:00.000Z","message":{"role":"assistant","content":[{"type":"text","text":"inherited answer"}]}}),
    ];
    std::fs::write(
        project.join(format!("{native}.jsonl")),
        entries
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n"),
    )
    .unwrap();
    let fork = session
        .fork_thread(ForkThreadInput {
            source_provider_thread: from_json(j.clone()).unwrap(),
            source_provider_turns: vec![],
            provider_turn_id: None,
            target_thread_id: "fork".into(),
            owner_node_id: None,
            model_selection: None,
            runtime_policy: None,
        })
        .await
        .unwrap();
    let f = to_json(&fork);
    let fid = f["nativeThreadRef"]["nativeId"].as_str().unwrap();
    let path = project.join(format!("{fid}.jsonl"));
    let content = std::fs::read_to_string(path).unwrap();
    assert!(content.contains("inherited answer"));
    let remap = content
        .lines()
        .filter_map(|s| serde_json::from_str::<serde_json::Value>(s).ok())
        .find(|r| r["type"] == "assistant")
        .unwrap()["uuid"]
        .clone();
    let rollback = session
        .rollback_thread(RollbackThreadInput {
            provider_thread: fork,
            target: RollbackTarget::ThreadStart {
                checkpoint_id: "start".into(),
            },
            provider_thread_turns: vec![],
        })
        .await
        .unwrap();
    let r = to_json(&rollback.provider_thread);
    assert_ne!(remap, a);
    assert_eq!(f["nativeThreadRef"], r["nativeThreadRef"]);
    assert_eq!(r["nativeConversationHeadRef"]["nativeId"], remap);
    session.close().await;
    helper.stop_if_idle().await;
}

#[tokio::test(flavor = "current_thread")]
async fn reopening_keeps_the_inline_attachment_budget() {
    use conn_contract::{from_json, to_json};
    use serde_json::{Value, json};
    let dir = Scratch::new("audit-retained-budget");
    let (helper, log) = fake_host(&dir.0, true);
    let (tx, _events) = mpsc::channel(crate::session::EVENT_CAPACITY);
    let config = ClaudeConfig {
        attachments_dir: Some(dir.0.clone()),
        ..no_home_config()
    };
    let session = ClaudeSession::open(
        "fresh-session".into(),
        "claudeAgent",
        config,
        helper.clone(),
        tx,
        vec![],
        Default::default(),
    );
    let thread = new_thread(&session, "full-access", &dir.cwd()).await;
    let mut j = to_json(&thread);
    j["nativeMetadata"] = json!({"claudeAttachmentBudget":{"bytesUsed":crate::attachments::BUDGET_BYTES,"pagesUsed":0}});
    let thread = from_json(j).unwrap();
    let png = b"synthetic image";
    std::fs::write(dir.0.join("x1.png"), png).unwrap();
    let mut input = turn(2, &thread, "look", "full-access", &dir.cwd());
    input.message.attachments=vec![from_json(json!({"id":"x1","type":"image","name":"x1.png","mimeType":"image/png","sizeBytes":png.len()})).unwrap()];
    session.start_turn(input).await.unwrap();
    let sent: Value = serde_json::from_str(
        std::fs::read_to_string(log.with_extension("log.inputs"))
            .unwrap()
            .lines()
            .next()
            .unwrap(),
    )
    .unwrap();
    let image = &sent["message"]["content"][0];
    assert_eq!(image["type"], "text");
    session.close().await;
    helper.stop_if_idle().await;
}

#[tokio::test(flavor = "current_thread")]
async fn an_unanswered_request_and_an_unrecovered_retry_end_their_turn() {
    for (text, code) in [
        ("request-silence", "claude_request_unanswered"),
        ("retry-silence", "api_error_503"),
    ] {
        let dir = Scratch::new(text);
        let (helper, _) = fake_host(&dir.0, true);
        let (session, mut events) = session(&helper);
        let session = session.with_retry_budget(Duration::from_millis(50));
        let cwd = dir.cwd();
        let thread = new_thread(&session, "full-access", &cwd).await;
        session
            .start_turn(turn(1, &thread, text, "full-access", &cwd))
            .await
            .unwrap();
        let seen = until(&mut events, is_terminal).await;
        let terminal = seen.iter().find(|e| e["type"] == "turn.terminal").unwrap();
        assert_eq!(terminal["status"], "failed");
        assert_eq!(terminal["failure"]["code"], code);
        session.close().await;
        helper.stop_if_idle().await;
    }
}

/// T3's "keeps a turn whose API retries keep arriving past the retry budget" (#48013).
#[tokio::test(flavor = "current_thread")]
async fn a_turn_whose_retries_keep_arriving_outlives_the_retry_budget() {
    let dir = Scratch::new("retry-repeatedly");
    let (helper, _) = fake_host(&dir.0, true);
    let (session, mut events) = session(&helper);
    // Six attempts 60 ms apart span 300 ms, three times the budget.
    let budget = Duration::from_millis(100);
    let session = session.with_retry_budget(budget);
    let cwd = dir.cwd();
    let thread = new_thread(&session, "full-access", &cwd).await;
    let started = tokio::time::Instant::now();
    session
        .start_turn(turn(1, &thread, "retry-repeatedly", "full-access", &cwd))
        .await
        .unwrap();
    let seen = until(&mut events, is_terminal).await;
    let terminal = seen.iter().find(|e| e["type"] == "turn.terminal").unwrap();
    // Silence after the last attempt still fails the turn, with that attempt's retry.
    assert_eq!(terminal["status"], "failed");
    assert_eq!(terminal["failure"]["code"], "unknown");
    assert!(
        started.elapsed() >= Duration::from_millis(300) + budget,
        "an actively retrying turn hit the budget after {:?}",
        started.elapsed()
    );
    let last_attempt = seen
        .iter()
        .filter_map(|e| e["turnItem"]["retry"]["attempt"].as_i64())
        .max();
    assert_eq!(last_attempt, Some(6));
    session.close().await;
    helper.stop_if_idle().await;
}

async fn opens(log: &Path, count: usize) -> Vec<String> {
    for _ in 0..100 {
        let opens: Vec<String> = std::fs::read_to_string(log)
            .unwrap_or_default()
            .lines()
            .filter(|l| l.starts_with("open "))
            .map(str::to_owned)
            .collect();
        if opens.len() >= count {
            return opens;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the host did not open {count} queries");
}

/// A turn whose CLI was told the native thread has no turns yet (T3's attached-turn harness).
fn fresh_turn(
    n: u32,
    thread: &conn_contract::ProviderThread,
    text: &str,
    cwd: &str,
) -> conn_provider::TurnInput {
    let mut input = turn(n, thread, text, "full-access", cwd);
    input.native_thread_has_turns = Some(false);
    input
}

fn dropped(seen: &[serde_json::Value]) -> Option<bool> {
    seen.iter()
        .rev()
        .find(|e| e["type"] == "provider_turn.updated")
        .and_then(|e| e["providerTurn"]["promptDropped"].as_bool())
}

/// T3's "marks an attached turn promptDropped and opens fresh when a new Claude process exits
/// before init" (#48908).
#[tokio::test(flavor = "current_thread")]
async fn a_fresh_cli_that_exits_before_init_drops_its_prompt_and_the_retry_opens_fresh() {
    let dir = Scratch::new("exit-before-init");
    let (helper, log) = fake_host(&dir.0, true);
    let (session, mut events) = session(&helper);
    let cwd = dir.cwd();
    let thread = new_thread(&session, "full-access", &cwd).await;
    session
        .start_turn(fresh_turn(1, &thread, "exit-before-init", &cwd))
        .await
        .unwrap();
    let seen = until(&mut events, is_terminal).await;
    assert_eq!(seen.last().unwrap()["status"], "failed");
    assert_eq!(dropped(&seen), Some(true));

    // This CLI wrote its session at init, so the next query resumes it.
    session
        .start_turn(fresh_turn(2, &thread, "exit-after-init", &cwd))
        .await
        .unwrap();
    let seen = until(&mut events, is_terminal).await;
    assert_eq!(dropped(&seen), None);

    session
        .start_turn(fresh_turn(3, &thread, "hello", &cwd))
        .await
        .unwrap();
    let opens = opens(&log, 3).await;
    let resumed: Vec<bool> = opens.iter().map(|l| l != "open resume=-").collect();
    assert_eq!(resumed, [false, false, true], "{opens:?}");
    session.close().await;
    helper.stop_if_idle().await;
}

/// T3's "opens a fresh session after a pre-init error result even while the old stream stays
/// open" (#48908).
#[tokio::test(flavor = "current_thread")]
async fn a_pre_init_error_result_closes_the_query_and_the_retry_opens_fresh() {
    let dir = Scratch::new("pre-init-error-result");
    let (helper, log) = fake_host(&dir.0, false);
    let (session, mut events) = session(&helper);
    let cwd = dir.cwd();
    let thread = new_thread(&session, "full-access", &cwd).await;
    session
        .start_turn(fresh_turn(1, &thread, "pre-init-error-result", &cwd))
        .await
        .unwrap();
    let seen = until(&mut events, is_terminal).await;
    assert_eq!(seen.last().unwrap()["status"], "failed");
    assert_eq!(dropped(&seen), Some(true));
    session
        .start_turn(fresh_turn(2, &thread, "hello", &cwd))
        .await
        .unwrap();
    let opens = opens(&log, 2).await;
    assert_eq!(opens, ["open resume=-", "open resume=-"]);
    assert!(
        std::fs::read_to_string(&log).unwrap().contains("\nclose\n"),
        "the first query was not closed"
    );
    session.close().await;
    helper.stop_if_idle().await;
}

/// T3's "resumes in a fresh session after Claude Code reports its conversation gone" (#37610),
/// "fails the resume of a conversation Claude Code reported gone in a later provider session"
/// (#50227) and "does not wake a background continuation from Claude's conversation-not-found
/// result" (#48683).
#[tokio::test(flavor = "current_thread")]
async fn a_conversation_claude_reports_gone_starts_fresh_even_after_an_idle_out() {
    for text in ["conversation-missing", "conversation-missing-stderr"] {
        let dir = Scratch::new(text);
        let (helper, _) = fake_host(&dir.0, true);
        let missing = crate::session::MissingSessions::default();
        let open = |id: &str| {
            let (tx, events) = mpsc::channel(crate::session::EVENT_CAPACITY);
            let session = ClaudeSession::open_with_ledgers(
                id.into(),
                "claudeAgent",
                no_home_config(),
                helper.clone(),
                tx,
                vec![],
                Default::default(),
                Default::default(),
                missing.clone(),
            );
            (session, events)
        };
        let (session, mut events) = open("provider-session-missing-1");
        let cwd = dir.cwd();
        let thread = new_thread(&session, "full-access", &cwd).await;
        // A persisted turn: this query resumes.
        session
            .start_turn(turn(2, &thread, text, "full-access", &cwd))
            .await
            .unwrap();
        let seen = until(&mut events, is_terminal).await;
        assert_eq!(seen.last().unwrap()["status"], "failed", "{text}");
        if text == "conversation-missing-stderr" {
            assert!(
                seen.last().unwrap()["failure"]["message"]
                    .as_str()
                    .unwrap()
                    .starts_with("Claude Code could not find this conversation to resume."),
                "{seen:?}"
            );
        }
        // Let the end arrive, then check nothing asked for a wake.
        tokio::time::sleep(Duration::from_millis(100)).await;
        while let Ok(event) = events.try_recv() {
            let event = serde_json::to_value(&event).unwrap();
            assert_ne!(event["type"], "continuation.requested", "{text}: {event}");
        }

        // The same provider session: the next send starts fresh in the engine.
        let next = session
            .start_turn(turn(3, &thread, "hello", "full-access", &cwd))
            .await;
        assert!(
            matches!(
                &next,
                Err(ProviderError::Failed {
                    operation: "session/resume",
                    ..
                })
            ),
            "{text}: {next:?}"
        );
        session.close().await;

        // A later provider session, after the first one idled out.
        let (later, _events) = open("provider-session-missing-2");
        let resumed = later
            .resume_thread(conn_provider::ResumeThreadInput {
                provider_thread: thread.clone(),
                thread_id: Some("thread-live".into()),
                model_selection: None,
                runtime_policy: None,
            })
            .await;
        assert!(
            matches!(
                &resumed,
                Err(ProviderError::Failed {
                    operation: "session/resume",
                    ..
                })
            ),
            "{text}: a new provider session resumed a conversation Claude Code reported gone"
        );
        later.close().await;
        helper.stop_if_idle().await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_forked_skill_can_run_past_the_unanswered_request_budget() {
    use serde_json::json;
    let dir = Scratch::new("forked-skill-watch");
    let (helper, log) = fake_host(&dir.0, true);
    let (session, mut events) = session(&helper);
    let budget = Duration::from_millis(100);
    let session = session.with_retry_budget(budget);
    let cwd = dir.cwd();
    let thread = new_thread(&session, "full-access", &cwd).await;
    // The CLI reports requesting and then starts the skill in the same input batch.
    std::fs::write(format!("{}.frames", log.display()),json!([{
        "type":"system","subtype":"task_started","task_id":"forked-skill","description":"Forked skill",
        "tool_use_id":"tool-skill","task_type":"local_agent","prompt":"work"
    }]).to_string()).unwrap();
    session
        .start_turn(turn(1, &thread, "request-silence", "full-access", &cwd))
        .await
        .unwrap();
    let seen = until(&mut events, |e| {
        e["type"] == "subagent.updated" || is_terminal(e)
    })
    .await;
    assert_eq!(
        seen.last().unwrap()["type"],
        "subagent.updated",
        "the skill was accepted"
    );
    assert!(
        tokio::time::timeout(budget * 2, until(&mut events, is_terminal))
            .await
            .is_err(),
        "a healthy skill was failed as silence"
    );
    session.close().await;
    helper.stop_if_idle().await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_stop_hook_only_holds_an_active_goal_with_a_delegated_wake() {
    for (text, pending, expected) in [
        ("goal-hook", true, true),
        ("goal-hook", false, false),
        ("ordinary-hook", true, false),
    ] {
        let dir = Scratch::new(text);
        let (helper, log) = fake_host(&dir.0, true);
        let (session, mut events) = session(&helper);
        session.set_goal_stop_check(std::sync::Arc::new(move || {
            Box::pin(async move { pending })
        }));
        let cwd = dir.cwd();
        let thread = new_thread(&session, "full-access", &cwd).await;
        session
            .start_turn(turn(1, &thread, text, "full-access", &cwd))
            .await
            .unwrap();
        until(&mut events, is_terminal).await;
        let transcript = std::fs::read_to_string(log).unwrap();
        assert!(
            transcript.contains(if expected {
                r#"hook {"continue":false}"#
            } else {
                "hook {}"
            }),
            "{transcript}"
        );
        session.close().await;
        helper.stop_if_idle().await;
    }
}

/// Upstream #44311 (`2c019f21ec`): Claude Code >= 2.1.280 restores cumulative `modelUsage`
/// across resumed sessions. Retaining the per-native-thread ledger anchor across idle session
/// releases prevents double-counting earlier turns, while an unanchored resume skips only the
/// first turn's `otherUsage` and a legacy `< 2.1.280` CLI resets the ledger per process.
#[tokio::test(flavor = "current_thread")]
async fn resumed_claude_session_does_not_double_count_earlier_turns() {
    use serde_json::json;
    if !node_available() {
        eprintln!("skipped: no node");
        return;
    }
    let dir = Scratch::new("resume-model-ledger");
    let (helper, log) = fake_host(&dir.0, true);
    let cwd = dir.cwd();
    let shared_ledgers = crate::session::ModelLedgers::default();
    let frames_path = format!("{}.frames", log.display());

    let open_session = |id: &str, ledgers: crate::session::ModelLedgers| {
        let (tx, events) = mpsc::channel(crate::session::EVENT_CAPACITY);
        let session = ClaudeSession::open_with_ledgers(
            id.into(),
            "claudeAgent",
            no_home_config(),
            helper.clone(),
            tx,
            vec![],
            Default::default(),
            ledgers,
            Default::default(),
        );
        (session, events)
    };
    let turn_usage = |seen: &[serde_json::Value]| -> serde_json::Value {
        seen.iter()
            .rev()
            .find(|e| {
                e["type"] == "provider_turn.updated" && e["providerTurn"]["status"] == "completed"
            })
            .expect("completed provider_turn.updated")["providerTurn"]["turnTokenUsage"]
            .clone()
    };

    // 1. Fresh session on >= 2.1.280: main usage 100/20, cumulative modelUsage 130/25 -> other 30/5.
    let (session1, mut events1) = open_session("ledger-s1", shared_ledgers.clone());
    let thread = new_thread(&session1, "full-access", &cwd).await;
    std::fs::write(
        &frames_path,
        json!([
            {"type": "system", "subtype": "init", "claude_code_version": "2.1.332"},
            {
                "type": "result", "subtype": "success", "is_error": false, "result": "one",
                "duration_ms": 1, "duration_api_ms": 1, "num_turns": 1, "total_cost_usd": 0.01,
                "usage": {"input_tokens": 100, "output_tokens": 20},
                "modelUsage": {"claude-sonnet-4-6": {"inputTokens": 130, "outputTokens": 25}}
            }
        ])
        .to_string(),
    )
    .unwrap();
    session1
        .start_turn(turn(1, &thread, "one", "full-access", &cwd))
        .await
        .unwrap();
    let usage1 = turn_usage(&until(&mut events1, is_terminal).await);
    assert_eq!(usage1["inputTokens"], 100);
    assert_eq!(usage1["outputTokens"], 20);
    assert_eq!(
        usage1["otherUsage"],
        json!({"inputTokens": 30, "outputTokens": 5})
    );
    session1.close().await;

    // 2. Reopened session (idle release) with shared ModelLedgers on >= 2.1.280:
    //    cumulative modelUsage 185/40 (growth 55/15), main usage 40/10 -> other 15/5 (no double-count).
    let (session2, mut events2) = open_session("ledger-s2", shared_ledgers.clone());
    std::fs::write(
        &frames_path,
        json!([
            {"type": "system", "subtype": "init", "claude_code_version": "2.1.332"},
            {
                "type": "result", "subtype": "success", "is_error": false, "result": "two",
                "duration_ms": 1, "duration_api_ms": 1, "num_turns": 1, "total_cost_usd": 0.02,
                "usage": {"input_tokens": 40, "output_tokens": 10},
                "modelUsage": {"claude-sonnet-4-6": {"inputTokens": 185, "outputTokens": 40}}
            }
        ])
        .to_string(),
    )
    .unwrap();
    session2
        .start_turn(turn(2, &thread, "two", "full-access", &cwd))
        .await
        .unwrap();
    let usage2 = turn_usage(&until(&mut events2, is_terminal).await);
    assert_eq!(
        usage2["otherUsage"],
        json!({"inputTokens": 15, "outputTokens": 5}),
        "resumed turn must subtract saved anchor: {usage2}"
    );
    session2.close().await;

    // 3. Reopened session with NO saved anchor (e.g. server restart) on >= 2.1.280:
    //    first turn omits otherUsage rather than counting earlier turns, then anchors the next turn.
    let (session3, mut events3) =
        open_session("ledger-s3", crate::session::ModelLedgers::default());
    std::fs::write(
        &frames_path,
        json!([
            {"type": "system", "subtype": "init", "claude_code_version": "2.1.332"},
            {
                "type": "result", "subtype": "success", "is_error": false, "result": "three",
                "duration_ms": 1, "duration_api_ms": 1, "num_turns": 1, "total_cost_usd": 0.03,
                "usage": {"input_tokens": 20, "output_tokens": 5},
                "modelUsage": {"claude-sonnet-4-6": {"inputTokens": 205, "outputTokens": 45}}
            }
        ])
        .to_string(),
    )
    .unwrap();
    session3
        .start_turn(turn(3, &thread, "three", "full-access", &cwd))
        .await
        .unwrap();
    let usage3 = turn_usage(&until(&mut events3, is_terminal).await);
    assert!(
        usage3.get("otherUsage").is_none(),
        "unanchored resumed turn must not emit earlier turns as otherUsage: {usage3}"
    );
    std::fs::write(
        &frames_path,
        json!([
            {
                "type": "result", "subtype": "success", "is_error": false, "result": "four",
                "duration_ms": 1, "duration_api_ms": 1, "num_turns": 1, "total_cost_usd": 0.04,
                "usage": {"input_tokens": 10, "output_tokens": 3},
                "modelUsage": {"claude-sonnet-4-6": {"inputTokens": 225, "outputTokens": 52}}
            }
        ])
        .to_string(),
    )
    .unwrap();
    session3
        .start_turn(turn(4, &thread, "four", "full-access", &cwd))
        .await
        .unwrap();
    let usage4 = turn_usage(&until(&mut events3, is_terminal).await);
    assert_eq!(
        usage4["otherUsage"],
        json!({"inputTokens": 10, "outputTokens": 4})
    );
    session3.close().await;

    // 4. Legacy CLI (< 2.1.280) resets per-process modelUsage on resume even when an anchor exists.
    let (session4, mut events4) = open_session("ledger-s4", shared_ledgers);
    std::fs::write(
        &frames_path,
        json!([
            {"type": "system", "subtype": "init", "claude_code_version": "2.1.111"},
            {
                "type": "result", "subtype": "success", "is_error": false, "result": "five",
                "duration_ms": 1, "duration_api_ms": 1, "num_turns": 1, "total_cost_usd": 0.005,
                "usage": {"input_tokens": 12, "output_tokens": 4},
                "modelUsage": {"claude-sonnet-4-6": {"inputTokens": 15, "outputTokens": 6}}
            }
        ])
        .to_string(),
    )
    .unwrap();
    session4
        .start_turn(turn(5, &thread, "five", "full-access", &cwd))
        .await
        .unwrap();
    let usage5 = turn_usage(&until(&mut events4, is_terminal).await);
    assert_eq!(
        usage5["otherUsage"],
        json!({"inputTokens": 3, "outputTokens": 2}),
        "legacy < 2.1.280 resume must reset ledger per process: {usage5}"
    );
    session4.close().await;
    helper.stop_if_idle().await;
}

fn native_of(thread: &conn_contract::ProviderThread) -> String {
    serde_json::to_value(thread).unwrap()["nativeThreadRef"]["nativeId"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn is_session_resume(result: &Result<(), ProviderError>) -> bool {
    matches!(
        result,
        Err(ProviderError::Failed {
            operation: "session/resume",
            ..
        })
    )
}

fn inputs(log: &Path) -> usize {
    std::fs::read_to_string(log)
        .unwrap_or_default()
        .lines()
        .filter(|l| *l == "input")
        .count()
}

/// The events delivered so far, without waiting for more.
async fn drain(
    events: &mut mpsc::Receiver<conn_provider::ProviderEvent>,
) -> Vec<serde_json::Value> {
    tokio::time::sleep(Duration::from_millis(50)).await;
    let mut seen = Vec::new();
    while let Ok(event) = events.try_recv() {
        seen.push(serde_json::to_value(&event).unwrap());
    }
    seen
}

/// A conversation-not-found result fails the turn with T3's `ClaudeConversationNotFoundError`
/// text and marks the session missing at once: a retry before the CLI's exit gets the
/// recoverable `session/resume` error and never prompts the dying CLI.
#[tokio::test(flavor = "current_thread")]
async fn a_conversation_not_found_result_marks_the_session_missing_before_the_exit() {
    if !node_available() {
        eprintln!("skipped: no node");
        return;
    }
    let dir = Scratch::new("not-found-result-retry");
    let (helper, log) = fake_host(&dir.0, true);
    let (session, mut events) = session(&helper);
    let cwd = dir.cwd();
    let thread = new_thread(&session, "full-access", &cwd).await;
    session
        .start_turn(turn(
            2,
            &thread,
            "conversation-missing",
            "full-access",
            &cwd,
        ))
        .await
        .unwrap();
    let seen = until(&mut events, is_terminal).await;
    let last = seen.last().unwrap();
    assert_eq!(last["status"], "failed");
    assert!(
        last["failure"]["message"]
            .as_str()
            .unwrap()
            .starts_with("Claude Code could not find this conversation to resume."),
        "{last}"
    );
    // At once, before the CLI's end (20 ms later) arrives.
    let next = session
        .start_turn(turn(3, &thread, "hello", "full-access", &cwd))
        .await;
    assert!(is_session_resume(&next), "{next:?}");
    assert_eq!(inputs(&log), 1, "the dying CLI was prompted again");
    session.close().await;
    helper.stop_if_idle().await;
}

/// A resume Claude Code reports gone while the query boots for its MCP servers: the start
/// returns the recoverable `session/resume` error, ends no turn, and a later session refuses
/// to resume the id again.
#[tokio::test(flavor = "current_thread")]
async fn a_conversation_missing_during_the_mcp_boot_is_recoverable_and_remembered() {
    if !node_available() {
        eprintln!("skipped: no node");
        return;
    }
    for mode in ["result", "stderr"] {
        let dir = Scratch::new(&format!("not-found-boot-{mode}"));
        let (helper, log) = fake_host(&dir.0, true);
        let script = dir.0.join("fake-host.mjs");
        let text = std::fs::read_to_string(&script)
            .unwrap()
            .replace(", false];", ", true];");
        std::fs::write(&script, text).unwrap();
        std::fs::write(log.with_extension("log.missing-on-open"), mode).unwrap();
        if mode == "stderr" {
            // The boot fails at once, so the start takes the query before its end arrives.
            std::fs::write(
                log.with_extension("log.errors"),
                r#"{"initializationResult":"booting","setMcpServers":"no answer in time"}"#,
            )
            .unwrap();
        }
        let missing = crate::session::MissingSessions::default();
        let open = |id: &str| {
            let (tx, events) = mpsc::channel(crate::session::EVENT_CAPACITY);
            let session = ClaudeSession::open_with_ledgers(
                id.into(),
                "claudeAgent",
                no_home_config(),
                helper.clone(),
                tx,
                vec![conn_provider::McpServer {
                    device_tools: false,
                    name: "t3".into(),
                    url: "http://127.0.0.1:9/mcp".into(),
                    headers: vec![],
                }],
                Default::default(),
                Default::default(),
                missing.clone(),
            );
            (session, events)
        };
        let (session, mut events) = open("provider-session-boot-missing-1");
        let cwd = dir.cwd();
        let thread = new_thread(&session, "full-access", &cwd).await;
        let started = session
            .start_turn(turn(2, &thread, "hello", "full-access", &cwd))
            .await;
        assert!(is_session_resume(&started), "{started:?}");
        let seen = drain(&mut events).await;
        assert!(
            !seen.iter().any(is_terminal),
            "a recoverable start ended its turn: {seen:?}"
        );
        assert!(missing.contains(&native_of(&thread)));
        session.close().await;

        let (later, _events) = open("provider-session-boot-missing-2");
        let again = later
            .start_turn(turn(3, &thread, "hello", "full-access", &cwd))
            .await;
        assert!(is_session_resume(&again), "{again:?}");
        assert_eq!(
            opens(&log, 1).await.len(),
            1,
            "the missing session was resumed again"
        );
        later.close().await;
        helper.stop_if_idle().await;
    }
}

/// A start whose session Claude Code already reported gone returns the recoverable
/// `session/resume` error without a turn: T3 emits no turn update before the query opens, and
/// a terminal failure would fail the run the engine is about to recover.
#[tokio::test(flavor = "current_thread")]
async fn a_start_on_a_missing_session_emits_no_turn() {
    let dir = Scratch::new("missing-no-turn");
    let helper = claude_host(
        HelperCommand::from_path(dir.0.join("missing-host.mjs")),
        "claudeAgent",
    );
    let missing = crate::session::MissingSessions::default();
    let (tx, mut events) = mpsc::channel(crate::session::EVENT_CAPACITY);
    let session = ClaudeSession::open_with_ledgers(
        "provider-session-missing-no-turn".into(),
        "claudeAgent",
        no_home_config(),
        helper.clone(),
        tx,
        vec![],
        Default::default(),
        Default::default(),
        missing.clone(),
    );
    let cwd = dir.cwd();
    let thread = new_thread(&session, "full-access", &cwd).await;
    missing.insert(&native_of(&thread));
    let started = session
        .start_turn(turn(2, &thread, "hello", "full-access", &cwd))
        .await;
    assert!(is_session_resume(&started), "{started:?}");
    let seen = drain(&mut events).await;
    assert!(
        !seen
            .iter()
            .any(|e| is_terminal(e) || e["type"] == "provider_turn.updated"),
        "{seen:?}"
    );
    session.close().await;
}

fn home_config(home: &Path) -> ClaudeConfig {
    ClaudeConfig {
        home_path: Some(home.to_path_buf()),
        ..ClaudeConfig::default()
    }
}

/// T3's `resumeThread` marks a native thread opened only when its transcript holds a
/// conversation: a session that exited before `init` on its first turn is not resumed after a
/// reload.
#[tokio::test(flavor = "current_thread")]
async fn resume_thread_marks_only_a_saved_conversation_resumable() {
    if !node_available() {
        eprintln!("skipped: no node");
        return;
    }
    for saved in [false, true] {
        let dir = Scratch::new(&format!("resume-thread-transcript-{saved}"));
        let home = dir.0.join("claude-home");
        let (helper, log) = fake_host(&dir.0, true);
        let open = |id: &str| {
            let (tx, events) = mpsc::channel(crate::session::EVENT_CAPACITY);
            let session = ClaudeSession::open(
                id.into(),
                "claudeAgent",
                home_config(&home),
                helper.clone(),
                tx,
                vec![],
                Default::default(),
            );
            (session, events)
        };
        let (first, _events) = open("provider-session-resume-1");
        let cwd = dir.cwd();
        let thread = new_thread(&first, "full-access", &cwd).await;
        first.close().await;
        let native = native_of(&thread);
        if saved {
            let project = home.join("projects").join("-some-project");
            std::fs::create_dir_all(&project).unwrap();
            std::fs::write(
                project.join(format!("{native}.jsonl")),
                "{\"type\":\"summary\"}\n{\"type\":\"user\",\"message\":{\"content\":\"hi\"}}\n",
            )
            .unwrap();
        }
        let (second, mut events) = open("provider-session-resume-2");
        second
            .resume_thread(conn_provider::ResumeThreadInput {
                provider_thread: thread.clone(),
                thread_id: Some("thread-live".into()),
                model_selection: None,
                runtime_policy: None,
            })
            .await
            .unwrap();
        second
            .start_turn(fresh_turn(2, &thread, "hello", &cwd))
            .await
            .unwrap();
        let _ = drain(&mut events).await;
        let opens = opens(&log, 1).await;
        let expected = if saved {
            format!("open resume={native}")
        } else {
            "open resume=-".to_owned()
        };
        assert_eq!(opens, [expected], "saved={saved}");
        second.close().await;
        helper.stop_if_idle().await;
    }
}

/// A fresh query that never took its prompt marks its turn `promptDropped`, so the engine
/// does not count it as a native turn (T3 #48908): a start that could not open the query,
/// and an SDK that refused the prompt before `init`.
#[tokio::test(flavor = "current_thread")]
async fn startup_failures_drop_the_prompt() {
    if !node_available() {
        eprintln!("skipped: no node");
        return;
    }
    // A launch option the CLI would refuse fails the start before the query opens.
    let dir = Scratch::new("start-fail-dropped");
    let (helper, log) = fake_host(&dir.0, true);
    let (tx, mut events) = mpsc::channel(crate::session::EVENT_CAPACITY);
    let cold = ClaudeSession::open(
        "provider-session-start-fail".into(),
        "claudeAgent",
        ClaudeConfig {
            launch_args: "--append-system-prompt".into(),
            ..no_home_config()
        },
        helper.clone(),
        tx,
        vec![],
        Default::default(),
    );
    let cwd = dir.cwd();
    let thread = new_thread(&cold, "full-access", &cwd).await;
    let result = cold.start_turn(fresh_turn(1, &thread, "one", &cwd)).await;
    assert!(result.is_err(), "{result:?}");
    let seen = until(&mut events, is_terminal).await;
    assert_eq!(
        seen.last().unwrap()["failure"]["code"],
        "claude_start_failed"
    );
    assert_eq!(dropped(&seen), Some(true), "fail_start");
    assert!(
        !std::fs::read_to_string(&log)
            .unwrap_or_default()
            .contains("open ")
    );
    cold.close().await;
    helper.stop_if_idle().await;

    let dir = Scratch::new("input-refused-dropped");
    let (helper, _log) = fake_host(&dir.0, true);
    let (refusing, mut events) = session(&helper);
    let cwd = dir.cwd();
    let thread = new_thread(&refusing, "full-access", &cwd).await;
    let result = refusing
        .start_turn(fresh_turn(1, &thread, "refuse me", &cwd))
        .await;
    assert!(result.is_err(), "{result:?}");
    let seen = until(&mut events, is_terminal).await;
    assert_eq!(seen.last().unwrap()["status"], "failed");
    assert_eq!(dropped(&seen), Some(true), "refused input");
    refusing.close().await;
    helper.stop_if_idle().await;
}

#[tokio::test(flavor = "current_thread")]
async fn session_crons_in_stop_hook_keep_idle_session_alive() {
    let dir = Scratch::new("session-crons");
    let (helper, _log) = fake_host(&dir.0, true);
    let (session, mut events) = session(&helper);
    let cwd = dir.cwd();
    let thread = new_thread(&session, "full-access", &cwd).await;
    session
        .start_turn(turn(1, &thread, "session-cron-set", "full-access", &cwd))
        .await
        .unwrap();
    until(&mut events, is_terminal).await;
    assert!(
        session.has_pending_background_work(),
        "a pending session cron must keep the idle Claude session alive"
    );

    session
        .start_turn(turn(2, &thread, "session-cron-clear", "full-access", &cwd))
        .await
        .unwrap();
    until(&mut events, is_terminal).await;
    assert!(
        !session.has_pending_background_work(),
        "clearing session_crons in a later Stop hook must release the idle keepalive"
    );

    session.close().await;
    helper.stop_if_idle().await;
}

#[tokio::test(flavor = "current_thread")]
async fn adopted_session_id_keeps_live_cli_reusable_for_stale_thread_snapshot() {
    let dir = Scratch::new("adopted-session-id");
    let (helper, log) = fake_host(&dir.0, true);
    let (session, mut events) = session(&helper);
    let cwd = dir.cwd();
    let stale_thread = new_thread(&session, "full-access", &cwd).await;
    session
        .start_turn(turn(
            1,
            &stale_thread,
            "adopt-session-id",
            "full-access",
            &cwd,
        ))
        .await
        .unwrap();
    until(&mut events, is_terminal).await;

    // A second turn carrying the pre-init stale thread snapshot must reuse the live CLI.
    session
        .start_turn(turn(2, &stale_thread, "after-adopt", "full-access", &cwd))
        .await
        .unwrap();
    until(&mut events, is_terminal).await;

    let transcript = std::fs::read_to_string(&log).unwrap();
    let open_count = transcript
        .lines()
        .filter(|line| line.starts_with("open "))
        .count();
    assert_eq!(
        open_count, 1,
        "stale native id after session_id adoption should reuse the live CLI:\n{transcript}"
    );

    session.close().await;
    helper.stop_if_idle().await;
}

#[test]
fn active_steering_during_compaction_is_advertised() {
    assert_eq!(
        crate::capabilities()["turns"]["activeSteeringDuringCompaction"],
        serde_json::json!(true)
    );
}
