//! Grok Build SDK `InteractionUpdate`s → `ProviderEvent`s, as `handleInteractionUpdate`,
//! `emitToolArtifacts`, `emitSubagent` and `finalizeTurn` in T3's
//! `packages/provider-cursor/src/server/adapter.ts` project them. Pure: the session feeds it
//! updates and sends what it returns; replay tests feed it recorded updates.

use std::collections::HashMap;

use conn_contract::from_json;
use conn_provider::{ProviderEvent, TerminalCause, ThreadDisposition, TurnStatus, TurnTerminal};
use conn_provider_support::ids::{self, Env, join_id};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::DRIVER;
use crate::tools;
use crate::transport::TransportFailure;

/// `MAX_CURSOR_STREAMED_OUTPUT_CHARS`.
const MAX_STREAMED_OUTPUT_CHARS: usize = 256 * 1024;
/// Subagent and tool rows kept per turn; the SDK reports far fewer.
const MAX_TRACKED: usize = 4_096;

/// `CURSOR_POST_TURN_RETRY_ERRORS`.
const POST_TURN_RETRY_ERRORS: [&str; 2] = [
    "Agent turn stopped after repeated resume attempts made no progress",
    "Connection failed repeatedly",
];

/// Where a row goes: the parent turn, or a subagent's child thread (`CursorProjectionTarget`).
#[derive(Clone, Debug)]
struct Target {
    thread_id: String,
    run_id: Option<String>,
    root_node_id: String,
    parent_node_id: String,
    provider_thread_id: Option<String>,
    provider_turn_id: Option<String>,
}

#[derive(Clone, Debug)]
struct ActiveTool {
    call_id: String,
    tool: Value,
    target: Target,
    ordinal: u32,
    started_at: String,
    streamed_output: String,
}

#[derive(Clone, Debug)]
struct Segment {
    native_item_id: String,
    started_at: String,
    ordinal: u32,
    text: String,
}

#[derive(Clone, Debug, Default)]
struct TextStream {
    current: Option<Segment>,
    next_segment: u32,
}

#[derive(Clone, Debug)]
struct ActiveSubagent {
    task: Value,
    tool: Value,
    call_id: String,
    child_thread_id: String,
    child_root_node_id: String,
    turn_item_id: String,
    turn_item_ordinal: u32,
    next_child_ordinal: u32,
    result_projected: bool,
    live_tool_call_ids: Vec<String>,
    streamed_assistant_text: String,
    tools: Vec<ActiveTool>,
    assistant: TextStream,
    reasoning: TextStream,
}

/// `CursorTurnUsage`: what Cursor billed, summed over the run's `turn-ended` updates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Usage {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub reasoning: Option<u64>,
}

impl Usage {
    fn from_update(usage: &Value) -> Option<Self> {
        Some(Self {
            input: usage["inputTokens"].as_u64()?,
            output: usage["outputTokens"].as_u64()?,
            cache_read: usage["cacheReadTokens"].as_u64()?,
            cache_write: usage["cacheWriteTokens"].as_u64()?,
            reasoning: usage["reasoningTokens"].as_u64(),
        })
    }

    /// `addCursorTurnUsage`.
    fn add(total: Option<Self>, usage: Self) -> Self {
        let Some(total) = total else { return usage };
        let reasoning = match (total.reasoning, usage.reasoning) {
            (None, None) => None,
            (a, b) => Some(a.unwrap_or(0).saturating_add(b.unwrap_or(0))),
        };
        Self {
            input: total.input.saturating_add(usage.input),
            output: total.output.saturating_add(usage.output),
            cache_read: total.cache_read.saturating_add(usage.cache_read),
            cache_write: total.cache_write.saturating_add(usage.cache_write),
            reasoning,
        }
    }
}

/// The fixed facts of one turn (`ProviderAdapterV2TurnInput` and the run).
#[derive(Clone, Debug)]
pub(crate) struct TurnFacts {
    pub thread_id: String,
    pub run_id: String,
    pub run_ordinal: u32,
    pub provider_turn_ordinal: u32,
    pub attempt_id: String,
    pub root_node_id: String,
    pub provider_thread_id: String,
    pub instance_id: String,
    pub app_thread: Value,
    pub model_selection: Value,
    /// The SDK run id.
    pub native_run_id: String,
    pub provider_turn_id: String,
    pub started_at: String,
}

/// `ActiveCursorTurn`: the projection state of one run.
#[derive(Debug)]
pub(crate) struct Turn {
    pub facts: TurnFacts,
    item_ordinals: HashMap<String, u32>,
    tools: Vec<ActiveTool>,
    subagents: Vec<ActiveSubagent>,
    assistant: TextStream,
    assistant_reply: TransportFailure,
    reasoning: TextStream,
    pub compacted: bool,
    pub interrupted: bool,
    pub finalized: bool,
    /// The agent's latest turn ended and no new work started since.
    pub turn_ended: bool,
    pub usage: Option<Usage>,
}

/// Plan ids by native item, for the session (`planIds`).
pub(crate) type PlanIds = HashMap<String, String>;

fn ordinal_of(map: &mut HashMap<String, u32>, base: u32, native: &str) -> u32 {
    if let Some(existing) = map.get(native) {
        return *existing;
    }
    let size = u32::try_from(map.len()).unwrap_or(u32::MAX);
    let ordinal = base
        .saturating_mul(100)
        .saturating_add(size)
        .saturating_add(1);
    if map.len() < MAX_TRACKED * 4 {
        map.insert(native.to_owned(), ordinal);
    }
    ordinal
}

fn push<T: serde::de::DeserializeOwned>(
    out: &mut Vec<ProviderEvent>,
    make: impl FnOnce(T) -> ProviderEvent,
    value: Value,
) {
    match from_json(value) {
        Ok(typed) => out.push(make(typed)),
        Err(error) => eprintln!("conn-provider-cursor: skipped an invalid row: {error}"),
    }
}

fn node_event(out: &mut Vec<ProviderEvent>, node: Value) {
    push(out, |node| ProviderEvent::NodeUpdated { node }, node);
}

fn item_event(out: &mut Vec<ProviderEvent>, item: Value) {
    push(
        out,
        |turn_item| ProviderEvent::TurnItemUpdated { turn_item },
        item,
    );
}

fn native_ref(id: &str, strength: &str) -> Value {
    json!({"driver": DRIVER, "nativeId": id, "strength": strength})
}

/// `IdAllocator.derive.subagentThread` for Cursor (no instance in the legacy id).
pub(crate) fn subagent_thread_id(native_thread_id: &str) -> String {
    let legacy = join_id(
        "thread",
        &["provider", DRIVER, "native-thread", native_thread_id],
    );
    let digest = Sha256::digest(legacy.as_bytes());
    format!(
        "thread:subagent:{}",
        conn_support::hex::hex(digest.get(..8).unwrap_or(&[]))
    )
}

