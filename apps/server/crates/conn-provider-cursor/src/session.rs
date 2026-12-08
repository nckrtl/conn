//! One Grok Build session: `openSession`'s runtime in T3's `adapter.ts`. One SDK agent is live
//! at a time (`liveAgent`); each agent is one host session of the `cursor` driver, whose event
//! stream a pump task reads. Turns are SDK runs: `send` starts one, `delta` messages carry its
//! updates, `runDone` ends it.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use conn_contract::{ProviderSessionId, ProviderThread, from_json, to_json};
use conn_provider::{
    AwaitBackgroundTasksInput, BoxFuture, Closed, ContinuationRequest, EnsureThreadInput,
    InterruptInput, McpServer, ProviderError, ProviderEvent, ProviderResult, ResumeThreadInput,
    RollbackTarget, RollbackThreadInput, RuntimePolicy, RuntimeRequestResponse, Session,
    SteerInput, StopTaskInput, ThreadSnapshot, TurnInput, TurnStatus,
};
use conn_provider_support::ids::{self, Env, SystemEnv};
use conn_provider_support::notification::{Work, WorkKind, background_work_notification};
use conn_provider_support::sdk_host::{Helper, QueryEnd, QueryEvent, QueryHandle};
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc, oneshot};

use crate::mapper::{self, PlanIds, Turn, TurnFacts};
use crate::prompt::{self, Delivered, Texts};
use crate::{DRIVER, model, options};

/// Events buffered for the engine.
pub const EVENT_CAPACITY: usize = 1024;
/// How long a call into the SDK may take (a run start can prepare a workspace for minutes).
const CALL_TIMEOUT: Duration = Duration::from_secs(600);
/// How long a quick store read may take.
const READ_TIMEOUT: Duration = Duration::from_secs(30);
/// T3's interrupt wait.
const INTERRUPT_WAIT: Duration = Duration::from_secs(10);
/// Updates held for a run whose start has not returned yet.
const MAX_PENDING_UPDATES: usize = 4_096;
/// Background shells tracked per session.
const MAX_SHELLS: usize = 256;
/// `BACKGROUND_SHELL_DETAIL_COMMAND_MAX_LENGTH`.
const SHELL_DETAIL_COMMAND_MAX: usize = 200;

/// What a session reads from its provider.
#[derive(Clone, Debug, Default)]
pub struct SessionConfig {
    pub instance_id: String,
    /// The instance's or the server's `CURSOR_API_KEY`; it only goes to the SDK.
    pub api_key: Option<String>,
    pub texts: Texts,
    pub attachments_dir: Option<PathBuf>,
}

/// The models the last status check read: `ServerProviderModel`s and the SDK's own list.
#[derive(Clone, Debug, Default)]
pub struct Catalog {
    pub models: Vec<Value>,
    pub sdk_models: Vec<Value>,
}

pub type SharedCatalog = Arc<Mutex<Catalog>>;

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    crate::lock(mutex)
}

fn failed(operation: &'static str, detail: impl Into<String>) -> ProviderError {
    ProviderError::Failed {
        operation,
        detail: detail.into(),
    }
}

/// `cursorSdkFailureMessage`: `Cursor Agent SDK <method> failed[: reason]`.
fn sdk_failure_message(method: &str, error: &Value) -> String {
    let message = error["message"].as_str().unwrap_or_default().trim();
    if message.is_empty() {
        return format!("Cursor Agent SDK {method} failed.");
    }
    let code = error["code"]
        .as_str()
        .filter(|c| !matches!(*c, "" | "error" | "unknown") && !message.contains(*c));
    let mut details: Vec<String> = code.into_iter().map(str::to_owned).collect();
    if let Some(status) = error["status"].as_i64() {
        details.push(format!("HTTP {status}"));
    }
    if details.is_empty() {
        format!("Cursor Agent SDK {method} failed: {message}")
    } else {
        format!(
            "Cursor Agent SDK {method} failed: {message} ({})",
            details.join(", ")
        )
    }
}

/// `isCursorUsageLimitError`.
fn is_usage_limit(error: &Value) -> bool {
    let code = error["code"]
        .as_str()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let usage_code = code == "resource_exhausted"
        || code == "rate_limited"
        || code == "rate_limited_changeable"
        || code.ends_with("_usage_limit")
        || code == "usage_limit"
        || code.ends_with("_rate_limit")
        || code.ends_with("_rate_limit_exceeded");
    error["name"] == "RateLimitError" || error["status"] == 429 || usage_code
}

/// `blockedInlineMcpServers`: the servers a team MCP policy rejected.
fn blocked_servers(error: &Value) -> Vec<String> {
    let mut current = error;
    for _ in 0..8 {
        if current["name"] == "InlineMcpServersBlockedError"
            && let Some(servers) = current["servers"].as_array()
        {
            return servers
                .iter()
                .filter_map(|s| s.as_str().map(str::to_owned))
                .collect();
        }
        if let Some(servers) = current["servers"].as_array().filter(|s| !s.is_empty()) {
            return servers
                .iter()
                .filter_map(|s| s.as_str().map(str::to_owned))
                .collect();
        }
        current = &current["cause"];
        if current.is_null() {
            break;
        }
    }
    Vec::new()
}

/// `cursorBlockedMcpServersNotice`.
fn blocked_notice(servers: &[String]) -> String {
    let own = crate::MCP_SERVER;
    let others: Vec<&str> = servers
        .iter()
        .map(String::as_str)
        .filter(|s| *s != own)
        .collect();
    let mut parts = Vec::new();
    if servers.iter().any(|s| s == own) {
        parts.push("Your Grok Build team's MCP policy blocks Conn's MCP server, so Grok Build runs in this thread without Conn tools such as delegation, thread tools, and device control. A Grok Build team admin can allow the conn server.".to_owned());
    }
    if !others.is_empty() {
        parts.push(format!(
            "Your Grok Build team's MCP policy blocks {}, so Grok Build runs without {}.",
            others.join(", "),
            if others.len() == 1 {
                "that server"
            } else {
                "those servers"
            }
        ));
    }
    parts.join("\n\n")
}

/// `cursorBackgroundShellDetail`.
fn shell_detail(command: &str, exit_code: Option<i64>, output_path: Option<&str>) -> String {
    let count = command.chars().count();
    let command = if count > SHELL_DETAIL_COMMAND_MAX {
        format!(
            "{}...",
            command
                .chars()
                .take(SHELL_DETAIL_COMMAND_MAX)
                .collect::<String>()
        )
    } else {
        command.to_owned()
    };
    let code = exit_code
        .map(|c| format!(" (exit {c})"))
        .unwrap_or_default();
    let header = format!("Background command completed{code}: {command}");
    match output_path {
        Some(path) => format!("{header}\n\nOutput: {path}"),
        None => header,
    }
}

#[derive(Clone, Debug)]
struct LiveAgent {
    native_id: String,
    store_cwd: String,
    handle: QueryHandle,
    generation: u64,
    alive: Arc<AtomicBool>,
}

/// `interruptedPrompt`: a run Cursor dropped before it saved a checkpoint.
#[derive(Clone, Debug)]
struct Interrupted {
    agent: String,
    run_id: String,
    text: String,
    message: Value,
    runtime_instructions: Option<String>,
}

#[derive(Clone, Debug)]
struct Shell {
    id: String,
    provider_thread_id: String,
    run_id: String,
    pid: Option<i64>,
    command: String,
    agent: String,
    awaited: bool,
    needs_user_action: bool,
}

/// The live turn: the projection and what `finalizeTurn` needs.
struct Active {
    turn: Turn,
    agent: String,
    handle: QueryHandle,
    provider_thread: Value,
    /// The user text this run sent; `None` for `/compress` and resume.
    prompt: Option<String>,
    message: Value,
    runtime_instructions: Option<String>,
    done: Arc<Notify>,
}