const TITLE_MAX_CHARS: usize = 72;

/// `subagentThreadTitle`.
fn child_title(parent_title: &str, title: Option<&str>, prompt: &str, ordinal: usize) -> String {
    let detail = title
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .unwrap_or(prompt.trim());
    if detail.is_empty() {
        return format!("{parent_title} subagent {ordinal}");
    }
    if detail.chars().count() <= TITLE_MAX_CHARS {
        return detail.to_owned();
    }
    let cut: String = detail.chars().take(TITLE_MAX_CHARS - 3).collect();
    format!("{cut}...")
}

/// `makeSubagentChildThread`: the parent app thread with the child's identity.
fn child_app_thread(
    parent: &Value,
    child_thread_id: &str,
    parent_node_id: &str,
    instance_id: &str,
    model_selection: Value,
    title: String,
    now: &str,
) -> Value {
    let mut thread = parent.clone();
    let root = parent["lineage"]["rootThreadId"].clone();
    let parent_thread_id = parent["id"].clone();
    if let Some(map) = thread.as_object_mut() {
        map.remove("historyOrigin");
        map.remove("delegatedFrom");
        for (key, value) in [
            ("createdBy", json!("agent")),
            ("creationSource", json!("provider")),
            ("id", json!(child_thread_id)),
            ("title", json!(title)),
            ("titleRegeneration", Value::Null),
            ("titleRenamed", json!(false)),
            ("linkedPullRequest", Value::Null),
            ("pullRequests", json!([])),
            ("providerInstanceId", json!(instance_id)),
            ("modelSelection", model_selection),
            ("activeProviderThreadId", Value::Null),
            (
                "lineage",
                json!({"parentThreadId": parent_thread_id, "relationshipToParent": "subagent", "rootThreadId": root}),
            ),
            (
                "forkedFrom",
                json!({"type": "node", "nodeId": parent_node_id}),
            ),
            ("createdAt", json!(now)),
            ("updatedAt", json!(now)),
        ] {
            map.insert(key.into(), value);
        }
        for key in [
            "archivedAt",
            "settledOverride",
            "settledAt",
            "snoozedUntil",
            "snoozedAt",
            "pinnedAt",
            "pinOrderKey",
            "autoSettleDisabledAt",
            "guestShare",
            "lastVisitedAt",
            "deletedAt",
        ] {
            map.insert(key.into(), Value::Null);
        }
    }
    thread
}

/// `makeSubagentConversationArtifacts`: a message and its turn item in the child thread.
#[expect(clippy::too_many_arguments, reason = "the fields of one contract row")]
fn child_message(
    out: &mut Vec<ProviderEvent>,
    child_thread: &str,
    root_node: &str,
    native_id: &str,
    role: &str,
    text: &str,
    ordinal: u32,
    sender: Option<&str>,
    now: &str,
) {
    let message_id = ids::message_from_item(DRIVER, native_id);
    let mut message = json!({
        "createdBy": "agent", "creationSource": "provider", "id": message_id,
        "threadId": child_thread, "runId": null, "nodeId": root_node, "role": role,
        "text": text, "attachments": [], "streaming": false, "createdAt": now, "updatedAt": now,
    });
    let mut item = json!({
        "id": ids::turn_item_from_item(DRIVER, native_id), "threadId": child_thread,
        "runId": null, "nodeId": root_node, "providerThreadId": null, "providerTurnId": null,
        "nativeItemRef": native_ref(native_id, "weak"), "parentItemId": null,
        "ordinal": ordinal, "status": "completed", "title": null, "startedAt": now,
        "completedAt": now, "updatedAt": now, "messageId": message_id, "text": text,
    });
    if role == "user" {
        if let Some(sender) = sender {
            message["senderThreadId"] = json!(sender);
            item["senderThreadId"] = json!(sender);
        }
        item["createdBy"] = json!("agent");
        item["creationSource"] = json!("provider");
        item["type"] = json!("user_message");
        item["inputIntent"] = json!("turn_start");
        item["attachments"] = json!([]);
    } else {
        item["type"] = json!("assistant_message");
        item["streaming"] = json!(false);
    }
    push(
        out,
        |message| ProviderEvent::MessageUpdated { message },
        message,
    );
    item_event(out, item);
}

fn is_active(status: &Value) -> bool {
    matches!(
        status.as_str(),
        Some("pending" | "running" | "waiting" | "starting")
    )
}

/// `streamedOutputTail`.
fn output_tail(output: &str) -> String {
    let count = output.chars().count();
    if count <= MAX_STREAMED_OUTPUT_CHARS {
        return output.to_owned();
    }
    output
        .chars()
        .skip(count - MAX_STREAMED_OUTPUT_CHARS)
        .collect()
}

/// `assistantTextsFromConversationSteps`.
fn assistant_texts(steps: &[Value]) -> Vec<String> {
    steps
        .iter()
        .filter_map(|step| {
            let text = if step["type"] == "assistantMessage" {
                step["message"]["text"].as_str()
            } else {
                step["assistantMessage"]["text"].as_str()
            };
            text.filter(|t| !t.is_empty()).map(str::to_owned)
        })
        .collect()
}

impl Turn {
    pub(crate) fn new(facts: TurnFacts) -> Self {
        Self {
            facts,
            item_ordinals: HashMap::new(),
            tools: Vec::new(),
            subagents: Vec::new(),
            assistant: TextStream::default(),
            assistant_reply: TransportFailure::default(),
            reasoning: TextStream::default(),
            compacted: false,
            interrupted: false,
            finalized: false,
            turn_ended: false,
            usage: None,
        }
    }

    pub(crate) fn has_subagents(&self) -> bool {
        !self.subagents.is_empty()
    }

    /// `resolveItemOrdinal`.
    pub(crate) fn ordinal(&mut self, native: &str) -> u32 {
        ordinal_of(
            &mut self.item_ordinals,
            self.facts.provider_turn_ordinal,
            native,
        )
    }

    fn parent_target(&self) -> Target {
        Target {
            thread_id: self.facts.thread_id.clone(),
            run_id: Some(self.facts.run_id.clone()),
            root_node_id: self.facts.root_node_id.clone(),
            parent_node_id: self.facts.root_node_id.clone(),
            provider_thread_id: Some(self.facts.provider_thread_id.clone()),
            provider_turn_id: Some(self.facts.provider_turn_id.clone()),
        }
    }

    /// `emitNotice`: a warning row in the turn.
    pub(crate) fn notice(&mut self, env: &mut dyn Env, text: &str) -> Vec<ProviderEvent> {
        let native = format!(
            "notice:{}:{}",
            self.facts.native_run_id,
            self.item_ordinals.len()
        );
        let now = env.now();
        let ordinal = self.ordinal(&native);
        let mut out = Vec::new();
        item_event(
            &mut out,
            json!({
                "id": ids::turn_item_from_item(DRIVER, &native),
                "threadId": self.facts.thread_id, "runId": self.facts.run_id,
                "nodeId": self.facts.root_node_id,
                "providerThreadId": self.facts.provider_thread_id,
                "providerTurnId": self.facts.provider_turn_id,
                "nativeItemRef": native_ref(&native, "weak"), "parentItemId": null,
                "ordinal": ordinal, "status": "completed", "title": null, "startedAt": now,
                "completedAt": now, "updatedAt": now, "type": "system_notice",
                "level": "warning", "message": text,
            }),
        );
        out
    }

    /// `appendTextSegment`.
    fn append_text(&mut self, env: &mut dyn Env, assistant: bool, text: &str) {
        let needs = if assistant {
            self.assistant.current.is_none()
        } else {
            self.reasoning.current.is_none()
        };
        if needs {
            let kind = if assistant { "assistant" } else { "reasoning" };
            let next = if assistant {
                self.assistant.next_segment + 1
            } else {
                self.reasoning.next_segment + 1
            };
            let native = format!("{kind}:{}:{next}", self.facts.native_run_id);
            let ordinal = self.ordinal(&native);
            let segment = Segment {
                native_item_id: native,
                started_at: env.now(),
                ordinal,
                text: String::new(),
            };
            let stream = if assistant {
                &mut self.assistant
            } else {
                &mut self.reasoning
            };
            stream.next_segment = next;
            stream.current = Some(segment);
        }
        let stream = if assistant {
            &mut self.assistant
        } else {
            &mut self.reasoning
        };
        if let Some(current) = stream.current.as_mut() {
            current.text.push_str(text);
        }
    }

    fn complete_assistant(&mut self, env: &mut dyn Env, out: &mut Vec<ProviderEvent>) {
        if let Some(segment) = self.assistant.current.take() {
            emit_text(env, out, &self.parent_target(), &segment, true, true);
        }
    }

    fn complete_reasoning(&mut self, env: &mut dyn Env, out: &mut Vec<ProviderEvent>) {
        if let Some(segment) = self.reasoning.current.take() {
            emit_text(env, out, &self.parent_target(), &segment, true, false);
        }
    }

    /// `handleInteractionUpdate`.
    pub(crate) fn update(
        &mut self,
        env: &mut dyn Env,
        plans: &mut PlanIds,
        update: &Value,
    ) -> Vec<ProviderEvent> {
        let mut out = Vec::new();
        if self.finalized {
            return out;
        }
        let kind = update["type"].as_str().unwrap_or_default();
        if kind == "turn-ended" {
            self.turn_ended = true;
            if let Some(usage) = Usage::from_update(&update["usage"]) {
                self.usage = Some(Usage::add(self.usage, usage));
            }
        } else if matches!(
            kind,
            "step-started"
                | "user-message-appended"
                | "text-delta"
                | "thinking-delta"
                | "partial-tool-call"
                | "tool-call-started"
                | "tool-call-delta"
        ) {
            self.turn_ended = false;
        }
        match kind {
            "text-delta" => {
                let text = update["text"].as_str().unwrap_or_default();
                // Classify each assistant message on its own.
                if self.assistant.current.is_none() {
                    self.assistant_reply = TransportFailure::default();
                }
                self.assistant_reply.push(text);
                self.complete_reasoning(env, &mut out);
                self.append_text(env, true, text);
                if let Some(segment) = &self.assistant.current {
                    emit_text(env, &mut out, &self.parent_target(), segment, false, true);
                }
            }
            "thinking-delta" => {
                let text = update["text"].as_str().unwrap_or_default();
                self.complete_assistant(env, &mut out);
                self.append_text(env, false, text);
                if let Some(segment) = &self.reasoning.current {
                    emit_text(env, &mut out, &self.parent_target(), segment, false, false);
                }
            }
            "thinking-completed" => self.complete_reasoning(env, &mut out),
            "tool-call-started" | "partial-tool-call" | "tool-call-completed" => {
                self.complete_assistant(env, &mut out);
                self.complete_reasoning(env, &mut out);
                self.tool_update(env, plans, update, &mut out);
            }
            "tool-call-delta" => self.task_update(env, update, &mut out),
            "step-completed" | "turn-ended" => {
                self.complete_assistant(env, &mut out);
                self.complete_reasoning(env, &mut out);
            }
            "summary-completed" => {
                if update["failed"] != true {
                    self.compacted = true;
                }
            }
            "shell-tool-call-delta" | "shell-output-delta" => {
                self.shell_output(env, update, &mut out);
            }
            _ => {}
        }
        out
    }