#[derive(Default)]
struct State {
    live: Option<LiveAgent>,
    told: Option<(String, Delivered)>,
    blocked: Vec<String>,
    interrupted: Option<Interrupted>,
    resumed_agent: Option<String>,
    active: Option<Active>,
    /// Updates and ends of runs whose `send` has not returned yet.
    pending: Vec<(String, Value)>,
    /// Shells reported before the run that started them was registered: `(agent, event)`.
    pending_shells: Vec<(String, Value)>,
    shells: Vec<Shell>,
    stopped_runs: Vec<String>,
    latest_run_id: Option<String>,
    wake_generation: u64,
    published_thread: Option<Value>,
    plans: PlanIds,
    mcp_servers: Vec<McpServer>,
    closing: bool,
}

struct Shared {
    id: ProviderSessionId,
    thread_id: String,
    model_selection: Value,
    runtime_policy: RuntimePolicy,
    resume_cwd: Option<String>,
    config: SessionConfig,
    catalog: SharedCatalog,
    helper: Helper,
    events: mpsc::Sender<ProviderEvent>,
    state: Mutex<State>,
    agent_lock: tokio::sync::Mutex<()>,
    generation: AtomicU64,
}

pub struct CursorSession {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for CursorSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CursorSession")
            .field("id", &self.shared.id)
            .finish_non_exhaustive()
    }
}

/// What `open` needs.
#[derive(Debug)]
pub struct OpenInput {
    pub id: ProviderSessionId,
    pub thread_id: String,
    pub model_selection: Value,
    pub runtime_policy: RuntimePolicy,
    pub resume_cwd: Option<String>,
    pub mcp_servers: Vec<McpServer>,
    pub config: SessionConfig,
    pub catalog: SharedCatalog,
    pub helper: Helper,
    pub events: mpsc::Sender<ProviderEvent>,
}

impl CursorSession {
    pub fn open(input: OpenInput) -> Self {
        let state = State {
            mcp_servers: input.mcp_servers,
            ..State::default()
        };
        Self {
            shared: Arc::new(Shared {
                id: input.id,
                thread_id: input.thread_id,
                model_selection: input.model_selection,
                runtime_policy: input.runtime_policy,
                resume_cwd: input.resume_cwd,
                config: input.config,
                catalog: input.catalog,
                helper: input.helper,
                events: input.events,
                state: Mutex::new(state),
                agent_lock: tokio::sync::Mutex::new(()),
                generation: AtomicU64::new(0),
            }),
        }
    }
}

fn native_id(thread: &ProviderThread) -> ProviderResult<String> {
    to_json(thread)["nativeThreadRef"]["nativeId"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| ProviderError::Protocol {
            detail: format!(
                "Provider thread {} is missing its Grok Build agent id.",
                thread.id
            ),
        })
}

fn store_cwd_of(thread: &ProviderThread) -> Option<String> {
    to_json(thread)["nativeMetadata"]["cursorStoreCwd"]
        .as_str()
        .map(str::to_owned)
}

fn process_cwd() -> String {
    std::env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| "/".into())
}

/// The value of an `{ok, value}` / `{ok: false, method, error}` call reply.
fn call_value(reply: Value, fallback_method: &str) -> Result<Value, (String, Value)> {
    if reply["ok"] == true {
        return Ok(reply.get("value").cloned().unwrap_or(Value::Null));
    }
    let method = reply["method"]
        .as_str()
        .unwrap_or(fallback_method)
        .to_owned();
    Err((method, reply["error"].clone()))
}

impl Shared {
    async fn send_events(&self, events: Vec<ProviderEvent>) {
        for event in events {
            if self.events.send(event).await.is_err() {
                return;
            }
        }
    }

    fn now(&self) -> String {
        SystemEnv.now()
    }

    /// A call on the live agent; SDK failures come back as `(method, error)`.
    async fn call(
        &self,
        handle: &QueryHandle,
        method: &str,
        args: Value,
        timeout: Duration,
    ) -> Result<Value, (String, Value)> {
        match handle.call(method, args, timeout).await {
            Ok(reply) => call_value(reply, method),
            Err(error) => Err((
                method.to_owned(),
                json!({"name": "Error", "message": error.to_string()}),
            )),
        }
    }

    /// `openAgent`.
    async fn open_agent(
        self: &Arc<Self>,
        operation: &str,
        agent_id: Option<&str>,
        store_cwd: Option<String>,
        thread_id: &str,
        selection: &Value,
        policy: &RuntimePolicy,
    ) -> ProviderResult<LiveAgent> {
        let _guard = self.agent_lock.lock().await;
        let existing = lock(&self.state).live.clone();
        let cwd = policy.cwd.clone().unwrap_or_else(process_cwd);
        let store_cwd = store_cwd
            .or_else(|| {
                if operation != "resume" {
                    return None;
                }
                match &existing {
                    Some(live) if Some(live.native_id.as_str()) == agent_id => {
                        Some(live.store_cwd.clone())
                    }
                    _ => self.resume_cwd.clone(),
                }
            })
            .unwrap_or_else(|| cwd.clone());
        if let Some(live) = &existing {
            if operation == "resume"
                && Some(live.native_id.as_str()) == agent_id
                && live.alive.load(Ordering::SeqCst)
            {
                return Ok(live.clone());
            }
            live.handle.close().await;
            lock(&self.state).live = None;
        }
        let catalog = lock(&self.catalog).clone();
        let options = options::agent_options(
            self.config.api_key.as_deref(),
            model::sdk_model_selection(selection, &catalog.models, &catalog.sdk_models),
            policy,
            thread_id,
        );
        let mut extra = json!({"operation": operation, "storeCwd": store_cwd});
        if let Some(agent_id) = agent_id {
            extra["agentId"] = json!(agent_id);
        }
        let mut query = self.helper.open(options, extra)?;
        let Some(events) = query.take_events() else {
            return Err(failed("open", "the SDK host gave no event stream"));
        };
        let handle = query.handle();
        let generation = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let alive = Arc::new(AtomicBool::new(true));
        let (opened_tx, opened_rx) = oneshot::channel();
        tokio::spawn(pump(
            Arc::downgrade(self),
            events,
            generation,
            alive.clone(),
            handle.clone(),
            opened_tx,
        ));
        let agent = match opened_rx.await {
            Ok(Ok(agent)) => agent,
            Ok(Err(end)) => {
                return Err(open_failure(&end, selection));
            }
            Err(_) => return Err(failed("open", "the SDK host ended the session")),
        };
        let live = LiveAgent {
            native_id: agent,
            store_cwd,
            handle,
            generation,
            alive,
        };
        lock(&self.state).live = Some(live.clone());
        Ok(live)
    }

    fn provider_thread_json(&self, native: &str, store_cwd: &str, now: &str) -> Value {
        json!({
            "id": ids::provider_thread_id(DRIVER, native),
            "driver": DRIVER,
            "providerInstanceId": self.config.instance_id,
            "providerSessionId": self.id.as_str(),
            "appThreadId": self.thread_id,
            "ownerNodeId": null,
            "nativeThreadRef": {"driver": DRIVER, "nativeId": native, "strength": "strong"},
            "nativeConversationHeadRef": null,
            "nativeMetadata": {"cursorStoreCwd": store_cwd},
            "status": "idle",
            "firstRunOrdinal": null,
            "lastRunOrdinal": null,
            "handoffIds": [],
            "forkedFrom": null,
            "createdAt": now,
            "updatedAt": now,
        })
    }

    /// `withBackgroundShells`.
    fn with_shells(state: &State, mut thread: Value) -> Value {
        let id = thread["id"].as_str().unwrap_or_default().to_owned();
        let tasks: Vec<Value> = state
            .shells
            .iter()
            .filter(|s| s.provider_thread_id == id)
            .map(|shell| {
                let mut task =
                    json!({"taskId": shell.id, "kind": "command", "command": shell.command});
                if !shell.command.trim().is_empty() {
                    task["description"] = json!(shell.command.trim());
                }
                if shell.awaited {
                    task["awaited"] = json!(true);
                }
                if shell.needs_user_action {
                    task["needsUserAction"] = json!(true);
                }
                task
            })
            .collect();
        thread["pendingBackgroundTasks"] = Value::Array(tasks);
        thread
    }