    fn shell_output(&mut self, _env: &mut dyn Env, update: &Value, out: &mut Vec<ProviderEvent>) {
        let call_id = if update["type"] == "shell-tool-call-delta" {
            update["callId"].as_str()
        } else {
            update["event"]["toolCallId"].as_str()
        };
        let shell = match call_id {
            Some(id) => self.tools.iter_mut().find(|t| t.call_id == id),
            None => self
                .tools
                .iter_mut()
                .rev()
                .find(|t| t.tool["type"] == "shell"),
        };
        let Some(shell) = shell.filter(|s| s.tool["type"] == "shell") else {
            return;
        };
        let chunk = if update["type"] == "shell-tool-call-delta" {
            update["content"].as_str().unwrap_or_default().to_owned()
        } else {
            let event = &update["event"];
            if event["case"] != "stdout" && event["case"] != "stderr" {
                String::new()
            } else {
                event["value"]["data"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned()
            }
        };
        if chunk.is_empty() {
            return;
        }
        shell.streamed_output.push_str(&chunk);
        if shell.streamed_output.len() > 2 * MAX_STREAMED_OUTPUT_CHARS {
            shell.streamed_output = output_tail(&shell.streamed_output);
        }
        push(
            out,
            |v| v,
            json!({
                "type": "command_output.delta", "threadId": shell.target.thread_id,
                "itemId": ids::turn_item_from_item(DRIVER, &shell.call_id), "chunk": chunk,
            }),
        );
    }

    /// `handleToolUpdate`.
    fn tool_update(
        &mut self,
        env: &mut dyn Env,
        plans: &mut PlanIds,
        update: &Value,
        out: &mut Vec<ProviderEvent>,
    ) {
        let completed = update["type"] == "tool-call-completed";
        let call_id = update["callId"].as_str().unwrap_or_default().to_owned();
        let tool = update["toolCall"].clone();
        let failed = completed && tools::failed(&tool);
        match tool["type"].as_str().unwrap_or_default() {
            "createPlan" => {
                let markdown = tool["args"]["plan"].as_str().unwrap_or_default().to_owned();
                self.plan(env, plans, &call_id, &markdown, completed, failed, out);
            }
            "updateTodos" => self.todos(env, plans, &call_id, &tool, completed, failed, out),
            "task" => {
                if update["type"] == "partial-tool-call" {
                    return;
                }
                self.subagent(env, &call_id, &tool, completed, None, out);
            }
            _ => {
                let started = !self.tools.iter().any(|t| t.call_id == call_id);
                if started {
                    let ordinal = self.ordinal(&call_id);
                    let active = ActiveTool {
                        call_id: call_id.clone(),
                        tool: tool.clone(),
                        target: self.parent_target(),
                        ordinal,
                        started_at: env.now(),
                        streamed_output: String::new(),
                    };
                    emit_tool(env, out, &active, false, None);
                    if self.tools.len() < MAX_TRACKED {
                        self.tools.push(active);
                    }
                }
                let Some(index) = self.tools.iter().position(|t| t.call_id == call_id) else {
                    return;
                };
                if let Some(active) = self.tools.get_mut(index) {
                    active.tool = tool;
                }
                if update["type"] != "tool-call-started"
                    && let Some(active) = self.tools.get(index)
                {
                    emit_tool(env, out, active, completed, None);
                }
                if completed {
                    self.tools.remove(index);
                }
            }
        }
    }

    fn plan_id(&self, env: &mut dyn Env, plans: &mut PlanIds, native: &str) -> String {
        if let Some(id) = plans.get(native) {
            return id.clone();
        }
        let id = ids::plan_id(
            &self.facts.thread_id,
            Some(&self.facts.run_id),
            DRIVER,
            &env.uuid(),
        );
        if plans.len() < MAX_TRACKED {
            plans.insert(native.to_owned(), id.clone());
        }
        id
    }

    /// `emitPlanArtifacts`.
    #[expect(clippy::too_many_arguments, reason = "T3's input fields")]
    fn plan(
        &mut self,
        env: &mut dyn Env,
        plans: &mut PlanIds,
        call_id: &str,
        markdown: &str,
        completed: bool,
        failed: bool,
        out: &mut Vec<ProviderEvent>,
    ) {
        let native = format!("plan:{call_id}");
        let now = env.now();
        let plan_id = self.plan_id(env, plans, &native);
        let ordinal = self.ordinal(&native);
        let node_id = ids::node_from_item(DRIVER, &native);
        let status = if failed {
            "failed"
        } else if completed {
            "completed"
        } else {
            "running"
        };
        let f = &self.facts;
        let reference = native_ref(call_id, "strong");
        node_event(
            out,
            json!({
                "id": node_id, "threadId": f.thread_id, "runId": f.run_id,
                "parentNodeId": f.root_node_id, "rootNodeId": f.root_node_id, "kind": "plan",
                "status": status, "countsForRun": false, "providerThreadId": f.provider_thread_id,
                "providerTurnId": f.provider_turn_id, "nativeItemRef": reference,
                "runtimeRequestId": null, "checkpointScopeId": null, "startedAt": f.started_at,
                "completedAt": if completed { json!(now) } else { Value::Null },
            }),
        );
        push(
            out,
            |plan| ProviderEvent::PlanUpdated { plan },
            json!({
                "id": plan_id, "threadId": f.thread_id, "runId": f.run_id, "nodeId": node_id,
                "kind": "proposed_plan", "status": if completed { "active" } else { "draft" },
                "markdown": markdown,
            }),
        );
        item_event(
            out,
            json!({
                "id": ids::turn_item_from_item(DRIVER, &native), "threadId": f.thread_id,
                "runId": f.run_id, "nodeId": node_id, "providerThreadId": f.provider_thread_id,
                "providerTurnId": f.provider_turn_id, "nativeItemRef": reference,
                "parentItemId": null, "ordinal": ordinal, "status": status, "title": null,
                "startedAt": f.started_at,
                "completedAt": if completed { json!(now) } else { Value::Null },
                "updatedAt": now, "type": "proposed_plan", "planId": plan_id,
                "markdown": markdown, "streaming": !completed,
            }),
        );
    }

    /// `emitTodoArtifacts`.
    #[expect(clippy::too_many_arguments, reason = "T3's input fields")]
    fn todos(
        &mut self,
        env: &mut dyn Env,
        plans: &mut PlanIds,
        call_id: &str,
        tool: &Value,
        completed: bool,
        failed: bool,
        out: &mut Vec<ProviderEvent>,
    ) {
        let native = format!("todos:{call_id}");
        let now = env.now();
        let plan_id = self.plan_id(env, plans, &native);
        let ordinal = self.ordinal(&native);
        let node_id = ids::node_from_item(DRIVER, &native);
        let status = if failed {
            "failed"
        } else if completed {
            "completed"
        } else {
            "running"
        };
        let steps = tools::todo_steps(tool);
        let f = &self.facts;
        let reference = native_ref(call_id, "strong");
        node_event(
            out,
            json!({
                "id": node_id, "threadId": f.thread_id, "runId": f.run_id,
                "parentNodeId": f.root_node_id, "rootNodeId": f.root_node_id, "kind": "todo_list",
                "status": status, "countsForRun": false, "providerThreadId": f.provider_thread_id,
                "providerTurnId": f.provider_turn_id, "nativeItemRef": reference,
                "runtimeRequestId": null, "checkpointScopeId": null, "startedAt": f.started_at,
                "completedAt": if completed { json!(now) } else { Value::Null },
            }),
        );
        push(
            out,
            |plan| ProviderEvent::PlanUpdated { plan },
            json!({
                "id": plan_id, "threadId": f.thread_id, "runId": f.run_id, "nodeId": node_id,
                "kind": "todo_list", "status": if completed { "active" } else { "draft" },
                "steps": steps,
            }),
        );
        item_event(
            out,
            json!({
                "id": ids::turn_item_from_item(DRIVER, &native), "threadId": f.thread_id,
                "runId": f.run_id, "nodeId": node_id, "providerThreadId": f.provider_thread_id,
                "providerTurnId": f.provider_turn_id, "nativeItemRef": reference,
                "parentItemId": null, "ordinal": ordinal, "status": status, "title": null,
                "startedAt": f.started_at,
                "completedAt": if completed { json!(now) } else { Value::Null },
                "updatedAt": now, "type": "todo_list", "planId": plan_id, "steps": steps,
            }),
        );
    }

    /// `emitSubagent`.
    fn subagent(
        &mut self,
        env: &mut dyn Env,
        call_id: &str,
        tool: &Value,
        completed: bool,
        forced_status: Option<&str>,
        out: &mut Vec<ProviderEvent>,
    ) {
        let args = &tool["args"];
        let result = (tool["result"]["status"] == "success").then(|| &tool["result"]["value"]);
        let existing_index = self.subagents.iter().position(|s| s.call_id == call_id);
        if let Some(index) = existing_index
            && let Some(existing) = self.subagents.get(index)
            && !is_active(&existing.task["status"])
            && !completed
        {
            return;
        }
        let now = env.now();
        let status = forced_status.map(str::to_owned).unwrap_or_else(|| {
            if completed {
                if tools::failed(tool) {
                    "failed"
                } else {
                    "completed"
                }
                .to_owned()
            } else {
                "running".to_owned()
            }
        });
        let steps: Vec<Value> = result
            .and_then(|r| r["conversationSteps"].as_array().cloned())
            .unwrap_or_default();
        let mut parts = assistant_texts(&steps);
        if let Some(suffix) = result.and_then(|r| r["resultSuffix"].as_str()) {
            parts.push(suffix.to_owned());
        }
        parts.retain(|p| !p.trim().is_empty());
        let result_text = parts.join("\n");
        let native = call_id.to_owned();
        let existing = existing_index.and_then(|i| self.subagents.get(i)).cloned();
        let node_id = existing.as_ref().map_or_else(
            || ids::node_from_item(DRIVER, &native),
            |e| e.task["id"].as_str().unwrap_or_default().to_owned(),
        );
        let child_root = existing.as_ref().map_or_else(
            || ids::node_from_item(DRIVER, &format!("{native}:child-root")),
            |e| e.child_root_node_id.clone(),
        );
        let child_thread = existing.as_ref().map_or_else(
            || subagent_thread_id(&format!("{}:task:{call_id}", self.facts.native_run_id)),
            |e| e.child_thread_id.clone(),
        );
        let reference = native_ref(call_id, "strong");
        let mut task = existing.as_ref().map_or_else(
            || {
                json!({
                    "id": node_id, "threadId": self.facts.thread_id, "runId": self.facts.run_id,
                    "parentNodeId": self.facts.root_node_id, "origin": "provider_native",
                    "createdBy": "agent", "driver": DRIVER,
                    "providerInstanceId": self.facts.instance_id, "providerThreadId": null,
                    "childThreadId": child_thread, "nativeTaskRef": reference,
                    "prompt": args["prompt"], "title": args["description"], "result": null,
                    "startedAt": now,
                })
            },
            |e| e.task.clone(),
        );
        let model = args["model"]
            .as_str()
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .map(|m| json!(m))
            .or_else(|| {
                existing
                    .as_ref()
                    .map(|e| e.task["model"].clone())
                    .filter(|m| !m.is_null())
            })
            .unwrap_or(Value::Null);
        task["model"] = model;
        task["nativeTaskRef"] = reference.clone();
        task["status"] = json!(status);
        if !result_text.is_empty() {
            task["result"] = json!(result_text);
        } else if task.get("result").is_none() {
            task["result"] = Value::Null;
        }
        task["completedAt"] = if completed {
            existing
                .as_ref()
                .map(|e| e.task["completedAt"].clone())
                .filter(|c| !c.is_null())
                .unwrap_or_else(|| json!(now))
        } else {
            Value::Null
        };
        task["updatedAt"] = json!(now);
        let turn_item_ordinal = match &existing {
            Some(e) => e.turn_item_ordinal,
            None => self.ordinal(&native),
        };
        let mut sub = existing.unwrap_or_else(|| ActiveSubagent {
            task: Value::Null,
            tool: Value::Null,
            call_id: call_id.to_owned(),
            child_thread_id: child_thread.clone(),
            child_root_node_id: child_root.clone(),
            turn_item_id: ids::turn_item_from_item(DRIVER, &native),
            turn_item_ordinal,
            next_child_ordinal: 100,
            result_projected: false,
            live_tool_call_ids: Vec::new(),
            streamed_assistant_text: String::new(),
            tools: Vec::new(),
            assistant: TextStream::default(),
            reasoning: TextStream::default(),
        });
        sub.task = task.clone();
        sub.tool = tool.clone();
        match existing_index {
            Some(index) => {
                if let Some(slot) = self.subagents.get_mut(index) {
                    *slot = sub.clone();
                }
            }
            None => {
                if self.subagents.len() < MAX_TRACKED {
                    self.subagents.push(sub.clone());
                }
                let title = child_title(
                    self.facts.app_thread["title"].as_str().unwrap_or_default(),
                    args["description"].as_str(),
                    args["prompt"].as_str().unwrap_or_default(),
                    self.subagents.len(),
                );
                push(
                    out,
                    |app_thread| ProviderEvent::AppThreadCreated {
                        app_thread,
                        create_only: None,
                    },
                    child_app_thread(
                        &self.facts.app_thread,
                        &child_thread,
                        &node_id,
                        &self.facts.instance_id,
                        self.facts.model_selection.clone(),
                        title,
                        &now,
                    ),
                );
                let prompt_native = format!("{native}:prompt");
                child_message(
                    out,
                    &child_thread,
                    &child_root,
                    &prompt_native,
                    "user",
                    args["prompt"].as_str().unwrap_or_default(),
                    100,
                    Some(&self.facts.thread_id),
                    &now,
                );
            }
        }
        let f = &self.facts;
        node_event(
            out,
            json!({
                "id": node_id, "threadId": f.thread_id, "runId": f.run_id,
                "parentNodeId": f.root_node_id, "rootNodeId": f.root_node_id, "kind": "subagent",
                "status": status, "countsForRun": false, "providerThreadId": f.provider_thread_id,
                "providerTurnId": f.provider_turn_id, "nativeItemRef": reference,
                "runtimeRequestId": null, "checkpointScopeId": null,
                "startedAt": task["startedAt"], "completedAt": task["completedAt"],
            }),
        );
        node_event(
            out,
            json!({
                "id": child_root, "threadId": child_thread, "runId": null, "parentNodeId": null,
                "rootNodeId": child_root, "kind": "root_turn", "status": status,
                "countsForRun": false, "providerThreadId": null, "providerTurnId": null,
                "nativeItemRef": reference, "runtimeRequestId": null, "checkpointScopeId": null,
                "startedAt": task["startedAt"], "completedAt": task["completedAt"],
            }),
        );
        push(
            out,
            |subagent| ProviderEvent::SubagentUpdated { subagent },
            task.clone(),
        );
        item_event(
            out,
            json!({
                "id": sub.turn_item_id, "threadId": f.thread_id, "runId": f.run_id,
                "nodeId": node_id, "providerThreadId": f.provider_thread_id,
                "providerTurnId": f.provider_turn_id, "nativeItemRef": reference,
                "parentItemId": null, "ordinal": sub.turn_item_ordinal, "status": status,
                "title": task["title"], "startedAt": task["startedAt"],
                "completedAt": task["completedAt"], "updatedAt": now, "type": "subagent",
                "subagentId": task["id"], "origin": task["origin"], "driver": task["driver"],
                "providerInstanceId": task["providerInstanceId"], "childThreadId": child_thread,
                "prompt": task["prompt"], "result": task["result"],
            }),
        );
        if completed && !sub.result_projected {
            self.project_subagent_result(env, call_id, &status, &steps, &parts, &now, out);
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the parts of one subagent result"
    )]
    fn project_subagent_result(
        &mut self,
        env: &mut dyn Env,
        call_id: &str,
        status: &str,
        steps: &[Value],
        parts: &[String],
        now: &str,
        out: &mut Vec<ProviderEvent>,
    ) {
        let Some(sub) = self.subagents.iter_mut().find(|s| s.call_id == call_id) else {
            return;
        };
        let child = child_target(sub);
        if let Some(segment) = sub.reasoning.current.take() {
            emit_text(env, out, &child, &segment, true, false);
        }
        if let Some(segment) = sub.assistant.current.take() {
            emit_text(env, out, &child, &segment, true, true);
        }
        // A tool with neither a live completion nor a saved step has an unknown outcome.
        let unfinished = if matches!(status, "interrupted" | "failed" | "cancelled") {
            status
        } else {
            "interrupted"
        };
        let saved = tools::from_conversation_steps(steps);
        for tool in std::mem::take(&mut sub.tools) {
            let found = saved
                .iter()
                .find(|(id, _)| format!("{call_id}:child-tool:{id}") == tool.call_id);
            let mut tool = tool;
            if let Some((_, saved_tool)) = found {
                tool.tool = saved_tool.clone();
            }
            emit_tool(
                env,
                out,
                &tool,
                true,
                if found.is_none() {
                    Some(unfinished)
                } else {
                    None
                },
            );
        }
        for (index, (nested_id, nested)) in saved.iter().enumerate() {
            if sub.live_tool_call_ids.iter().any(|id| id == nested_id) {
                continue;
            }
            let id_part = if nested_id.is_empty() {
                (index + 1).to_string()
            } else {
                nested_id.clone()
            };
            sub.next_child_ordinal += 1;
            let active = ActiveTool {
                call_id: format!("{call_id}:child-tool:{id_part}"),
                tool: nested.clone(),
                target: child.clone(),
                ordinal: sub.next_child_ordinal,
                started_at: sub.task["startedAt"].as_str().unwrap_or(now).to_owned(),
                streamed_output: String::new(),
            };
            emit_tool(env, out, &active, true, None);
        }
        let unstreamed: Vec<&str> = parts
            .iter()
            .filter(|part| !sub.streamed_assistant_text.contains(part.trim()))
            .map(String::as_str)
            .collect();
        let unstreamed = unstreamed.join("\n");
        if !unstreamed.is_empty() {
            sub.next_child_ordinal += 1;
            child_message(
                out,
                &sub.child_thread_id,
                &sub.child_root_node_id,
                &format!("{call_id}:result"),
                "assistant",
                &unstreamed,
                sub.next_child_ordinal,
                None,
                now,
            );
        }
        sub.result_projected = true;
    }

    /// `handleTaskUpdate`: a subagent's own stream.
    fn task_update(&mut self, env: &mut dyn Env, update: &Value, out: &mut Vec<ProviderEvent>) {
        let call_id = update["callId"].as_str().unwrap_or_default();
        let Some(sub) = self.subagents.iter_mut().find(|s| s.call_id == call_id) else {
            return;
        };
        if !is_active(&sub.task["status"]) {
            return;
        }
        let child = child_target(sub);
        let task = &update["taskUpdate"];
        match task["type"].as_str().unwrap_or_default() {
            "text-delta" => {
                let text = task["text"].as_str().unwrap_or_default();
                sub.streamed_assistant_text.push_str(text);
                if let Some(segment) = sub.reasoning.current.take() {
                    emit_text(env, out, &child, &segment, true, false);
                }
                append_child_text(env, sub, true, text);
                if let Some(segment) = &sub.assistant.current {
                    emit_text(env, out, &child, segment, false, true);
                }
            }
            "thinking-delta" => {
                let text = task["text"].as_str().unwrap_or_default();
                if let Some(segment) = sub.assistant.current.take() {
                    emit_text(env, out, &child, &segment, true, true);
                }
                append_child_text(env, sub, false, text);
                if let Some(segment) = &sub.reasoning.current {
                    emit_text(env, out, &child, segment, false, false);
                }
            }
            "thinking-completed" => {
                if let Some(segment) = sub.reasoning.current.take() {
                    emit_text(env, out, &child, &segment, true, false);
                }
            }
            "step-completed" => {
                if let Some(segment) = sub.assistant.current.take() {
                    emit_text(env, out, &child, &segment, true, true);
                }
                if let Some(segment) = sub.reasoning.current.take() {
                    emit_text(env, out, &child, &segment, true, false);
                }
            }
            kind @ ("tool-call-started" | "partial-tool-call" | "tool-call-completed") => {
                let nested = task["callId"].as_str().unwrap_or_default().to_owned();
                if !sub.live_tool_call_ids.contains(&nested)
                    && sub.live_tool_call_ids.len() < MAX_TRACKED
                {
                    sub.live_tool_call_ids.push(nested.clone());
                }
                if let Some(segment) = sub.assistant.current.take() {
                    emit_text(env, out, &child, &segment, true, true);
                }
                if let Some(segment) = sub.reasoning.current.take() {
                    emit_text(env, out, &child, &segment, true, false);
                }
                let nested_id = format!("{}:child-tool:{nested}", sub.call_id);
                let completed = kind == "tool-call-completed";
                if !sub.tools.iter().any(|t| t.call_id == nested_id) {
                    sub.next_child_ordinal += 1;
                    let active = ActiveTool {
                        call_id: nested_id.clone(),
                        tool: task["toolCall"].clone(),
                        target: child.clone(),
                        ordinal: sub.next_child_ordinal,
                        started_at: env.now(),
                        streamed_output: String::new(),
                    };
                    emit_tool(env, out, &active, false, None);
                    if sub.tools.len() < MAX_TRACKED {
                        sub.tools.push(active);
                    }
                }
                if let Some(index) = sub.tools.iter().position(|t| t.call_id == nested_id) {
                    if let Some(active) = sub.tools.get_mut(index) {
                        active.tool = task["toolCall"].clone();
                    }
                    if kind != "tool-call-started"
                        && let Some(active) = sub.tools.get(index)
                    {
                        emit_tool(env, out, active, completed, None);
                    }
                    if completed {
                        sub.tools.remove(index);
                    }
                }
            }
            _ => {}
        }
    }

    /// Text from a run's result when the run streamed none (`startTurn`'s wait handler).
    pub(crate) fn result_text(&mut self, env: &mut dyn Env, text: &str) {
        self.assistant_reply.push(text);
        self.append_text(env, true, text);
    }

    pub(crate) fn streamed_no_text(&self) -> bool {
        self.assistant.next_segment == 0
    }

    /// The transport dump the turn's last assistant message was, if it was one.
    pub(crate) fn transport_failure(&self) -> Option<String> {
        self.assistant_reply.failure()
    }

    /// `isResumeFailureAfterTurnEnded`.
    pub(crate) fn resume_failure_after_turn_ended(&self, result: &Value) -> bool {
        self.turn_ended
            && result["status"] == "error"
            && result["error"]["message"]
                .as_str()
                .is_some_and(|m| POST_TURN_RETRY_ERRORS.contains(&m))
    }

    /// `terminalStatus`.
    pub(crate) fn terminal_status(&self, result: &Value) -> TurnStatus {
        if self.interrupted {
            return TurnStatus::Interrupted;
        }
        match result["status"].as_str() {
            Some("finished") => TurnStatus::Completed,
            Some("cancelled") => TurnStatus::Cancelled,
            _ if self.resume_failure_after_turn_ended(result) => TurnStatus::Completed,
            _ => TurnStatus::Failed,
        }
    }

    /// `providerTurnPayload`.
    pub(crate) fn provider_turn(
        &self,
        status: &str,
        completed_at: Option<&str>,
        token_usage: Option<Value>,
        prompt_dropped: bool,
    ) -> Value {
        let f = &self.facts;
        let mut turn = json!({
            "id": f.provider_turn_id, "providerThreadId": f.provider_thread_id,
            "nodeId": f.root_node_id, "runAttemptId": f.attempt_id,
            "nativeTurnRef": native_ref(&f.native_run_id, "strong"),
            "ordinal": f.provider_turn_ordinal, "status": status, "startedAt": f.started_at,
            "completedAt": completed_at,
        });
        if let Some(usage) = token_usage {
            turn["tokenUsage"] = usage;
        }
        if prompt_dropped {
            turn["promptDropped"] = json!(true);
        }
        if completed_at.is_some()
            && let Some(usage) = self.usage
        {
            let mut totals = json!({
                "usageScope": "main_agent",
                "usageStatus": if status == "completed" { "complete" } else { "partial" },
                // Cursor's inputTokens already include cache reads and writes.
                "inputTokens": usage.input, "cachedInputTokens": usage.cache_read,
                "cacheCreationTokens": usage.cache_write, "outputTokens": usage.output,
                "hasSubagents": self.has_subagents(),
            });
            if let Some(reasoning) = usage.reasoning {
                totals["reasoningTokens"] = json!(reasoning);
            }
            turn["turnTokenUsage"] = totals;
        }
        turn
    }

    /// `finalizeTurn` up to the provider turn: unfinished tools and subagents, open text.
    pub(crate) fn close_open_work(
        &mut self,
        env: &mut dyn Env,
        status: TurnStatus,
    ) -> Vec<ProviderEvent> {
        let mut out = Vec::new();
        let status_text = status_name(status);
        // No completion event means the tool outcome is unknown.
        let unfinished = if status == TurnStatus::Completed {
            "interrupted"
        } else {
            status_text
        };
        for tool in std::mem::take(&mut self.tools) {
            emit_tool(env, &mut out, &tool, true, Some(unfinished));
        }
        let open: Vec<(String, Value)> = self
            .subagents
            .iter()
            .filter(|s| is_active(&s.task["status"]))
            .map(|s| (s.call_id.clone(), s.tool.clone()))
            .collect();
        let sub_status = if status == TurnStatus::Completed {
            "idle"
        } else {
            status_text
        };
        for (call_id, tool) in open {
            self.subagent(env, &call_id, &tool, true, Some(sub_status), &mut out);
        }
        self.complete_reasoning(env, &mut out);
        self.complete_assistant(env, &mut out);
        out
    }

    /// The terminal event (`turn.terminal`).
    pub(crate) fn terminal(
        &self,
        status: TurnStatus,
        failure: Option<Value>,
        closing: bool,
    ) -> Option<ProviderEvent> {
        let failure = match (status, failure) {
            (TurnStatus::Failed, Some(f)) => Some(from_json(f).ok()?),
            (TurnStatus::Failed, None) => {
                Some(from_json(provider_failure(None, "provider_error")).ok()?)
            }
            _ => None,
        };
        Some(ProviderEvent::TurnTerminal(TurnTerminal {
            provider_thread_id: self.facts.provider_thread_id.clone().into(),
            provider_turn_id: self.facts.provider_turn_id.clone().into(),
            run_ordinal: self.facts.run_ordinal,
            status,
            failure,
            retry: None,
            thread_disposition: ThreadDisposition::Reusable,
            child_turns_continue: false,
            cause: if closing {
                TerminalCause::SessionClosed
            } else {
                TerminalCause::Provider
            },
            reason: None,
        }))
    }
}

pub(crate) fn status_name(status: TurnStatus) -> &'static str {
    match status {
        TurnStatus::Completed => "completed",
        TurnStatus::Interrupted => "interrupted",
        TurnStatus::Cancelled => "cancelled",
        TurnStatus::Failed => "failed",
    }
}