    fn thread_event(state: &mut State, thread: Value) -> Option<ProviderEvent> {
        let listed = Self::with_shells(state, thread);
        state.published_thread = Some(listed.clone());
        from_json(listed)
            .ok()
            .map(|provider_thread| ProviderEvent::ProviderThreadUpdated { provider_thread })
    }

    /// `publishBackgroundShells`.
    fn republish_shells(
        &self,
        state: &mut State,
        provider_thread_id: &str,
    ) -> Option<ProviderEvent> {
        let published = state.published_thread.clone()?;
        if published["id"].as_str() != Some(provider_thread_id) {
            return None;
        }
        let mut thread = published;
        thread["updatedAt"] = json!(self.now());
        Self::thread_event(state, thread)
    }

    fn stop_shells(
        &self,
        state: &mut State,
        provider_thread_id: Option<&str>,
    ) -> Vec<(QueryHandle, String)> {
        state.wake_generation += 1;
        let handle = state.live.as_ref().map(|l| l.handle.clone());
        let Some(handle) = handle else {
            return Vec::new();
        };
        state
            .shells
            .iter()
            .filter(|s| provider_thread_id.is_none_or(|id| s.provider_thread_id == id))
            .map(|s| (handle.clone(), s.id.clone()))
            .collect()
    }

    async fn stop_shell_calls(&self, calls: Vec<(QueryHandle, String)>) {
        for (handle, id) in calls {
            let _ = self
                .call(&handle, "stopBackgroundShell", json!([id]), READ_TIMEOUT)
                .await;
        }
    }

    /// The pump's `delta`.
    async fn on_delta(&self, run_id: &str, update: Value) {
        let events = {
            let mut state = lock(&self.state);
            let compacted = update["type"] == "summary-completed" && update["failed"] != true;
            match state.active.as_mut() {
                Some(active) if active.turn.facts.native_run_id == run_id => {
                    let agent = active.agent.clone();
                    let mut plans = std::mem::take(&mut state.plans);
                    let events = state
                        .active
                        .as_mut()
                        .map(|a| a.turn.update(&mut SystemEnv, &mut plans, &update))
                        .unwrap_or_default();
                    state.plans = plans;
                    if compacted {
                        state.told = Some((agent.clone(), Delivered::default()));
                        if let Some(interrupted) =
                            state.interrupted.as_mut().filter(|i| i.agent == agent)
                        {
                            interrupted.runtime_instructions = None;
                        }
                    }
                    events
                }
                _ => {
                    if state.pending.len() < MAX_PENDING_UPDATES {
                        state
                            .pending
                            .push((run_id.to_owned(), json!({"delta": update})));
                    }
                    Vec::new()
                }
            }
        };
        self.send_events(events).await;
    }

    /// The pump's `runDone`.
    async fn on_done(self: &Arc<Self>, run_id: &str, message: Value) {
        let matches = {
            let mut state = lock(&self.state);
            let matches = state
                .active
                .as_ref()
                .is_some_and(|a| a.turn.facts.native_run_id == run_id && !a.turn.finalized);
            if !matches && state.pending.len() < MAX_PENDING_UPDATES {
                state
                    .pending
                    .push((run_id.to_owned(), json!({"done": message})));
            }
            matches
        };
        if matches {
            self.finish_run(run_id, message).await;
        }
    }

    /// `sdkRun.wait`'s handlers in `startTurn`.
    async fn finish_run(self: &Arc<Self>, run_id: &str, message: Value) {
        let decided = {
            let mut state = lock(&self.state);
            let Some(active) = state
                .active
                .as_mut()
                .filter(|a| a.turn.facts.native_run_id == run_id && !a.turn.finalized)
            else {
                return;
            };
            let turn = &mut active.turn;
            if message["ok"] == true {
                let result = &message["result"];
                if turn.streamed_no_text()
                    && !turn.compacted
                    && !turn.resume_failure_after_turn_ended(result)
                    && let Some(text) = result["result"].as_str().filter(|t| !t.is_empty())
                {
                    turn.result_text(&mut SystemEnv, text);
                }
                if turn.resume_failure_after_turn_ended(result) {
                    eprintln!(
                        "conn-provider-cursor: run {run_id} failed to resume after its turn ended; kept as completed"
                    );
                }
                match turn.transport_failure() {
                    Some(failure) => (
                        TurnStatus::Failed,
                        Some(mapper::provider_failure(Some(&failure), "transport_error")),
                    ),
                    None => {
                        let status = turn.terminal_status(result);
                        let failure = (status == TurnStatus::Failed).then(|| {
                            let error = &result["error"];
                            mapper::provider_failure(
                                error["message"].as_str(),
                                if is_usage_limit(error) {
                                    "usage_limit"
                                } else {
                                    "provider_error"
                                },
                            )
                        });
                        (status, failure)
                    }
                }
            } else {
                let error = &message["error"];
                let method = message["method"].as_str().unwrap_or("run.wait");
                if turn.interrupted {
                    (TurnStatus::Interrupted, None)
                } else {
                    eprintln!(
                        "conn-provider-cursor: run {run_id} failed: {}",
                        error["message"]
                    );
                    (
                        TurnStatus::Failed,
                        Some(mapper::provider_failure(
                            Some(&sdk_failure_message(method, error)),
                            if is_usage_limit(error) {
                                "usage_limit"
                            } else {
                                "transport_error"
                            },
                        )),
                    )
                }
            }
        };
        self.finalize(run_id, decided.0, decided.1).await;
    }

    /// `finalizeTurn`.
    async fn finalize(self: &Arc<Self>, run_id: &str, status: TurnStatus, failure: Option<Value>) {
        let (events, handle, check_prompt) = {
            let mut state = lock(&self.state);
            let Some(active) = state
                .active
                .as_mut()
                .filter(|a| a.turn.facts.native_run_id == run_id && !a.turn.finalized)
            else {
                return;
            };
            active.turn.finalized = true;
            let events = active.turn.close_open_work(&mut SystemEnv, status);
            let check_prompt = matches!(status, TurnStatus::Failed | TurnStatus::Cancelled)
                && !active.turn.compacted
                && active.prompt.is_some();
            (events, active.handle.clone(), check_prompt)
        };
        self.send_events(events).await;
        // The turn's billed totals count every step; only the checkpoint knows the context fill.
        let context = match self
            .call(&handle, "readContextUsage", json!([]), READ_TIMEOUT)
            .await
        {
            Ok(value) if value.is_object() => Some(value),
            Ok(_) => None,
            Err((_, error)) => {
                eprintln!(
                    "conn-provider-cursor: context usage unavailable: {}",
                    error["message"]
                );
                None
            }
        };
        // Cursor keeps a run in history only once it saves its first checkpoint.
        let prompt_dropped = check_prompt
            && !self
                .call(&handle, "runCheckpointed", json!([run_id]), READ_TIMEOUT)
                .await
                .is_ok_and(|v| v == true);
        let completed_at = self.now();
        let closing;
        let mut events = Vec::new();
        let done = {
            let mut state = lock(&self.state);
            closing = state.closing;
            let Some(active) = state.active.take() else {
                return;
            };
            let usage = context.map(|c| {
                json!({"usedTokens": c["usedTokens"], "maxTokens": c["maxTokens"], "updatedAt": completed_at})
            });
            let status_text = mapper::status_name(status);
            let turn_json =
                active
                    .turn
                    .provider_turn(status_text, Some(&completed_at), usage, prompt_dropped);
            if let Ok(provider_turn) = from_json(turn_json) {
                events.push(ProviderEvent::ProviderTurnUpdated {
                    thread_id: Some(active.turn.facts.thread_id.clone().into()),
                    provider_turn,
                });
            }
            let mut thread = active.provider_thread.clone();
            thread["providerSessionId"] = json!(self.id.as_str());
            thread["status"] = json!("active");
            if thread["firstRunOrdinal"].is_null() {
                thread["firstRunOrdinal"] = json!(active.turn.facts.run_ordinal);
            }
            thread["lastRunOrdinal"] = json!(active.turn.facts.run_ordinal);
            thread["updatedAt"] = json!(completed_at);
            if let Some(event) = Self::thread_event(&mut state, thread) {
                events.push(event);
            }
            if let Some(terminal) = active.turn.terminal(status, failure, closing) {
                events.push(terminal);
            }
            if active.runtime_instructions.is_some() {
                let delivered = (status == TurnStatus::Completed && !active.turn.compacted)
                    .then(|| active.runtime_instructions.clone())
                    .flatten();
                if let Some((agent, told)) = state.told.as_mut()
                    && *agent == active.agent
                {
                    told.runtime = delivered;
                }
            }
            if status == TurnStatus::Interrupted
                && let Some(text) = active.prompt.clone()
            {
                state.interrupted = Some(Interrupted {
                    agent: active.agent.clone(),
                    run_id: active.turn.facts.native_run_id.clone(),
                    text,
                    message: active.message.clone(),
                    runtime_instructions: if active.turn.compacted {
                        None
                    } else {
                        active.runtime_instructions.clone()
                    },
                });
            }
            active.done
        };
        self.send_events(events).await;
        done.notify_waiters();
        done.notify_one();
    }