/// `makeProviderFailure({ message, class })`.
pub(crate) fn provider_failure(message: Option<&str>, class: &str) -> Value {
    use conn_provider_support::redact::bounded;
    let mut message = bounded(message.unwrap_or(""), 4_096);
    if message.is_empty() {
        message = "Provider turn failed.".into();
    }
    json!({"class": class, "message": message, "code": null, "retryable": null})
}

fn child_target(sub: &ActiveSubagent) -> Target {
    Target {
        thread_id: sub.child_thread_id.clone(),
        run_id: None,
        root_node_id: sub.child_root_node_id.clone(),
        parent_node_id: sub.child_root_node_id.clone(),
        provider_thread_id: None,
        provider_turn_id: None,
    }
}

/// `appendSubagentText`.
fn append_child_text(env: &mut dyn Env, sub: &mut ActiveSubagent, assistant: bool, text: &str) {
    let kind = if assistant { "assistant" } else { "reasoning" };
    let needs = if assistant {
        sub.assistant.current.is_none()
    } else {
        sub.reasoning.current.is_none()
    };
    if needs {
        sub.next_child_ordinal += 1;
        let ordinal = sub.next_child_ordinal;
        let call_id = sub.call_id.clone();
        let stream = if assistant {
            &mut sub.assistant
        } else {
            &mut sub.reasoning
        };
        stream.next_segment += 1;
        stream.current = Some(Segment {
            native_item_id: format!("{call_id}:{kind}:{}", stream.next_segment),
            started_at: env.now(),
            ordinal,
            text: String::new(),
        });
    }
    let stream = if assistant {
        &mut sub.assistant
    } else {
        &mut sub.reasoning
    };
    if let Some(current) = stream.current.as_mut() {
        current.text.push_str(text);
    }
}