    /// The pump's `backgroundShell` (`onBackgroundShell`).
    async fn on_shell(self: &Arc<Self>, agent: &str, event: Value) {
        let id = event["id"].as_str().unwrap_or_default().to_owned();
        let mut events = Vec::new();
        let mut stop = None;
        {
            let mut state = lock(&self.state);
            if event["type"] == "started" {
                // The SDK can report a shell before `send` answered: hold it for the turn.
                if state.active.is_none() {
                    if state.pending_shells.len() < MAX_SHELLS {
                        state.pending_shells.push((agent.to_owned(), event));
                    }
                    return;
                }
                let Some(run_id) = state.latest_run_id.clone() else {
                    return;
                };
                let provider_thread_id = state
                    .published_thread
                    .as_ref()
                    .and_then(|t| t["id"].as_str().map(str::to_owned))
                    .unwrap_or_default();
                if state.stopped_runs.contains(&run_id) || state.shells.len() >= MAX_SHELLS {
                    stop = state.live.as_ref().map(|l| (l.handle.clone(), id.clone()));
                } else {
                    state.shells.push(Shell {
                        id: id.clone(),
                        provider_thread_id: provider_thread_id.clone(),
                        run_id,
                        pid: event["pid"].as_i64(),
                        command: event["command"].as_str().unwrap_or_default().to_owned(),
                        agent: agent.to_owned(),
                        awaited: false,
                        needs_user_action: false,
                    });
                    events.extend(self.republish_shells(&mut state, &provider_thread_id));
                }
            } else {
                let Some(index) = state
                    .shells
                    .iter()
                    .position(|s| s.id == id && s.agent == agent)
                else {
                    return;
                };
                let started = state.shells.remove(index);
                events.extend(self.republish_shells(&mut state, &started.provider_thread_id));
                // Nobody waits to hear about a shell the agent or a Stop killed, and a run still
                // working reads the result itself.
                let running = state.active.as_ref().is_some_and(|a| {
                    !a.turn.finalized && !a.turn.turn_ended && a.turn.facts.run_id == started.run_id
                });
                if event["stopped"] != true && !running {
                    let exit_code = event["exitCode"].as_i64();
                    let outcome = match exit_code {
                        Some(0) => "completed",
                        None => "unknown",
                        Some(_) => "failed",
                    };
                    let mut notification = background_work_notification(&[Work {
                        kind: WorkKind::Command,
                        label: Some(started.command.clone()),
                        outcome,
                        child_thread_id: None,
                        exit_code,
                    }])
                    .unwrap_or_else(|| json!({}));
                    notification["detail"] = json!(started.command);
                    events.push(ProviderEvent::ContinuationRequested(ContinuationRequest {
                        thread_id: self.thread_id.clone().into(),
                        provider_thread_id: started.provider_thread_id.clone().into(),
                        detail: Some(shell_detail(
                            &started.command,
                            exit_code,
                            event["outputPath"].as_str(),
                        )),
                        notification: Some(notification),
                        // Cursor starts a new run from this text, so nothing is buffered.
                        delivery: Some("message_text".into()),
                    }));
                }
            }
        }
        if let Some((handle, id)) = stop {
            let _ = self
                .call(&handle, "stopBackgroundShell", json!([id]), READ_TIMEOUT)
                .await;
        }
        self.send_events(events).await;
    }

    /// The agent's host session ended.
    async fn on_end(self: &Arc<Self>, generation: u64, query_id: &str, agent: &str, end: QueryEnd) {
        let run = {
            let mut state = lock(&self.state);
            if state
                .live
                .as_ref()
                .is_some_and(|l| l.generation == generation)
            {
                state.live = None;
            }
            // Shells die with their agent.
            state.shells.retain(|s| s.agent != agent);
            state
                .active
                .as_ref()
                .filter(|a| !a.turn.finalized && a.handle.id() == query_id)
                .map(|a| a.turn.facts.native_run_id.clone())
        };
        if let Some(run_id) = run {
            let detail = end
                .helper_error
                .clone()
                .or_else(|| {
                    end.error
                        .as_ref()
                        .and_then(|e| e["message"].as_str().map(str::to_owned))
                })
                .unwrap_or_else(|| "Cursor SDK worker exited unexpectedly.".into());
            let error = json!({"name": "Error", "message": detail});
            self.finish_run(
                &run_id,
                json!({"ok": false, "method": "run.wait", "error": error}),
            )
            .await;
        }
    }
}

/// Why an agent did not open, with T3's model-rejection text.
fn open_failure(end: &QueryEnd, selection: &Value) -> ProviderError {
    if let Some(detail) = &end.helper_error {
        return failed("open", detail.clone());
    }
    let error = end.error.clone().unwrap_or(Value::Null);
    let message = error["message"].as_str().unwrap_or_default();
    if error["sdkErrorKind"] == "ConfigurationError"
        && message.starts_with("Cannot use this model:")
    {
        return failed(
            "open",
            format!(
                "Grok Build cannot run the model \"{}\". Choose a model available in your Grok Build account, or use OpenCode for OpenRouter and other API-key models.",
                selection["model"].as_str().unwrap_or_default()
            ),
        );
    }
    let method = end_method(end);
    failed("open", sdk_failure_message(&method, &error))
}

fn end_method(end: &QueryEnd) -> String {
    end.error
        .as_ref()
        .and_then(|e| e["method"].as_str())
        .unwrap_or("agent.create")
        .to_owned()
}

/// Reads one agent's host session.
async fn pump(
    shared: Weak<Shared>,
    mut events: mpsc::Receiver<QueryEvent>,
    generation: u64,
    alive: Arc<AtomicBool>,
    handle: QueryHandle,
    opened: oneshot::Sender<Result<String, QueryEnd>>,
) {
    let mut opened = Some(opened);
    let mut agent = String::new();
    while let Some(event) = events.recv().await {
        let Some(shared) = shared.upgrade() else {
            return;
        };
        match event {
            QueryEvent::Message(message) => match message["type"].as_str() {
                Some("opened") => {
                    agent = message["agentId"].as_str().unwrap_or_default().to_owned();
                    if let Some(tx) = opened.take() {
                        let _ = tx.send(Ok(agent.clone()));
                    }
                }
                Some("delta") => {
                    let run_id = message["runId"].as_str().unwrap_or_default();
                    shared.on_delta(run_id, message["update"].clone()).await;
                }
                Some("runDone") => {
                    let run_id = message["runId"].as_str().unwrap_or_default().to_owned();
                    let shared = shared.clone();
                    // Finalizing calls back into the host; this task keeps reading meanwhile.
                    tokio::spawn(async move { shared.on_done(&run_id, message).await });
                }
                Some("backgroundShell") => {
                    shared.on_shell(&agent, message["event"].clone()).await;
                }
                _ => {}
            },
            QueryEvent::Request { id, .. } => {
                handle
                    .answer(&id, Err("the cursor driver takes no callbacks".into()))
                    .await;
            }
            QueryEvent::Cancel { .. } => {}
            QueryEvent::End(end) => {
                alive.store(false, Ordering::SeqCst);
                if let Some(tx) = opened.take() {
                    let _ = tx.send(Err(end));
                    return;
                }
                shared.on_end(generation, handle.id(), &agent, end).await;
                return;
            }
        }
    }
    alive.store(false, Ordering::SeqCst);
}

/// `resolveUserMessage`'s result.
struct Resolved {
    message: Value,
    prompt: Option<String>,
    runtime_instructions: Option<String>,
}

impl CursorSession {
    async fn message_text(&self, text: &str, attachments: &[Value]) -> String {
        let dir = self.shared.config.attachments_dir.clone();
        let text = text.to_owned();
        let attachments = attachments.to_vec();
        tokio::task::spawn_blocking(move || {
            conn_provider_support::attachments::prompt_text(&text, &attachments, dir.as_deref())
        })
        .await
        .unwrap_or_default()
    }

    /// The images a message attaches, as the SDK takes them.
    async fn images(&self, attachments: &[Value]) -> ProviderResult<Vec<Value>> {
        let dir = self.shared.config.attachments_dir.clone();
        let images: Vec<Value> = attachments
            .iter()
            .filter(|a| conn_provider_support::attachments::is_native_image(a))
            .cloned()
            .collect();
        tokio::task::spawn_blocking(move || {
            images
                .iter()
                .map(|attachment| {
                    let path =
                        conn_provider_support::attachments::saved_path(dir.as_deref(), attachment)
                            .ok_or_else(|| ProviderError::Protocol {
                                detail: format!(
                                    "Invalid attachment id '{}'.",
                                    attachment["id"].as_str().unwrap_or_default()
                                ),
                            })?;
                    let bytes = std::fs::read(&path).map_err(|_| ProviderError::Protocol {
                        detail: format!(
                            "Failed to read attachment '{}'.",
                            attachment["id"].as_str().unwrap_or_default()
                        ),
                    })?;
                    let mime =
                        conn_provider_support::attachments::image_mime_type_from_bytes(&bytes)
                            .map(str::to_owned)
                            .or_else(|| attachment["mimeType"].as_str().map(str::to_owned));
                    Ok(json!({"data": conn_support::base64::encode(&bytes), "mimeType": mime}))
                })
                .collect::<ProviderResult<Vec<Value>>>()
        })
        .await
        .map_err(|e| failed("attachments", e.to_string()))?
    }