/// `emitAssistant` / `emitReasoning`.
fn emit_text(
    env: &mut dyn Env,
    out: &mut Vec<ProviderEvent>,
    target: &Target,
    segment: &Segment,
    completed: bool,
    assistant: bool,
) {
    if segment.text.is_empty() {
        return;
    }
    let now = env.now();
    let native = &segment.native_item_id;
    let node_id = ids::node_from_item(DRIVER, native);
    let turn_item_id = ids::turn_item_from_item(DRIVER, native);
    let reference = native_ref(native, "weak");
    let status = if completed { "completed" } else { "running" };
    let completed_at = if completed { json!(now) } else { Value::Null };
    node_event(
        out,
        json!({
            "id": node_id, "threadId": target.thread_id, "runId": target.run_id,
            "parentNodeId": target.parent_node_id, "rootNodeId": target.root_node_id,
            "kind": if assistant { "assistant_message" } else { "reasoning" },
            "status": status, "countsForRun": false,
            "providerThreadId": target.provider_thread_id,
            "providerTurnId": target.provider_turn_id, "nativeItemRef": reference,
            "runtimeRequestId": null, "checkpointScopeId": null,
            "startedAt": segment.started_at, "completedAt": completed_at,
        }),
    );
    let mut item = json!({
        "id": turn_item_id, "threadId": target.thread_id, "runId": target.run_id,
        "nodeId": node_id, "providerThreadId": target.provider_thread_id,
        "providerTurnId": target.provider_turn_id, "nativeItemRef": reference,
        "parentItemId": null, "ordinal": segment.ordinal, "status": status, "title": null,
        "startedAt": segment.started_at, "completedAt": completed_at, "updatedAt": now,
        "text": segment.text, "streaming": !completed,
    });
    if assistant {
        let message_id = ids::message_from_item(DRIVER, native);
        push(
            out,
            |message| ProviderEvent::MessageUpdated { message },
            json!({
                "createdBy": "agent", "creationSource": "provider", "id": message_id,
                "threadId": target.thread_id, "runId": target.run_id, "nodeId": node_id,
                "role": "assistant", "text": segment.text, "attachments": [],
                "streaming": !completed, "createdAt": segment.started_at, "updatedAt": now,
            }),
        );
        item["type"] = json!("assistant_message");
        item["messageId"] = json!(message_id);
    } else {
        item["type"] = json!("reasoning");
    }
    item_event(out, item);
}