    /// `resolveUserMessage`.
    async fn resolve_message(
        &self,
        input: &TurnInput,
        has_mcp: bool,
        has_device_tools: bool,
        delivered: &Delivered,
        interrupted: Option<&str>,
    ) -> ProviderResult<Resolved> {
        let raw = input.message.text.as_str();
        let attachments: Vec<Value> = input.message.attachments.iter().map(to_json).collect();
        let trimmed = raw.trim();
        if (trimmed == "/compress" || trimmed == "/compact") && attachments.is_empty() {
            return Ok(Resolved {
                message: json!("/compress"),
                prompt: None,
                runtime_instructions: None,
            });
        }
        let text = self.message_text(raw, &attachments).await;
        let new_text = prompt::orchestration_prompt(
            &self.shared.config.texts,
            &text,
            has_mcp,
            has_device_tools,
            delivered,
        );
        let user_text = prompt::with_interrupted(interrupted, new_text);
        let images = self.images(&attachments).await?;
        if user_text.is_empty() && images.is_empty() {
            return Err(ProviderError::Protocol {
                detail: "Grok Build turn requires non-empty text or attachments.".into(),
            });
        }
        let model = to_json(&input.model_selection)["model"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let runtime = prompt::runtime_instructions(&model);
        // Resend only on a new, compacted or rewound conversation, or when they change.
        let send_runtime = delivered.runtime.as_deref() != Some(runtime.as_str());
        let text = if !send_runtime {
            user_text.clone()
        } else if user_text.is_empty() {
            runtime.clone()
        } else {
            format!("{user_text}\n\n{runtime}")
        };
        Ok(Resolved {
            message: if images.is_empty() {
                json!(text)
            } else {
                json!({"text": text, "images": images})
            },
            prompt: Some(user_text),
            runtime_instructions: send_runtime.then_some(runtime),
        })
    }

    async fn start(&self, input: TurnInput) -> ProviderResult<()> {
        let shared = &self.shared;
        if let Some(active) = lock(&shared.state).active.as_ref() {
            return Err(ProviderError::Protocol {
                detail: format!(
                    "Grok Build provider turn {} is still active.",
                    active.turn.facts.provider_turn_id
                ),
            });
        }
        let agent_id = native_id(&input.provider_thread)?;
        let selection = to_json(&input.model_selection);
        let agent = shared
            .open_agent(
                "resume",
                Some(&agent_id),
                store_cwd_of(&input.provider_thread),
                input.thread_id.as_str(),
                &selection,
                &input.runtime_policy,
            )
            .await?;
        let (delivered, interrupted, resumed_agent, mcp_servers, blocked) = {
            let state = lock(&shared.state);
            // A conversation this process has not sent to was told on its first run.
            let delivered = match &state.told {
                Some((told_agent, told)) if *told_agent == agent.native_id => told.clone(),
                _ => Delivered {
                    orchestration: input
                        .native_thread_has_turns
                        .unwrap_or(input.run_ordinal > 1),
                    ..Delivered::default()
                },
            };
            (
                delivered,
                state.interrupted.clone(),
                state.resumed_agent.clone(),
                state.mcp_servers.clone(),
                state.blocked.clone(),
            )
        };
        let interrupted = interrupted.filter(|i| i.agent == agent.native_id);
        let dropped = match &interrupted {
            Some(i) => !shared
                .call(
                    &agent.handle,
                    "runCheckpointed",
                    json!([i.run_id]),
                    READ_TIMEOUT,
                )
                .await
                .is_ok_and(|v| v == true),
            None => false,
        };
        let dropped = interrupted.clone().filter(|_| dropped);
        // Cursor's ResumeAction continues from the latest checkpoint; an earlier stop replays
        // the request it dropped. A resume Cursor cannot do sends the message instead.
        let resume = if input.restart_continuation_of_run_id.is_none() {
            None
        } else if dropped.is_some() {
            Some("replay")
        } else if interrupted.is_some()
            || resumed_agent.as_deref() == Some(agent.native_id.as_str())
            || shared
                .call(&agent.handle, "runCheckpointed", json!([]), READ_TIMEOUT)
                .await
                .is_ok_and(|v| v == true)
        {
            Some("native")
        } else {
            None
        };
        let catalog = lock(&shared.catalog).clone();
        let sdk_model =
            model::sdk_model_selection(&selection, &catalog.models, &catalog.sdk_models);
        let mode = options::mode(&input.runtime_policy);
        let mut blocked = blocked;
        let mut notice: Vec<String> = Vec::new();
        let mut attempt = 0;
        let (run, resolved, has_mcp, has_device) = loop {
            attempt += 1;
            let servers: Vec<McpServer> = mcp_servers
                .iter()
                .filter(|s| !blocked.contains(&s.name))
                .cloned()
                .collect();
            let own = servers.iter().find(|s| s.name == crate::MCP_SERVER);
            let has_mcp = own.is_some();
            let has_device = own.is_some_and(|s| s.device_tools);
            let resolved = match resume {
                Some("native") => Resolved {
                    message: json!(""),
                    prompt: None,
                    runtime_instructions: interrupted
                        .as_ref()
                        .and_then(|i| i.runtime_instructions.clone()),
                },
                Some(_) => {
                    let d = dropped
                        .clone()
                        .ok_or_else(|| failed("start_turn", "no dropped request"))?;
                    Resolved {
                        message: d.message,
                        prompt: Some(d.text),
                        runtime_instructions: d.runtime_instructions,
                    }
                }
                None => {
                    self.resolve_message(
                        &input,
                        has_mcp,
                        has_device,
                        &delivered,
                        dropped.as_ref().map(|d| d.text.as_str()),
                    )
                    .await?
                }
            };
            let compacted = resume.is_none() && resolved.prompt.is_none();
            let servers_json = options::mcp_servers(&servers, &blocked);
            let mut send_options = json!({"model": sdk_model, "mode": mode});
            if !servers_json.is_empty() {
                send_options["mcpServers"] = Value::Object(servers_json);
            }
            let args = json!([{
                "message": resolved.message,
                "summarize": compacted,
                "resume": resume == Some("native"),
                "options": send_options,
                "listenBackgroundShells": true,
            }]);
            match shared.call(&agent.handle, "send", args, CALL_TIMEOUT).await {
                Ok(run) => break (run, resolved, has_mcp, has_device),
                Err((method, error)) => {
                    let servers = blocked_servers(&error);
                    if attempt == 1 && !servers.is_empty() {
                        eprintln!(
                            "conn-provider-cursor: MCP servers blocked by team policy: {servers:?}"
                        );
                        for server in &servers {
                            if !blocked.contains(server) {
                                blocked.push(server.clone());
                            }
                        }
                        notice = servers;
                        continue;
                    }
                    let message = error["message"].as_str().unwrap_or_default();
                    if error["sdkErrorKind"] == "ConfigurationError"
                        && message.starts_with("Cannot use this model:")
                    {
                        return Err(failed(
                            "start_turn",
                            format!(
                                "Grok Build cannot run the model \"{}\". Choose a model available in your Grok Build account, or use OpenCode for OpenRouter and other API-key models.",
                                selection["model"].as_str().unwrap_or_default()
                            ),
                        ));
                    }
                    return Err(failed("start_turn", sdk_failure_message(&method, &error)));
                }
            }
        };
        let compacted = resume.is_none() && resolved.prompt.is_none();
        let run_id = run["runId"].as_str().unwrap_or_default().to_owned();
        let now = shared.now();
        let provider_turn_id = ids::provider_turn_id(DRIVER, &run_id);
        let provider_thread = to_json(&input.provider_thread);
        let mut turn = Turn::new(TurnFacts {
            thread_id: input.thread_id.as_str().to_owned(),
            run_id: input.run_id.as_str().to_owned(),
            run_ordinal: input.run_ordinal,
            provider_turn_ordinal: input.provider_turn_ordinal,
            attempt_id: input.attempt_id.as_str().to_owned(),
            root_node_id: input.root_node_id.as_str().to_owned(),
            provider_thread_id: input.provider_thread.id.as_str().to_owned(),
            instance_id: shared.config.instance_id.clone(),
            app_thread: to_json(&input.app_thread),
            model_selection: selection.clone(),
            native_run_id: run_id.clone(),
            provider_turn_id: provider_turn_id.clone(),
            started_at: now.clone(),
        });
        turn.compacted = compacted;
        let mut events = Vec::new();
        let pending_done;
        {
            let mut state = lock(&shared.state);
            if !notice.is_empty() {
                state.blocked = blocked.clone();
            }
            // A resume sends no new instructions.
            if resume.is_none() {
                state.told = Some((
                    agent.native_id.clone(),
                    Delivered {
                        orchestration: !compacted && (delivered.orchestration || has_mcp),
                        device: !compacted && has_device,
                        background_wait: !compacted && (delivered.background_wait || has_mcp),
                        runtime: if compacted {
                            None
                        } else {
                            delivered.runtime.clone()
                        },
                    },
                ));
            }
            if !compacted && resume != Some("native") {
                state.interrupted = None;
            }
            if !compacted {
                state.resumed_agent = (resume == Some("native")).then(|| agent.native_id.clone());
            }
            state.latest_run_id = Some(input.run_id.as_str().to_owned());
            if let Ok(provider_turn) = from_json(turn.provider_turn("running", None, None, false)) {
                events.push(ProviderEvent::ProviderTurnUpdated {
                    thread_id: Some(input.thread_id.clone()),
                    provider_turn,
                });
            }
            let mut thread = provider_thread.clone();
            thread["providerSessionId"] = json!(shared.id.as_str());
            thread["status"] = json!("active");
            thread["updatedAt"] = json!(now);
            events.extend(Shared::thread_event(&mut state, thread));
            if !notice.is_empty() {
                events.extend(turn.notice(&mut SystemEnv, &blocked_notice(&notice)));
            }
            let pending = std::mem::take(&mut state.pending);
            let mut done = None;
            let mut plans = std::mem::take(&mut state.plans);
            for (pending_run, item) in pending {
                if pending_run != run_id {
                    continue;
                }
                if let Some(update) = item.get("delta") {
                    events.extend(turn.update(&mut SystemEnv, &mut plans, update));
                } else if let Some(message) = item.get("done") {
                    done = Some(message.clone());
                }
            }
            state.plans = plans;
            pending_done = done;
            state.active = Some(Active {
                turn,
                agent: agent.native_id.clone(),
                handle: agent.handle.clone(),
                provider_thread,
                prompt: resolved.prompt,
                message: resolved.message,
                runtime_instructions: resolved.runtime_instructions,
                done: Arc::new(Notify::new()),
            });
        }
        shared.send_events(events).await;
        let held = std::mem::take(&mut lock(&shared.state).pending_shells);
        for (agent, event) in held {
            shared.on_shell(&agent, event).await;
        }
        if let Some(message) = pending_done {
            let shared = shared.clone();
            tokio::spawn(async move { shared.finish_run(&run_id, message).await });
        }
        Ok(())
    }

    async fn interrupt(&self, input: InterruptInput) -> ProviderResult<()> {
        let shared = &self.shared;
        let (calls, target) = {
            let mut state = lock(&shared.state);
            // A user Stop ends what the agent left running too.
            if let Some(run) = state.latest_run_id.clone()
                && !state.stopped_runs.contains(&run)
            {
                if state.stopped_runs.len() >= 64 {
                    state.stopped_runs.remove(0);
                }
                state.stopped_runs.push(run);
            }
            let calls = shared.stop_shells(&mut state, Some(input.provider_thread.id.as_str()));
            let target = state.active.as_mut().and_then(|active| {
                (active.turn.facts.provider_turn_id == input.provider_turn_id.as_str()).then(|| {
                    active.turn.interrupted = true;
                    (
                        active.handle.clone(),
                        active.turn.facts.native_run_id.clone(),
                        active.done.clone(),
                    )
                })
            });
            (calls, target)
        };
        shared.stop_shell_calls(calls).await;
        let Some((handle, run_id, done)) = target else {
            return Err(ProviderError::Protocol {
                detail: format!(
                    "Grok Build provider turn {} is not active.",
                    input.provider_turn_id
                ),
            });
        };
        let notified = done.notified();
        if let Err((method, error)) = shared
            .call(&handle, "cancel", json!([run_id]), READ_TIMEOUT)
            .await
        {
            return Err(failed(
                "interrupt_turn",
                sdk_failure_message(&method, &error),
            ));
        }
        if tokio::time::timeout(INTERRUPT_WAIT, notified).await.is_ok() {
            return Ok(());
        }
        eprintln!(
            "conn-provider-cursor: run {run_id} did not stop within 10 s; ending it as interrupted"
        );
        shared
            .finalize(&run_id, TurnStatus::Interrupted, None)
            .await;
        Ok(())
    }
}

impl Session for CursorSession {
    fn provider_session_id(&self) -> &ProviderSessionId {
        &self.shared.id
    }

    fn ensure_thread(
        &self,
        input: EnsureThreadInput,
    ) -> BoxFuture<'_, ProviderResult<ProviderThread>> {
        Box::pin(async move {
            let selection = to_json(&input.model_selection);
            let opened = self
                .shared
                .open_agent(
                    "create",
                    None,
                    None,
                    input.thread_id.as_str(),
                    &selection,
                    &input.runtime_policy,
                )
                .await?;
            let now = self.shared.now();
            let thread =
                self.shared
                    .provider_thread_json(&opened.native_id, &opened.store_cwd, &now);
            from_json(thread).map_err(|e| ProviderError::Protocol {
                detail: e.to_string(),
            })
        })
    }

    fn resume_thread(
        &self,
        input: ResumeThreadInput,
    ) -> BoxFuture<'_, ProviderResult<ProviderThread>> {
        Box::pin(async move {
            let agent_id = native_id(&input.provider_thread)?;
            let selection = input
                .model_selection
                .as_ref()
                .map_or_else(|| self.shared.model_selection.clone(), to_json);
            let policy = input
                .runtime_policy
                .clone()
                .unwrap_or_else(|| self.shared.runtime_policy.clone());
            let thread_id = input
                .thread_id
                .as_ref()
                .map_or_else(|| self.shared.thread_id.clone(), |t| t.as_str().to_owned());
            let opened = self
                .shared
                .open_agent(
                    "resume",
                    Some(&agent_id),
                    store_cwd_of(&input.provider_thread),
                    &thread_id,
                    &selection,
                    &policy,
                )
                .await?;
            let mut thread = to_json(&input.provider_thread);
            if !thread["nativeMetadata"].is_object() {
                thread["nativeMetadata"] = json!({});
            }
            thread["nativeMetadata"]["cursorStoreCwd"] = json!(opened.store_cwd);
            thread["providerSessionId"] = json!(self.shared.id.as_str());
            thread["status"] = json!("idle");
            thread["updatedAt"] = json!(self.shared.now());
            from_json(thread).map_err(|e| ProviderError::Protocol {
                detail: e.to_string(),
            })
        })
    }

    fn start_turn(&self, input: TurnInput) -> BoxFuture<'_, ProviderResult<()>> {
        Box::pin(self.start(input))
    }

    fn steer_turn(&self, input: SteerInput) -> BoxFuture<'_, ProviderResult<()>> {
        Box::pin(async move {
            let target = {
                let state = lock(&self.shared.state);
                state.active.as_ref().and_then(|a| {
                    (!a.turn.finalized
                        && a.turn.facts.provider_turn_id == input.provider_turn_id.as_str())
                    .then(|| (a.handle.clone(), a.turn.facts.native_run_id.clone()))
                })
            };
            let Some((handle, run_id)) = target else {
                return Err(ProviderError::Protocol {
                    detail: format!(
                        "Grok Build provider turn {} is not active.",
                        input.provider_turn_id
                    ),
                });
            };
            let attachments: Vec<Value> = input.message.attachments.iter().map(to_json).collect();
            // The live run already has the runtime instructions from its start.
            let text = self.message_text(&input.message.text, &attachments).await;
            if text.trim().is_empty() {
                return Err(ProviderError::Protocol {
                    detail: "Grok Build steer requires non-empty text.".into(),
                });
            }
            let outcome = self
                .shared
                .call(&handle, "steer", json!([run_id, text]), CALL_TIMEOUT)
                .await
                .map_err(|(method, error)| {
                    failed("steer_turn", sdk_failure_message(&method, &error))
                })?;
            if outcome == "complete_delivered" {
                return Ok(());
            }
            let interrupted = lock(&self.shared.state)
                .active
                .as_ref()
                .is_some_and(|a| a.turn.interrupted);
            if interrupted {
                return Err(ProviderError::Protocol {
                    detail: "Grok Build steer was interrupted before the run could take it.".into(),
                });
            }
            // `ProviderAdapterSteerDeclinedError`: the engine queues the message instead.
            Err(failed(
                "steer_turn",
                "Grok Build declined the steer; it runs as a follow-up.",
            ))
        })
    }

    fn interrupt_turn(&self, input: InterruptInput) -> BoxFuture<'_, ProviderResult<()>> {
        Box::pin(self.interrupt(input))
    }

    fn stop_background_work(&self, input: InterruptInput) -> BoxFuture<'_, ProviderResult<()>> {
        Box::pin(async move {
            let calls = {
                let mut state = lock(&self.shared.state);
                if let Some(run) = state.latest_run_id.clone()
                    && !state.stopped_runs.contains(&run)
                {
                    if state.stopped_runs.len() >= 64 {
                        state.stopped_runs.remove(0);
                    }
                    state.stopped_runs.push(run);
                }
                self.shared
                    .stop_shells(&mut state, Some(input.provider_thread.id.as_str()))
            };
            self.shared.stop_shell_calls(calls).await;
            Ok(())
        })
    }

    fn respond_to_runtime_request(
        &self,
        _input: RuntimeRequestResponse,
    ) -> BoxFuture<'_, ProviderResult<()>> {
        Box::pin(async {
            Err(ProviderError::Protocol {
                detail: "Cursor Agent SDK does not expose interactive approval requests.".into(),
            })
        })
    }

    fn set_mcp_servers(&self, servers: Vec<McpServer>) -> BoxFuture<'_, ProviderResult<()>> {
        Box::pin(async move {
            lock(&self.shared.state).mcp_servers = servers;
            Ok(())
        })
    }

    fn has_pending_background_work(&self) -> bool {
        !lock(&self.shared.state).shells.is_empty()
    }

    fn await_background_tasks(
        &self,
        input: AwaitBackgroundTasksInput,
    ) -> BoxFuture<'_, ProviderResult<Vec<String>>> {
        Box::pin(async move {
            let (matched, event) = {
                let mut state = lock(&self.shared.state);
                let thread_id = input.provider_thread.id.as_str().to_owned();
                let mut matched = Vec::new();
                let mut seen = std::collections::HashSet::new();
                for task in &input.task_ids {
                    if !seen.insert(task.clone()) {
                        continue;
                    }
                    // Cursor shows the agent a shell's id and its pid; either names it.
                    let shell = state.shells.iter_mut().find(|s| {
                        (s.id == *task || s.pid.is_some_and(|p| p.to_string() == *task))
                            && s.provider_thread_id == thread_id
                    });
                    if let Some(shell) = shell {
                        shell.awaited = input.awaited;
                        shell.needs_user_action = false;
                        matched.push(task.clone());
                    }
                }
                let event = if matched.is_empty() {
                    None
                } else {
                    self.shared.republish_shells(&mut state, &thread_id)
                };
                (matched, event)
            };
            self.shared.send_events(event.into_iter().collect()).await;
            Ok(matched)
        })
    }

    fn stop_task(&self, input: StopTaskInput) -> BoxFuture<'_, ProviderResult<()>> {
        Box::pin(async move {
            let call = {
                let state = lock(&self.shared.state);
                state
                    .shells
                    .iter()
                    .find(|s| {
                        s.id == input.task_id
                            && s.provider_thread_id == input.provider_thread.id.as_str()
                    })
                    .and(state.live.as_ref())
                    .map(|l| (l.handle.clone(), input.task_id.clone()))
            };
            self.shared
                .stop_shell_calls(call.into_iter().collect())
                .await;
            Ok(())
        })
    }

    fn read_thread_snapshot(
        &self,
        provider_thread: ProviderThread,
    ) -> BoxFuture<'_, ProviderResult<ThreadSnapshot>> {
        Box::pin(async move {
            let agent_id = native_id(&provider_thread)?;
            let thread_json = to_json(&provider_thread);
            let thread_id = thread_json["appThreadId"]
                .as_str()
                .map_or_else(|| self.shared.thread_id.clone(), str::to_owned);
            let agent = self
                .shared
                .open_agent(
                    "resume",
                    Some(&agent_id),
                    store_cwd_of(&provider_thread),
                    &thread_id,
                    &self.shared.model_selection,
                    &self.shared.runtime_policy,
                )
                .await?;
            let messages = self
                .shared
                .call(&agent.handle, "listMessages", json!([]), READ_TIMEOUT)
                .await
                .map_err(|(method, error)| {
                    failed("read_thread_snapshot", sdk_failure_message(&method, &error))
                })?;
            let now = self.shared.now();
            let projected = messages
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|message| {
                    let text = text_from_agent_message(message);
                    if text.is_empty() {
                        return None;
                    }
                    let role = message["type"].as_str().unwrap_or("assistant");
                    from_json(json!({
                        "createdBy": if role == "user" { "user" } else { "agent" },
                        "creationSource": "provider",
                        "id": ids::message_from_item(DRIVER, message["uuid"].as_str().unwrap_or_default()),
                        "threadId": thread_id, "runId": null, "nodeId": null, "role": role,
                        "text": text, "attachments": [], "streaming": false,
                        "createdAt": now, "updatedAt": now,
                    }))
                    .ok()
                })
                .collect();
            let mut thread = thread_json;
            thread["providerSessionId"] = json!(self.shared.id.as_str());
            thread["status"] = json!("idle");
            thread["updatedAt"] = json!(now);
            Ok(ThreadSnapshot {
                provider_thread: from_json(thread).map_err(|e| ProviderError::Protocol {
                    detail: e.to_string(),
                })?,
                provider_turns: Vec::new(),
                messages: projected,
                reasoning_message_ids: Vec::new(),
                runtime_requests: Vec::new(),
            })
        })
    }

    fn rollback_thread(
        &self,
        input: RollbackThreadInput,
    ) -> BoxFuture<'_, ProviderResult<ThreadSnapshot>> {
        Box::pin(async move {
            let shared = &self.shared;
            if let Some(active) = lock(&shared.state).active.as_ref() {
                return Err(ProviderError::Protocol {
                    detail: format!(
                        "Cannot roll back Grok Build provider thread {} while turn {} is active.",
                        input.provider_thread.id, active.turn.facts.provider_turn_id
                    ),
                });
            }
            let mut thread = to_json(&input.provider_thread);
            let thread_id = thread["appThreadId"]
                .as_str()
                .map_or_else(|| shared.thread_id.clone(), str::to_owned);
            let now = shared.now();
            // The kept turns may predate a compaction, so the instructions are sent again.
            let forget = |agent: &str| {
                let mut state = lock(&shared.state);
                state.told = Some((agent.to_owned(), Delivered::default()));
                state.interrupted = None;
                state.resumed_agent = None;
                shared.stop_shells(&mut state, Some(input.provider_thread.id.as_str()))
            };
            match &input.target {
                RollbackTarget::ProviderTurn { provider_turn, .. } => {
                    let kept = to_json(provider_turn)["nativeTurnRef"]["nativeId"]
                        .as_str()
                        .map(str::to_owned)
                        .ok_or_else(|| ProviderError::Protocol {
                            detail: format!(
                                "Provider turn {} has no Grok Build run id.",
                                provider_turn.id
                            ),
                        })?;
                    let agent = shared
                        .open_agent(
                            "resume",
                            Some(&native_id(&input.provider_thread)?),
                            store_cwd_of(&input.provider_thread),
                            &thread_id,
                            &shared.model_selection,
                            &shared.runtime_policy,
                        )
                        .await?;
                    shared
                        .call(&agent.handle, "rewindAfterRun", json!([kept]), CALL_TIMEOUT)
                        .await
                        .map_err(|(method, error)| {
                            failed("rollback_thread", sdk_failure_message(&method, &error))
                        })?;
                    let calls = forget(&agent.native_id);
                    shared.stop_shell_calls(calls).await;
                    // The open agent keeps its old conversation in memory: reopen it next time.
                    agent.handle.close().await;
                    lock(&shared.state).live = None;
                }
                RollbackTarget::ThreadStart { .. } => {
                    // The first run starts without a checkpoint, so nothing to rewind onto.
                    let opened = shared
                        .open_agent(
                            "create",
                            None,
                            None,
                            &thread_id,
                            &shared.model_selection,
                            &shared.runtime_policy,
                        )
                        .await?;
                    let calls = forget(&opened.native_id);
                    shared.stop_shell_calls(calls).await;
                    thread["nativeThreadRef"] = json!({"driver": DRIVER, "nativeId": opened.native_id, "strength": "strong"});
                    thread["nativeConversationHeadRef"] = Value::Null;
                    if !thread["nativeMetadata"].is_object() {
                        thread["nativeMetadata"] = json!({});
                    }
                    thread["nativeMetadata"]["cursorStoreCwd"] = json!(opened.store_cwd);
                }
            }
            thread["providerSessionId"] = json!(shared.id.as_str());
            thread["status"] = json!("idle");
            thread["updatedAt"] = json!(now);
            Ok(ThreadSnapshot {
                provider_thread: from_json(thread).map_err(|e| ProviderError::Protocol {
                    detail: e.to_string(),
                })?,
                provider_turns: Vec::new(),
                messages: Vec::new(),
                reasoning_message_ids: Vec::new(),
                runtime_requests: Vec::new(),
            })
        })
    }

    fn close(&self) -> BoxFuture<'_, Closed> {
        Box::pin(async move {
            let shared = &self.shared;
            let (calls, live, active) = {
                let mut state = lock(&shared.state);
                state.closing = true;
                let calls = shared.stop_shells(&mut state, None);
                let active = state
                    .active
                    .as_ref()
                    .filter(|a| !a.turn.finalized)
                    .map(|a| a.turn.facts.native_run_id.clone());
                (calls, state.live.take(), active)
            };
            shared.stop_shell_calls(calls).await;
            if let Some(run_id) = active {
                shared
                    .finalize(&run_id, TurnStatus::Interrupted, None)
                    .await;
            }
            if let Some(live) = live {
                live.handle.close().await;
            }
            shared.helper.stop_if_idle().await;
            Closed::RuntimeStopped
        })
    }
}