/// `emitToolArtifacts`.
fn emit_tool(
    env: &mut dyn Env,
    out: &mut Vec<ProviderEvent>,
    active: &ActiveTool,
    completed: bool,
    unfinished: Option<&str>,
) {
    let now = env.now();
    let tool = &active.tool;
    let failed = completed && tools::failed(tool);
    let status = if !completed {
        "running"
    } else {
        unfinished.unwrap_or(if failed { "failed" } else { "completed" })
    };
    let node_id = ids::node_from_item(DRIVER, &active.call_id);
    let reference = native_ref(&active.call_id, "strong");
    let completed_at = if completed { json!(now) } else { Value::Null };
    let t = &active.target;
    node_event(
        out,
        json!({
            "id": node_id, "threadId": t.thread_id, "runId": t.run_id,
            "parentNodeId": t.parent_node_id, "rootNodeId": t.root_node_id,
            "kind": "tool_call", "status": status, "countsForRun": false,
            "providerThreadId": t.provider_thread_id, "providerTurnId": t.provider_turn_id,
            "nativeItemRef": reference, "runtimeRequestId": null, "checkpointScopeId": null,
            "startedAt": active.started_at, "completedAt": completed_at,
        }),
    );
    let mut item = Map::new();
    for (key, value) in [
        (
            "id",
            json!(ids::turn_item_from_item(DRIVER, &active.call_id)),
        ),
        ("threadId", json!(t.thread_id)),
        ("runId", json!(t.run_id)),
        ("nodeId", json!(node_id)),
        ("providerThreadId", json!(t.provider_thread_id)),
        ("providerTurnId", json!(t.provider_turn_id)),
        ("nativeItemRef", reference),
        ("parentItemId", Value::Null),
        ("ordinal", json!(active.ordinal)),
        ("status", json!(status)),
        ("title", Value::Null),
        ("startedAt", json!(active.started_at)),
        ("completedAt", completed_at),
        ("updatedAt", json!(now)),
    ] {
        item.insert(key.into(), value);
    }
    let fallback = output_tail(&active.streamed_output);
    for (key, value) in tools::view(tool, &fallback) {
        item.insert(key.into(), value);
    }
    item_event(out, Value::Object(item));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_adds_like_t3() {
        let a = Usage {
            input: 1,
            output: 2,
            cache_read: 3,
            cache_write: 4,
            reasoning: None,
        };
        let b = Usage {
            input: 1,
            output: 1,
            cache_read: 1,
            cache_write: 1,
            reasoning: Some(5),
        };
        assert_eq!(
            Usage::add(Some(a), b),
            Usage {
                input: 2,
                output: 3,
                cache_read: 4,
                cache_write: 5,
                reasoning: Some(5)
            }
        );
        assert_eq!(Usage::add(None, a), a);
    }

    #[test]
    fn subagent_thread_ids_hash_the_legacy_id() {
        let id = subagent_thread_id("run-1:task:call-1");
        assert!(id.starts_with("thread:subagent:"));
        assert_eq!(id.len(), "thread:subagent:".len() + 16);
    }

    #[test]
    fn long_titles_are_cut() {
        assert_eq!(child_title("P", None, "  ", 2), "P subagent 2");
        let long = "x".repeat(80);
        assert_eq!(child_title("P", Some(&long), "", 1).chars().count(), 72);
    }
}