/// `textFromAgentMessage`.
fn text_from_agent_message(message: &Value) -> String {
    let value = &message["message"];
    if let Some(text) = value.as_str() {
        return text.to_owned();
    }
    for path in [
        &["text"][..],
        &["message", "text"],
        &["userMessage", "text"],
        &["assistantMessage", "text"],
    ] {
        let mut current = value;
        for key in path {
            current = &current[*key];
        }
        if let Some(text) = current.as_str() {
            return text.to_owned();
        }
    }
    value["content"]
        .as_array()
        .map(|parts| {
            parts
                .iter()
                .filter_map(|p| p["text"].as_str())
                .collect::<String>()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failure_messages_follow_t3() {
        assert_eq!(
            sdk_failure_message(
                "run.start",
                &json!({"message": "Invalid User API Key", "code": "error", "status": 401})
            ),
            "Cursor Agent SDK run.start failed: Invalid User API Key (HTTP 401)"
        );
        assert_eq!(
            sdk_failure_message(
                "run.wait",
                &json!({"message": "boom", "code": "unavailable"})
            ),
            "Cursor Agent SDK run.wait failed: boom (unavailable)"
        );
        assert_eq!(
            sdk_failure_message("agent.create", &json!({})),
            "Cursor Agent SDK agent.create failed."
        );
    }

    #[test]
    fn usage_limits_are_recognized() {
        assert!(is_usage_limit(&json!({"code": "PRO_USER_USAGE_LIMIT"})));
        assert!(is_usage_limit(&json!({"status": 429})));
        assert!(is_usage_limit(&json!({"name": "RateLimitError"})));
        assert!(!is_usage_limit(&json!({"code": "unavailable"})));
    }

    #[test]
    fn blocked_servers_come_from_the_error_chain() {
        let error = json!({"name": "UnknownAgentError", "message": "x", "cause": {"name": "InlineMcpServersBlockedError", "servers": ["conn", "linear"]}});
        assert_eq!(blocked_servers(&error), vec!["conn", "linear"]);
        assert!(
            blocked_notice(&["conn".into(), "linear".into()])
                .contains("blocks linear, so Grok Build runs without that server.")
        );
    }

    #[test]
    fn shell_details_cut_long_commands() {
        assert_eq!(
            shell_detail("make", Some(0), Some("/tmp/o")),
            "Background command completed (exit 0): make\n\nOutput: /tmp/o"
        );
        let long = "x".repeat(250);
        assert!(shell_detail(&long, None, None).ends_with("..."));
    }

    #[test]
    fn agent_messages_read_their_text() {
        assert_eq!(text_from_agent_message(&json!({"message": "hi"})), "hi");
        assert_eq!(
            text_from_agent_message(&json!({"message": {"assistantMessage": {"text": "a"}}})),
            "a"
        );
        assert_eq!(
            text_from_agent_message(
                &json!({"message": {"content": [{"text": "a"}, {"text": "b"}]}})
            ),
            "ab"
        );
    }
}
