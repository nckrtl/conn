//! [`AcpSession`]: one engine session = one agent process and one ACP session, as T3 runs one
//! `AcpSessionRuntime` per adapter session.
//!
//! All mapper changes and the deliveries they cause happen under one async mutex, so events
//! reach the engine in the order the agent produced them and a slow engine slows the reader
//! (bounded channels end to end). The mutex is never held across a request to the agent.

use std::sync::{Arc, Weak};
use std::time::Duration;

use conn_contract::{ProviderSessionId, ProviderThread, from_json, to_json};
use conn_provider::{
    BoxFuture, Closed, EnsureThreadInput, InterruptInput, McpServer, ProviderError, ProviderEvent,
    ProviderResult, ResumeThreadInput, RuntimeRequestResponse, Session, TurnInput,
};
use conn_provider_support::ids::{Env, SystemEnv};
use conn_provider_support::process::{ProcEvent, StdinWriter};
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc, oneshot};

use crate::connection::{CallError, Connection, Incoming};
use crate::flavor::{Completion, Flavor, ModelSwitch, StopStyle};
use crate::mapper::{self, Disposition, Mapper, Out, PromptOutcome};
use crate::ordered::{J, obj};
use crate::policy;
use crate::prompt::{self, InstructionState};
use crate::protocol::{RequestId, RpcError};

pub(crate) const EVENT_CAPACITY: usize = 256;
/// `ACP_TEXT_FLUSH_INTERVAL`.
pub(crate) const FLUSH_INTERVAL: Duration = Duration::from_millis(50);
/// `ACP_SUBAGENT_TEXT_FLUSH_INTERVAL`: the server's paragraph throttle cadence.
const SUBAGENT_FLUSH_INTERVAL: Duration = Duration::from_millis(400);
/// `ACP_DEFERRED_FINALIZE_DEBOUNCE`.
pub(crate) const FINALIZE_DEBOUNCE: Duration = Duration::from_secs(3);
/// `ACP_STOP_CONFIRM_TIMEOUT_MS`.
const STOP_CONFIRM_TIMEOUT: Duration = Duration::from_secs(10);
/// Cap how long `StopStyle::KillProcessGroup` waits for permission-cancel replies to flush to
/// child stdin before proceeding to `StopKind::Terminate` so a wedged stdin pipe cannot hang Stop.
const KILL_REPLY_FLUSH_TIMEOUT: Duration = Duration::from_millis(250);
/// How often an early Antigravity steer rechecks the turn while it waits for peer admission
/// evidence. State changes wake it sooner; this only bounds a missed wake.
const INITIAL_PROMPT_RECHECK: Duration = Duration::from_secs(1);
/// Bound uncertain steer delivery independently of prompt progress and deferred settlement.
/// An agent shutting down can answer its prompt `cancelled` just before its process exits.
const ACP_UNREQUESTED_CANCEL_EXIT_GRACE: Duration = Duration::from_secs(3);

/// Match the prompt inactivity limit; expiry kills the runtime before fallback can deliver.
const STEER_ACK_TIMEOUT: Duration = Duration::from_secs(15 * 60);
/// How long a steer that agy keeps answering "Agent is already processing" is retried before
/// it falls back to the queue (`steer.declined`).
const STEER_BUSY_RETRY_LIMIT: Duration = Duration::from_secs(2 * 60);
/// Pause between busy retries of a steer `session/prompt`.
const STEER_BUSY_RETRY_INTERVAL: Duration = Duration::from_millis(250);
/// Short pre-terminal grace wait when a steer resolves before an earlier superseded prompt reply
/// arrives, so late usage can be merged before emitting `turn.terminal` (never after).
const SUPERSEDED_USAGE_WAIT: Duration = Duration::from_secs(2);
/// Cap on buffered `user_message_chunk` bytes while matching a split or multi-block echo.
const MAX_ECHO_BUFFER_BYTES: usize = 256 * 1024;
/// Separators an ACP agent may use when concatenating multi-block text prompts in echoes.
const ECHO_SEPARATORS: [&str; 3] = ["", "\n", "\n\n"];

/// The cap on the first prompt's wait for the profile's MCP servers (T3: 10 seconds).
const PROFILE_MCP_WAIT: Duration = Duration::from_secs(10);
/// How often that wait asks agy (T3: `Schedule.spaced("250 millis")`).
const PROFILE_MCP_POLL: Duration = Duration::from_millis(250);

/// A started agent: its stdin, its stdout events, and what stops it.
pub(crate) struct Spawned {
    pub writer: StdinWriter,
    pub events: mpsc::Receiver<ProcEvent>,
    /// Antigravity: the `--log-file` of this agy process, when the profile listed enabled MCP
    /// servers at the spawn (T3's `profileMcpLogFile`).
    pub profile_mcp_log: Option<std::path::PathBuf>,
    /// Ends the agent. `Kill` at session close, `Terminate` for Stop's hard restart.
    pub stop: Box<dyn FnOnce(StopKind) -> BoxFuture<'static, ()> + Send>,
}

impl Spawned {
    /// Stops an agent that has no reader: its input and output go first, so a full event
    /// channel cannot hold up the exit report the stop waits for.
    fn stop_unread(self, kind: StopKind) -> BoxFuture<'static, ()> {
        let Self {
            writer,
            events,
            stop,
            ..
        } = self;
        drop((writer, events));
        stop(kind)
    }
}

/// How a runtime ends (T3 `AcpSessionRuntime`, owned detached process group).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StopKind {
    /// The scope finalizer: SIGKILL to the process group, no end of input first.
    Kill,
    /// `terminateProcessGroup`: SIGTERM to the group, 1 s grace, then SIGKILL.
    Terminate,
    /// The agent exited and was reaped: only its files go. Its PID and group are no longer
    /// ours to signal.
    Exited,
}

/// What [`AcpSession::open_with`] adds to a plain open.
#[derive(Default)]
pub(crate) struct OpenControl {
    /// Ends the open early; the agent is stopped before `open_with` returns.
    pub abort: Option<BoxFuture<'static, ()>>,
    /// Told when the agent has answered `initialize`, and when the session is open.
    pub on_step: Option<Box<dyn Fn(conn_provider::CheckStep) + Send + Sync>>,
    /// Kept up to date with what became of `session/new`, also when the open fails.
    pub session_new: Option<Arc<std::sync::Mutex<SessionNew>>>,
}

/// What became of an open's `session/new`: whether the agent may have stored a session, and
/// its id once the agent named it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum SessionNew {
    #[default]
    NotSent,
    /// Sent; no reply named the session.
    Sent,
    Created(String),
}

/// Starts the agent for this session (the real process, or a replay agent in tests). It may
/// block (folders, `fork`/`exec`): the session runs it on a blocking thread.
pub(crate) type Spawner = Arc<dyn Fn() -> Result<Spawned, SpawnError> + Send + Sync>;

/// Why a [`Spawner`] started no agent.
#[derive(Debug)]
pub(crate) enum SpawnError {
    /// A step the server owns before the spawn failed: T3's `ProviderSetupError`, whose text
    /// the user sees.
    Setup(&'static str),
    /// The process did not start (T3's spawn error, shown as a fixed text).
    Io(std::io::Error),
}

impl From<std::io::Error> for SpawnError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

pub(crate) struct Config {
    /// `None` holds streamed text until the segment closes, as T3's paused test clock does.
    pub flush_interval: Option<Duration>,
    /// `ACP_DEFERRED_FINALIZE_DEBOUNCE` (3 s); the replay shortens it, as T3's test clock
    /// skips it.
    pub finalize_debounce: Duration,
    #[cfg(feature = "fixture-replay")]
    pub deferred_finalize_gate: Option<crate::DeferredFinalizeGate>,
    pub flavor: &'static Flavor,
    pub instance_id: String,
    pub provider_session_id: String,
    pub cwd: String,
    pub runtime_mode: String,
    /// The session's runtime policy as JSON, until a turn brings its own.
    pub policy: Value,
    pub model: String,
    /// The selection's `reasoningEffort` option.
    pub effort: Option<String>,
    pub mcp_servers: Vec<McpServer>,
    pub client_version: String,
    /// This server's executable: the stdio MCP bridge runs as `<it> acp-mcp-bridge`.
    pub self_command: String,
    /// Where attachments are saved (`resolveAttachmentPath`); `None`: paths unavailable.
    pub attachments_dir: Option<std::path::PathBuf>,
    /// `authMethodId`, sent eagerly when the flavor says so.
    pub auth_method: Option<String>,
    /// The catalog's default model, used when the selection asks for the default
    /// (`applyAntigravityAcpModelSelection`'s `defaultModel`).
    pub default_model: Option<String>,
    pub profile: Option<std::path::PathBuf>,
    /// Antigravity's app-data folder for this session (its slot, `antigravity_slot`): the
    /// native conversations and brains the work readers read. A resume first copies a
    /// conversation still in the legacy shared folder of `profile` into it.
    pub app_data: Option<std::path::PathBuf>,
    pub skill_cli: Option<(String, Vec<(String, String)>)>,
    /// Told about the session's config options and commands as the agent reports them.
    pub observer: Option<Observer>,
    /// What `/mcp` kept of each Conn MCP call, for results the agent drops.
    pub tool_results: Option<conn_provider::McpToolResults>,
}

/// What the agent reported about the session's catalog (T3's `ConfigOptionsUpdated` and
/// `AvailableCommandsUpdated` events).
#[derive(Debug)]
pub(crate) enum CatalogUpdate<'a> {
    ConfigOptions(&'a Value),
    AvailableCommands(&'a Value),
}

/// Receives [`CatalogUpdate`]s, in the order the agent sent them.
pub(crate) type Observer = Arc<dyn Fn(CatalogUpdate<'_>) + Send + Sync>;

fn notify_observer(observer: &Observer, update: &HeldUpdate) {
    observer(match update {
        HeldUpdate::ConfigOptions(options) => CatalogUpdate::ConfigOptions(options),
        HeldUpdate::AvailableCommands(commands) => CatalogUpdate::AvailableCommands(commands),
    });
}

struct Runtime {
    connection: Connection,
    stopper: Arc<Stopper>,
    generation: u64,
}

type StopFn = Box<dyn FnOnce(StopKind) -> BoxFuture<'static, ()> + Send>;

/// Ends one agent and removes its files, once, whoever comes first: an explicit stop, or the
/// drive task when the agent exited on its own. A later caller waits until the first is done,
/// as T3's scope finalizer runs once whatever ended the scope.
struct Stopper {
    stop: std::sync::Mutex<Option<StopFn>>,
    done: tokio::sync::OnceCell<()>,
}

impl Stopper {
    fn new(stop: StopFn) -> Arc<Self> {
        Arc::new(Self {
            stop: std::sync::Mutex::new(Some(stop)),
            done: tokio::sync::OnceCell::new(),
        })
    }

    async fn stop(&self, kind: StopKind) {
        self.done
            .get_or_init(|| async {
                let stop = self
                    .stop
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take();
                if let Some(stop) = stop {
                    stop(kind).await;
                }
            })
            .await;
    }
}

struct State<E: Env> {
    mapper: Mapper<E>,
    events: Option<mpsc::Sender<ProviderEvent>>,
    /// FIFO queue of emitted provider events drained by [`Inner::drain_events`] without holding
    /// `state` across `events.send().await`.
    pending_events: std::collections::VecDeque<ProviderEvent>,
    runtime: Option<Runtime>,
    /// The latest agent's [`Stopper`]; it stays after the drive task took `runtime`.
    stopper: Option<Arc<Stopper>>,
    generation: u64,
    /// The ACP session id (`activeSessionId`).
    session_id: Option<String>,
    initialize: Value,
    setup: Value,
    /// Grok's `t3-xai-prompt-N` counter, per runtime.
    prompt_seq: u64,
    /// The request id of the running `session/prompt`.
    prompt_request: Option<i64>,
    /// A reply owns settlement across unlocked native-state reads; steers wait for it.
    prompt_settling: Option<Arc<tokio::sync::Notify>>,
    /// Antigravity can ask us to retry an overlapping prompt once its current work is idle.
    retry_prompt: Option<J>,
    /// The running agy process's own log, until its first prompt has waited for the profile's
    /// `mcp_config.json` servers (`waitForAntigravityProfileMcpServers`). Stays when Stop ends
    /// the wait, so the next turn on the same process waits again (T3's `profileMcpChecked`).
    profile_mcp_log: Option<std::path::PathBuf>,
    /// Until attributable peer evidence arrives, the initial request could still fail as busy.
    initial_prompt: InitialPrompt,
    /// Antigravity's overlapping prompt is provisional until its echo, attributable peer activity
    /// after a superseded `end_turn`, or its own non-refusal RPC reply.
    pending_steer: Option<PendingSteer>,
    /// Rapid Antigravity steers that arrived while an earlier `pending_steer` was still
    /// unconfirmed/retrying, kept in strict FIFO order so they dispatch next on acceptance
    /// or decline behind the earlier steer if it is refused/exhausted.
    queued_steers: std::collections::VecDeque<QueuedSteer>,
    /// Earlier prompt requests superseded by an accepted steer before their own reply arrived,
    /// kept in chronological order until the turn ends so deliveries commit and late usage sums.
    superseded_requests: Vec<i64>,
    /// True if any request in the current turn failed, cancelled, refused, or succeeded without
    /// usage counters, so the turn's final `usageStatus` stays `partial`.
    incomplete_turn_usage: bool,
    /// Short pre-terminal hold when a steer finishes while an earlier superseded prompt has not
    /// replied yet, so late usage can settle before `turn.terminal` without post-terminal updates.
    pending_superseded_settle: Option<PendingSupersededSettle>,
    /// Non-wire cancellation events stashed by `interrupt_turn` (non-grace path) so `state` is
    /// released before awaiting wire writes or a potentially full event channel, while ensuring
    /// these events still flush strictly ahead of any later turn events / `turn.terminal`.
    pending_interrupt_outs: Vec<Out>,
    /// Once a steer is queued, subsequent steers for this turn must wait behind it.
    queue_steers: bool,
    /// Duplicate text has no unique wire echo. Its request id still proves acceptance.
    prompt_texts: std::collections::HashSet<String>,
    /// Message-boundary-aware echo matcher for `user_message_chunk` streams.
    echo_state: EchoAccumulator,
    echo_message_id: Option<String>,
    /// Exact trailing blocks (e.g. `<runtime_info>`) from the initial prompt that may arrive
    /// as separate `user_message_chunk` frames after the main block has already matched.
    trailing_echo_blocks: Vec<String>,
    /// The prompt id of the running turn, for Grok's `prompt_complete`.
    active_prompt: Option<(u64, String)>,
    detached_requests: Vec<(RequestId, Value)>,
    step_boundary: i64,
    resumed_outcome: bool,
    last_progress: tokio::time::Instant,
    prompt_watchdog: Option<tokio::task::JoinHandle<()>>,
    /// Tracks a session reopened via `session/resume` until its first non-continuation prompt.
    resumed_session_awaiting_first_prompt: Option<String>,
    /// Monotonic generation for the Antigravity post-`usage_update` unsettled-reply verifier.
    unsettled_reply_verify_generation: u64,
    unsettled_reply_verify: Option<tokio::task::JoinHandle<()>>,
    commands: Option<Vec<String>>,
    previous_mode: Option<String>,
    instruction_state: Option<InstructionState>,
    delivered_notes: Option<String>,
    /// Delivered `app_context` values keyed by context key, paired with the monotonic send
    /// sequence (`delivery_seq`) that delivered them so an older out-of-order reply never
    /// overwrites a newer steer's value for the same key.
    delivered_context: std::collections::HashMap<String, (u64, String)>,
    /// Monotonic send sequence assigned to every prompt/steer/interjection built on this session.
    delivery_seq: u64,
    /// Latest compaction epoch for which `delivered_context` has already been cleared.
    cleared_compaction_epoch: u64,
    snapshot: crate::snapshot::Snapshot,
    loading_snapshot: Option<crate::snapshot::Snapshot>,
    snapshot_enabled: bool,
    snapshot_needs_load: bool,
    app_thread: Option<String>,
    activation_epoch: u64,
    replay_activity: Option<(
        String,
        tokio::sync::watch::Sender<Option<tokio::time::Instant>>,
    )>,
    /// What each in-flight prompt request delivers once that request succeeds, keyed by request id.
    deliveries: Vec<(i64, Delivery)>,
    flush_timer: Option<tokio::task::JoinHandle<()>>,
    subagent_flush_timer: Option<tokio::task::JoinHandle<()>>,
    restart_required: bool,
    closed: bool,
    runtime_mode: String,
    /// The model the session was configured for (`activeSelection`).
    active_model: Option<String>,
    /// The running turn's `ProviderAdapterV2RuntimePolicy` (or the session's), as JSON.
    policy: Value,
    /// Requests whose reply the driver hands over in order with the agent's updates
    /// ([`AcpSession::set_config_option_in_order`]); one per caller in flight.
    ordered_calls: Vec<(i64, OrderedReply)>,
    /// `config_option_update`s seen: a write's reply older than one of them stays out.
    config_updates: u64,
    /// T3's `startupMetadata`: metadata updates that arrived before the root session was
    /// known, the latest per session and kind; the root's are applied once it is.
    startup_updates: Vec<Value>,
    /// Antigravity's open `update_steps` calls ([`crate::antigravity::update_steps_plan`]).
    update_steps: std::collections::HashSet<String>,
    /// Catalog updates for the observer, held until the driver publishes the session
    /// ([`AcpSession::release_catalog_updates`]), the latest per kind in arrival order.
    /// `None` once released.
    held_updates: Option<Vec<HeldUpdate>>,
}

/// A [`CatalogUpdate`] kept for later.
#[derive(Debug)]
enum HeldUpdate {
    ConfigOptions(Value),
    AvailableCommands(Value),
}

/// `maxStartupMetadataUpdates`.
const MAX_STARTUP_UPDATES: usize = 32;

/// `isStartupMetadataUpdate`.
fn is_startup_metadata(params: &Value) -> bool {
    matches!(
        params["update"]["sessionUpdate"].as_str(),
        Some("current_mode_update" | "config_option_update" | "available_commands_update")
    )
}

/// Sideband/metadata updates that can interleave between chunks of the same user message
/// without starting a new message boundary.
fn is_echo_sideband_update(kind: &str) -> bool {
    matches!(
        kind,
        "usage_update"
            | "session_info_update"
            | "config_option_update"
            | "available_commands_update"
            | "current_mode_update"
    )
}

impl<E: Env> State<E> {
    /// Whether root-turn execution proves the pending steer was accepted: the earlier prompt
    /// replied as superseded, or it had already settled into deferred background work, so
    /// nothing but the steer can start new turn work. `settled_ok` lets callers exclude
    /// updates that background work also sends after settlement. While agy's own wake reply
    /// streams, its frames are not the steer's: agy may still reject the steer as busy, so only
    /// the steer's reply or a frame after the wake's `usage_update` counts.
    fn steer_evidence(&self, settled_ok: bool) -> bool {
        self.pending_steer.as_ref().is_some_and(|steer| {
            steer.previous_superseded_ok()
                || (settled_ok
                    && steer.previous_reply.is_none()
                    && self.mapper.prompt_settled_flag()
                    && !self.mapper.wake_open()
                    && self.active_prompt.is_none())
        })
    }

    fn clear_prompt_settlement(&mut self) {
        self.cancel_unsettled_reply_verify();
        if let Some(changed) = self.prompt_settling.take() {
            changed.notify_waiters();
        }
    }

    fn cancel_unsettled_reply_verify(&mut self) {
        self.unsettled_reply_verify_generation =
            self.unsettled_reply_verify_generation.wrapping_add(1);
        if let Some(handle) = self.unsettled_reply_verify.take() {
            handle.abort();
        }
    }

    fn next_delivery_seq(&mut self) -> u64 {
        self.delivery_seq += 1;
        self.delivery_seq
    }

    fn abort_pending_superseded_settle(&mut self) {
        if let Some(pending) = self.pending_superseded_settle.take()
            && let Some(timer) = pending.timer
        {
            timer.abort();
        }
    }

    /// Declines any in-flight `pending_steer` and every `queued_steers` entry in strict FIFO
    /// order, returning the `steer.declined` / `steer.updated` mapper outputs.
    fn decline_all_steers(&mut self) -> Vec<Out> {
        let mut outs = Vec::new();
        if let Some(steer) = self.pending_steer.take() {
            outs.extend(self.mapper.on_steer_rejected(&steer.message_id));
        }
        while let Some(queued) = self.queued_steers.pop_front() {
            outs.extend(self.mapper.on_steer_rejected(&queued.message_id));
        }
        outs
    }

    /// Skip sending `(key, text)` only when committed `delivered_context[key]` (in the current
    /// compaction epoch) already equals `text` AND no in-flight delivery in `state.deliveries`
    /// (for the current compaction epoch) carries `key` with a different value.
    fn effective_context_matches(&self, key: &str, text: &str) -> bool {
        let current_epoch = self.mapper.compaction_epoch();
        if self.mapper.compaction_marker().is_some()
            && self.cleared_compaction_epoch < current_epoch
        {
            return false;
        }
        let committed_matches = self
            .delivered_context
            .get(key)
            .is_some_and(|(_, val)| val == text);
        if !committed_matches {
            return false;
        }
        !self.deliveries.iter().any(|(_, delivery)| {
            delivery.compaction_epoch == current_epoch
                && delivery
                    .app_context
                    .iter()
                    .any(|entry| entry.key == key && entry.text != text)
        })
    }

    fn set_delivery(&mut self, request: i64, delivery: Delivery) {
        if let Some((_, slot)) = self.deliveries.iter_mut().find(|(id, _)| *id == request) {
            *slot = delivery;
        } else {
            self.deliveries.push((request, delivery));
        }
    }

    fn take_delivery(&mut self, request: Option<i64>) -> Option<Delivery> {
        let target = request.or(self.prompt_request)?;
        let pos = self.deliveries.iter().position(|(id, _)| *id == target)?;
        Some(self.deliveries.swap_remove(pos).1)
    }

    fn rekey_delivery(&mut self, old_id: i64, new_id: i64) {
        if let Some((id, _)) = self.deliveries.iter_mut().find(|(id, _)| *id == old_id) {
            *id = new_id;
        }
    }

    fn has_delivery(&self, request: i64) -> bool {
        self.deliveries.iter().any(|(id, _)| *id == request)
    }

    fn commit_delivery(&mut self, delivery: Delivery) {
        if self.mapper.compaction_epoch() == delivery.compaction_epoch {
            if delivery.compaction_marker.is_some()
                && self.cleared_compaction_epoch < delivery.compaction_epoch
            {
                self.delivered_context.clear();
                self.cleared_compaction_epoch = delivery.compaction_epoch;
            }
            for entry in delivery.app_context {
                let replace = self
                    .delivered_context
                    .get(&entry.key)
                    .is_none_or(|(prev_seq, _)| delivery.seq >= *prev_seq);
                if replace {
                    self.delivered_context
                        .insert(entry.key, (delivery.seq, entry.text));
                }
            }
        }
        if let Some(instruction_state) = delivery.instruction_state {
            self.instruction_state = Some(instruction_state);
            self.mapper
                .clear_compaction_marker(delivery.compaction_marker);
        }
        if let Some(notes) = delivery.notes {
            self.delivered_notes = Some(notes);
        }
    }
}

struct PendingSupersededSettle {
    generation: u64,
    outcome: PromptOutcome,
    timer: Option<tokio::task::JoinHandle<()>>,
    /// Set once `interrupt_turn` has claimed this grace hold for cancellation so the grace timer
    /// cannot race ahead while `session/cancel` is being sent, while still keeping the hold
    /// visible to `close()` / EOF teardown.
    cancelling: bool,
    /// Non-wire cancellation events stashed by `interrupt_turn` without blocking on the event
    /// channel so wire cancels go out first and teardown cannot deadlock; prepended ahead of
    /// `turn.terminal` when this hold flushes.
    pre_terminal_outs: Vec<Out>,
}

enum InitialPrompt {
    /// Admission was observed, but a busy reply can still require another attempt.
    Ready { echoes: Vec<String> },
    /// Initial prompt was sent; waiting for genuine peer execution/echo or busy retry.
    Pending {
        /// Set once the peer rejected the initial prompt as busy and a retry is pending.
        retrying: bool,
        /// Exact or joined echo strings that prove the initial prompt was admitted.
        echoes: Vec<String>,
        /// Wakes any early steer waiting for admission when this state changes.
        changed: Arc<tokio::sync::Notify>,
    },
}

impl Default for InitialPrompt {
    fn default() -> Self {
        Self::Ready { echoes: Vec::new() }
    }
}

impl InitialPrompt {
    fn mark_ready(&mut self) {
        if let Self::Pending {
            echoes, changed, ..
        } = self
        {
            changed.notify_waiters();
            *self = Self::Ready {
                echoes: std::mem::take(echoes),
            };
        }
    }

    fn clear(&mut self) {
        self.mark_ready();
        *self = Self::default();
    }

    fn mark_retrying(&mut self) {
        match self {
            Self::Ready { echoes } => {
                *self = Self::Pending {
                    retrying: true,
                    echoes: std::mem::take(echoes),
                    changed: Arc::new(tokio::sync::Notify::new()),
                };
            }
            Self::Pending {
                retrying, changed, ..
            } => {
                *retrying = true;
                changed.notify_waiters();
            }
        }
    }

    fn reset_after_retry(&mut self) {
        if let Self::Pending {
            retrying, changed, ..
        } = self
        {
            *retrying = false;
            changed.notify_waiters();
        }
    }

    fn is_awaiting_evidence(&self) -> bool {
        matches!(
            self,
            Self::Pending {
                retrying: false,
                ..
            }
        )
    }

    fn is_retrying(&self) -> bool {
        matches!(self, Self::Pending { retrying: true, .. })
    }

    fn advance_echo(&self, chunk: &str, state: &mut EchoAccumulator) -> bool {
        let Self::Pending {
            retrying: false,
            echoes,
            ..
        } = self
        else {
            return false;
        };
        state.advance(echoes, chunk)
    }
}

/// Message-boundary-aware echo matcher for `user_message_chunk` streams.
#[derive(Default, Debug, PartialEq, Eq)]
enum EchoAccumulator {
    /// At a fresh message boundary, ready to match from byte 0.
    #[default]
    Fresh,
    /// Mid-message prefix matching at least one candidate.
    Matching(String),
    /// Current message diverged from all candidates or exceeded `MAX_ECHO_BUFFER_BYTES`;
    /// ignore subsequent chunks until a message boundary resets to `Fresh`.
    Rejected,
}

impl EchoAccumulator {
    fn reset(&mut self) {
        *self = Self::Fresh;
    }

    fn is_fresh(&self) -> bool {
        matches!(self, Self::Fresh)
    }

    fn advance(&mut self, candidates: &[String], chunk: &str) -> bool {
        if candidates.is_empty() {
            *self = Self::Rejected;
            return false;
        }
        let mut buf = match std::mem::replace(self, Self::Rejected) {
            Self::Fresh => String::new(),
            Self::Matching(buf) => buf,
            Self::Rejected => return false,
        };
        if buf.len().saturating_add(chunk.len()) > MAX_ECHO_BUFFER_BYTES {
            return false;
        }
        buf.push_str(chunk);
        if candidates.iter().any(|c| c == buf.as_str()) {
            *self = Self::Fresh;
            return true;
        }
        if candidates.iter().any(|c| c.starts_with(buf.as_str())) {
            *self = Self::Matching(buf);
        }
        false
    }
}

struct QueuedSteer {
    message_id: String,
    params: J,
    echoes: Vec<String>,
    delivery: Delivery,
}

struct PendingSteer {
    request: i64,
    message_id: String,
    params: J,
    echoes: Vec<String>,
    delivery: Delivery,
    accepted: Option<tokio::sync::oneshot::Sender<ProviderResult<()>>>,
    // The preceding prompt can reply before this steer. It remains the active request
    // if the peer subsequently declines or refuses the steer.
    previous_reply: Option<(i64, Result<Value, CallError>)>,
    /// Active busy-retry timer for this steer; aborted automatically on drop.
    retry_timer: Option<tokio::task::JoinHandle<()>>,
    /// Set on the first busy reply; past it, a busy reply declines the steer.
    busy_deadline: Option<tokio::time::Instant>,
}

impl Drop for PendingSteer {
    fn drop(&mut self) {
        if let Some(timer) = self.retry_timer.take() {
            timer.abort();
        }
    }
}

impl PendingSteer {
    fn previous_superseded_ok(&self) -> bool {
        self.previous_reply
            .as_ref()
            .is_some_and(|(_, result)| is_superseded_prompt_reply(result))
    }
}

/// Builds echo candidate strings for a multi-block prompt: individual main texts plus
/// prefix/full concatenations across `ECHO_SEPARATORS`, omitting candidates past
/// `MAX_ECHO_BUFFER_BYTES` (which fall back cleanly to request-reply correlation).
fn build_echo_candidates(
    blocks: &[String],
    main_idx: Option<usize>,
    extra_texts: &[&str],
) -> Vec<String> {
    let mut out = Vec::new();
    let mut push = |value: String| {
        if !value.is_empty() && value.len() <= MAX_ECHO_BUFFER_BYTES && !out.contains(&value) {
            out.push(value);
        }
    };
    for &text in extra_texts {
        push(text.to_owned());
    }
    let non_empty: Vec<&str> = blocks
        .iter()
        .map(String::as_str)
        .filter(|s| !s.is_empty())
        .collect();
    if non_empty.len() == 1 {
        push(non_empty[0].to_owned());
    } else if non_empty.len() > 1 {
        for sep in ECHO_SEPARATORS {
            push(non_empty.join(sep));
        }
    }
    if let Some(idx) = main_idx
        && idx < blocks.len()
    {
        if idx + 1 < blocks.len() {
            let up_to_main: Vec<&str> = blocks[..=idx]
                .iter()
                .map(String::as_str)
                .filter(|s| !s.is_empty())
                .collect();
            if up_to_main.len() > 1 {
                for sep in ECHO_SEPARATORS {
                    push(up_to_main.join(sep));
                }
            }
        }
        for &alt in extra_texts {
            if alt.is_empty() || alt == blocks[idx] {
                continue;
            }
            let alt_blocks: Vec<&str> = blocks
                .iter()
                .enumerate()
                .map(|(i, s)| if i == idx { alt } else { s.as_str() })
                .filter(|s| !s.is_empty())
                .collect();
            if alt_blocks.len() > 1 {
                for sep in ECHO_SEPARATORS {
                    push(alt_blocks.join(sep));
                }
            }
            if idx + 1 < blocks.len() {
                let alt_prefix: Vec<&str> = blocks[..=idx]
                    .iter()
                    .enumerate()
                    .map(|(i, s)| if i == idx { alt } else { s.as_str() })
                    .filter(|s| !s.is_empty())
                    .collect();
                if alt_prefix.len() > 1 {
                    for sep in ECHO_SEPARATORS {
                        push(alt_prefix.join(sep));
                    }
                }
            }
        }
    }
    out
}

/// `agy` 1.5.20+ immediately resolves a superseded `session/prompt` with `stopReason: "end_turn"`
/// when it accepts an overlapping steer prompt.
fn is_superseded_prompt_reply(result: &Result<Value, CallError>) -> bool {
    matches!(
        result,
        Ok(reply) if reply["stopReason"].as_str().unwrap_or("end_turn") == "end_turn"
    )
}

type OrderedReply = tokio::sync::oneshot::Sender<Result<Value, CallError>>;

/// What a prompt carried (`promptParts`): recorded only when the prompt succeeds, as T3
/// records `promptInstructionStates` and `promptRuntimeInstructions` in the reply callback.
#[derive(Debug, Default)]
struct Delivery {
    /// Monotonic send sequence assigned when this prompt/steer was built.
    seq: u64,
    app_context: Vec<conn_provider::AppContextEntry>,
    instruction_state: Option<InstructionState>,
    notes: Option<String>,
    /// The compaction marker the prompt saw when it was built.
    compaction_marker: Option<u64>,
    /// The monotonic compaction epoch when the prompt was built.
    compaction_epoch: u64,
}

pub struct AcpSession {
    id: ProviderSessionId,
    inner: Arc<Inner>,
}

impl std::fmt::Debug for AcpSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AcpSession")
            .field("id", &self.id)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
type SettlementGate = (
    tokio::sync::oneshot::Sender<()>,
    std::sync::mpsc::Receiver<()>,
);

struct Inner {
    config: Config,
    spawner: Spawner,
    activation: Mutex<()>,
    /// Serializes `steer_turn` calls in FIFO order so concurrent early steers keep order.
    steer_serial: Mutex<()>,
    /// Serializes draining `state.pending_events` into `state.events` in strict FIFO order.
    /// Strict one-way lock order: ALWAYS `event_drain_lock -> state`, NEVER `state -> event_drain_lock`.
    event_drain_lock: Mutex<()>,
    /// Count of `interrupt_turn` calls currently awaiting wire writes (`cancel_replies` +
    /// `session/cancel`). While > 0, non-teardown `queue_outs` calls must not publish
    /// `pending_interrupt_outs` ahead of `session/cancel`.
    interrupt_sending: std::sync::atomic::AtomicUsize,
    command_updates: tokio::sync::Notify,
    #[cfg(test)]
    settlement_gate: std::sync::Mutex<Option<SettlementGate>>,
    pending_background: std::sync::atomic::AtomicBool,
    state: Mutex<State<DynEnv>>,
    /// The run whose start Stop abandoned (`abandon_turn_start`). Outside `state`, which a
    /// start holds across awaits; one is enough, as a stale id matches no later run.
    abandoned_run: std::sync::Mutex<Option<String>>,
    /// The spawn in flight. A start cancelled meanwhile leaves it here, and the stop that
    /// follows claims and stops what it started (`stop_cancelled_spawn`).
    spawning: Mutex<Option<tokio::task::JoinHandle<Result<Spawned, SpawnError>>>>,
}

impl Inner {
    /// Fails when Stop abandoned this run's start: the start sends nothing more.
    fn check_abandoned(&self, run_id: &str) -> ProviderResult<()> {
        let abandoned = self
            .abandoned_run
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_deref()
            == Some(run_id);
        if abandoned {
            return Err(ProviderError::Failed {
                operation: "start_turn",
                detail: "Stop ended the turn before the agent started it.".into(),
            });
        }
        Ok(())
    }
}

/// A boxed clock, so one session type serves real runs and replays.
pub(crate) struct DynEnv(pub Box<dyn Env + Sync>);

impl Env for DynEnv {
    fn now(&mut self) -> String {
        self.0.now()
    }
    fn now_ms(&mut self) -> u64 {
        self.0.now_ms()
    }
    fn uuid(&mut self) -> String {
        self.0.uuid()
    }
}

fn protocol_error(detail: impl Into<String>) -> ProviderError {
    ProviderError::Protocol {
        detail: detail.into(),
    }
}

/// Why [`AcpSession::open_with`] opened no session. The agent is stopped in every case.
#[derive(Debug)]
pub(crate) enum OpenError {
    /// [`OpenControl::abort`] fired.
    Aborted,
    /// The agent answered `method` with a JSON-RPC error (T3's `AcpRequestError`), with
    /// what the flavor recognised in it (`Flavor::rpc_failure`).
    Rpc {
        method: &'static str,
        error: RpcError,
        recognised: Option<ProviderError>,
    },
    Other(ProviderError),
}

impl From<ProviderError> for OpenError {
    fn from(error: ProviderError) -> Self {
        Self::Other(error)
    }
}

impl From<OpenError> for ProviderError {
    fn from(error: OpenError) -> Self {
        match error {
            OpenError::Aborted => Self::Failed {
                operation: "start",
                detail: "The agent start was stopped.".into(),
            },
            OpenError::Rpc {
                method,
                error,
                recognised,
            } => recognised.unwrap_or_else(|| plain_failed(method, &CallError::Rpc(error))),
            OpenError::Other(error) => error,
        }
    }
}

/// `selectAcpAgentAuthMethod`: the configured method, else the first the agent can run itself
/// (no `type`, or `agent`).
///
/// **Deliberate difference from T3:** with no configured method, only a method the agent marks
/// `_meta.external_provider: true` is chosen. T3 takes any untyped method, but Grok's plain
/// `grok.com` method (no `type`, no `_meta`: a signed-out CLI without an auth provider) starts
/// an interactive browser sign-in on `authenticate` and does not answer. T3 retired Grok before
/// it met this. Such an agent now gets the original "Authentication required" at once.
fn select_auth_method<'a>(initialize: &'a Value, configured: Option<&str>) -> Option<&'a Value> {
    let methods = initialize["authMethods"].as_array()?;
    match configured.map(str::trim).filter(|m| !m.is_empty()) {
        Some(preferred) => methods.iter().find(|m| m["id"] == preferred),
        None => methods.iter().find(|m| {
            m.get("type").is_none_or(|t| t.is_null() || t == "agent")
                && m["_meta"]["external_provider"] == true
        }),
    }
}

/// T3's session setup (`session/new`, `session/load`, `session/resume`, `session/fork`) with
/// `authenticateAfterRequired`: when the agent answers "Authentication required" (-32000), it
/// authenticates with the configured method, or the first external-provider method the agent
/// runs itself (see [`select_auth_method`] for the difference from T3), and asks
/// once more. Grok offers its external auth provider this way (`grok.com` with
/// `_meta.external_provider`).
pub(crate) async fn setup_call_authenticating(
    connection: &Connection,
    initialize: &Value,
    configured: Option<&str>,
    method: &'static str,
    params: J,
) -> Result<Value, (&'static str, CallError)> {
    let first = connection
        .setup_call(method, params.clone())
        .await
        .map_err(|e| (method, e));
    let Err((_, error)) = &first else {
        return first;
    };
    match auth_after_required(initialize, configured, error) {
        AuthAfterRequired::Original => first,
        AuthAfterRequired::Refuse(error) => Err(("authenticate", error)),
        AuthAfterRequired::Authenticate { request, method_id } => {
            // The failure stays untouched, labelled `authenticate`: the caller's `failed` /
            // `call_failed` then redact it and apply the flavor's classification.
            connection
                .setup_call(request, obj().with("methodId", method_id))
                .await
                .map_err(|e| ("authenticate", e))?;
            connection
                .setup_call(method, params)
                .await
                .map_err(|e| (method, e))
        }
    }
}

/// What to do about a failed setup call, by T3's `authenticateAfterRequired` with Conn's
/// external-provider rule ([`select_auth_method`]). Sessions and text generation share it.
#[derive(Debug, PartialEq)]
pub(crate) enum AuthAfterRequired {
    /// Not "Authentication required", or nothing to authenticate with: the original error.
    Original,
    /// Authentication cannot run here (an unlisted configured method, a terminal method).
    Refuse(CallError),
    /// Send `request` (`authenticate`, or `auth/login` for the v2 initialize shape) with
    /// `method_id`, then retry the setup call once.
    Authenticate {
        request: &'static str,
        method_id: String,
    },
}

pub(crate) fn auth_after_required(
    initialize: &Value,
    configured: Option<&str>,
    error: &CallError,
) -> AuthAfterRequired {
    let CallError::Rpc(required) = error else {
        return AuthAfterRequired::Original;
    };
    if required.code != -32000 {
        return AuthAfterRequired::Original;
    }
    let configured = configured.map(str::trim).filter(|m| !m.is_empty());
    let chosen = select_auth_method(initialize, configured);
    if let Some(configured) = configured
        && initialize["authMethods"].is_array()
        && chosen.is_none()
    {
        return AuthAfterRequired::Refuse(CallError::Provider(ProviderError::Failed {
            operation: "authenticate",
            detail: format!(
                "ACP agent did not advertise configured authentication method \"{configured}\""
            ),
        }));
    }
    if let Some(kind) = chosen
        .and_then(|m| m["type"].as_str())
        .filter(|kind| *kind != "agent")
    {
        return AuthAfterRequired::Refuse(CallError::Provider(ProviderError::Failed {
            operation: "authenticate",
            detail: format!(
                "ACP authentication method \"{}\" requires {kind} authentication, which cannot run inside a headless provider session",
                chosen.and_then(|m| m["id"].as_str()).unwrap_or_default()
            ),
        }));
    }
    let Some(method_id) = chosen
        .and_then(|m| m["id"].as_str())
        .or(configured)
        .map(str::to_owned)
    else {
        return AuthAfterRequired::Original;
    };
    // effect-acp names the request by the protocol generation of the initialize reply.
    let request = if initialize.get("info").is_some() {
        "auth/login"
    } else {
        "authenticate"
    };
    AuthAfterRequired::Authenticate { request, method_id }
}

fn call_failed(flavor: &Flavor, method: &'static str, error: CallError) -> OpenError {
    match error {
        CallError::Rpc(error) => OpenError::Rpc {
            method,
            recognised: (flavor.rpc_failure)(&error),
            error,
        },
        error => OpenError::Other(failed(flavor, method, &error)),
    }
}

fn failed(flavor: &Flavor, operation: &'static str, error: &CallError) -> ProviderError {
    if let CallError::Provider(error) = error {
        return error.clone();
    }
    if let CallError::Rpc(rpc) = error
        && let Some(recognised) = (flavor.rpc_failure)(rpc)
    {
        return recognised;
    }
    plain_failed(operation, error)
}

fn plain_failed(operation: &'static str, error: &CallError) -> ProviderError {
    ProviderError::Failed {
        operation,
        detail: conn_provider_support::redact::redact(&error.detail()),
    }
}

/// The `initialize` params of `AcpSessionRuntime.initializeOnce` and effect-acp's negotiating
/// request: the v2 fields, then the v1 ones. The provider probe sends the same with its own
/// client name (`t3-code-provider-probe`) and no elicitation handler, so without the
/// elicitation capability.
pub(crate) fn initialize_params(
    flavor: &Flavor,
    client_name: &str,
    client_version: &str,
    elicitation: bool,
) -> J {
    // Only a session's runtime serves files; the probe (no elicitation) serves nothing.
    let file_reads = flavor.client_file_reads && elicitation;
    let client_info = || {
        obj()
            .with("name", client_name.to_owned())
            .with("version", client_version.to_owned())
    };
    let capabilities = obj()
        .with(
            "fs",
            obj()
                .with("readTextFile", file_reads)
                .with("writeTextFile", false),
        )
        .with("terminal", false)
        .with(
            "session",
            obj().with("notices", obj()).with("compaction", obj()),
        )
        .with_opt(
            "elicitation",
            elicitation.then(|| obj().with("form", obj())),
        );
    let v2_capabilities = obj().with_opt(
        "elicitation",
        elicitation.then(|| obj().with("form", obj())),
    );
    obj()
        .with("protocolVersion", 2)
        .with("info", client_info())
        .with("capabilities", v2_capabilities)
        .with_opt("_meta", flavor.initialize_meta.map(|meta| meta()))
        .with("clientCapabilities", capabilities)
        .with("clientInfo", client_info())
}

impl AcpSession {
    async fn start_turn_checked(&self, input: TurnInput) -> ProviderResult<()> {
        let inner = &self.inner;
        let flavor = inner.config.flavor;
        let run_id = input.run_id.as_str();
        inner.check_abandoned(run_id)?;
        let _transition = inner.activation.lock().await;
        inner.ensure_active_thread(&input.provider_thread).await?;
        // The step it was in has ended; an abandoned start sends nothing more.
        inner.check_abandoned(run_id)?;
        let model = to_json(&input.model_selection)["model"]
            .as_str()
            .unwrap_or("")
            .to_owned();
        let attachments: Vec<Value> = input.message.attachments.iter().map(to_json).collect();
        let image_blocks = inner.image_blocks(&attachments).await?;
        inner.check_abandoned(run_id)?;
        // `compactThread`: T3's orchestrator sends `/compact` in any case as exactly
        // `/compact` to a flavor that compacts.
        let agent_compacts = if flavor.compact_via_advertised_command
            && attachments.is_empty()
            && input.message.text.trim().eq_ignore_ascii_case("/compact")
        {
            let available = async {
                loop {
                    let changed = inner.command_updates.notified();
                    tokio::pin!(changed);
                    changed.as_mut().enable();
                    let state = inner.state.lock().await;
                    if state.closed || state.commands.is_some() {
                        return state
                            .commands
                            .as_ref()
                            .is_some_and(|c| c.iter().any(|n| n == "compact"));
                    }
                    drop(state);
                    changed.await;
                }
            };
            if !tokio::time::timeout(Duration::from_secs(2), available)
                .await
                .unwrap_or(false)
            {
                return Err(ProviderError::Unsupported {
                    operation: "compact_thread",
                });
            }
            true
        } else {
            flavor.supports_compaction
        };
        let user_text = if agent_compacts
            && attachments.is_empty()
            && input.message.text.trim().eq_ignore_ascii_case("/compact")
        {
            "/compact".to_owned()
        } else {
            input.message.text.clone()
        };
        // The attachment paths check the disk: off the runtime thread.
        let user_text = if let Some((binary, env)) = &inner.config.skill_cli
            && let Some(mention) = user_text.trim_start().strip_prefix('$')
        {
            let end = mention
                .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | ':')))
                .unwrap_or(mention.len());
            let (name, rest) = mention.split_at(end);
            if name.starts_with(|c: char| c.is_ascii_alphanumeric())
                && name.chars().any(|c| c.is_ascii_alphabetic())
                && (rest.is_empty() || rest.starts_with(char::is_whitespace))
                && crate::grok_status::discover_skills(
                    binary,
                    env,
                    Some(std::path::Path::new(&inner.config.cwd)),
                    Duration::from_secs(4),
                )
                .await
                .is_some_and(|skills| {
                    skills
                        .iter()
                        .any(|sk| sk["name"] == name && sk["enabled"] == true)
                })
            {
                format!("/{name}{rest}")
            } else {
                user_text
            }
        } else {
            user_text
        };
        let message_text = inner.attachment_text(&user_text, &attachments).await?;
        let live = {
            let state = inner.state.lock().await;
            if state.closed {
                return Err(ProviderError::SessionStopped);
            }
            if state.mapper.has_turn() {
                return Err(protocol_error(format!(
                    "ACP provider turn {} is still active",
                    state.mapper.current_provider_turn_id().unwrap_or("")
                )));
            }
            state.runtime.as_ref().map(|r| r.connection.clone())
        };
        if let Some(connection) = live {
            let selection = to_json(&input.model_selection);
            let effort = crate::grok::selection_effort(&selection);
            let options = selection["options"].as_array().cloned().unwrap_or_default();
            inner
                .configure_mode(&connection, &to_json(&input.runtime_policy))
                .await?;
            // An activation reply can lack a usable model list. After a failed configure, the
            // next send activates again instead of reusing that list.
            if let Err(err) = inner
                .configure(&connection, &model, effort.as_deref(), &options)
                .await
            {
                inner.state.lock().await.session_id = None;
                return Err(err);
            }
        }
        inner.check_abandoned(run_id)?;
        inner.await_profile_mcp_servers(run_id).await?;
        // agy auto-resumes interrupted sessions during startup before `session/resume` attaches
        // Conn MCP; cancelling before the restart continuation keeps MCP tools bound.
        if inner.config.flavor.driver == crate::antigravity::DRIVER {
            let cancel_target = {
                let mut state = inner.state.lock().await;
                let current = state.session_id.clone();
                let freshly_resumed =
                    current.is_some() && state.resumed_session_awaiting_first_prompt == current;
                if freshly_resumed {
                    state.resumed_session_awaiting_first_prompt = None;
                }
                if freshly_resumed && input.restart_continuation_of_run_id.is_some() {
                    current.zip(state.runtime.as_ref().map(|r| r.connection.clone()))
                } else {
                    None
                }
            };
            if let Some((session_id, connection)) = cancel_target {
                let has_detached = if let Some(profile) = inner.config.app_data.clone() {
                    let sid = session_id.clone();
                    tokio::task::spawn_blocking(move || {
                        crate::antigravity_work::has_running_detached_children(&profile, &sid)
                    })
                    .await
                    .unwrap_or(false)
                } else {
                    false
                };
                if !has_detached {
                    let mut params = obj().with("sessionId", session_id);
                    if let Some(meta) = inner.config.flavor.cancel_meta {
                        params = params.with("_meta", meta());
                    }
                    let _ = connection.notify_flushed("session/cancel", params).await;
                }
            }
        }
        let step_boundary = if let Some(path) = inner.config.app_data.clone() {
            let session = inner
                .state
                .lock()
                .await
                .session_id
                .clone()
                .unwrap_or_default();
            tokio::task::spawn_blocking(move || crate::antigravity_work::last_step(&path, &session))
                .await
                .ok()
                .flatten()
                .unwrap_or(-1)
        } else {
            -1
        };
        {
            let mut state = inner.state.lock().await;
            if state.closed {
                return Err(ProviderError::SessionStopped);
            }
            inner.check_abandoned(run_id)?;
            if state.mapper.has_turn() {
                return Err(protocol_error(format!(
                    "ACP provider turn {} is still active",
                    state.mapper.current_provider_turn_id().unwrap_or("")
                )));
            }
            state.policy = to_json(&input.runtime_policy);
            state.runtime_mode = serde_json::to_value(input.runtime_policy.runtime_mode)
                .ok()
                .and_then(|v| v.as_str().map(str::to_owned))
                .unwrap_or_default();
            let Some(runtime) = &state.runtime else {
                return Err(ProviderError::SessionStopped);
            };
            let connection = runtime.connection.clone();
            let generation = runtime.generation;
            let session_id = state.session_id.clone().unwrap_or_default();
            // A provider continuation sends no prompt: it replays the buffered wake turn.
            if flavor.background.is_some() && input.message.is_provider_continuation() {
                let outs = state
                    .mapper
                    .begin_turn(&input, &session_id, &input.message.text);
                let _ = inner.queue_outs(&mut state, outs, inner.can_flush_interrupt_outs());
                let requests = std::mem::take(&mut state.detached_requests);
                drop(state);
                inner.drain_events(false).await;
                for (id, params) in requests {
                    handle_permission(inner, generation, id, &params).await;
                }
                return Ok(());
            }
            let instruction_state = InstructionState {
                plan_mode: serde_json::to_value(input.runtime_policy.interaction_mode)
                    .ok()
                    .is_some_and(|v| v == "plan"),
                has_t3_mcp: inner.has_t3_mcp(),
                has_device_tools: inner
                    .config
                    .mcp_servers
                    .iter()
                    .any(|s| s.name == "conn" && s.device_tools),
            };
            // A compacted session gets T3's instructions and notes again.
            let compaction_marker = state.mapper.compaction_marker();
            let compaction_epoch = state.mapper.compaction_epoch();
            let previous = if compaction_marker.is_some() {
                None
            } else {
                state.instruction_state
            };
            let text = prompt::wrap(&message_text, instruction_state, previous);
            let model = to_json(&input.model_selection)["model"]
                .as_str()
                .unwrap_or("")
                .to_owned();
            let linking = !flavor
                .session_setup
                .is_some_and(|s| (s.carries_linking)(&state.initialize));
            let notes = prompt::runtime_instructions(flavor.harness, &model, linking);
            let slash = user_text.trim_start().starts_with('/');
            let send_notes = !slash
                && (compaction_marker.is_some()
                    || state.delivered_notes.as_deref() != Some(notes.as_str()));
            let mut blocks = Vec::new();
            if !text.is_empty() {
                blocks.push(obj().with("type", "text").with("text", text.clone()));
            }
            if !image_blocks.is_empty()
                && !flavor.supports_image_prompts
                && state.initialize["agentCapabilities"]["promptCapabilities"]["image"] != true
            {
                return Err(protocol_error(
                    "ACP driver did not negotiate image prompt support",
                ));
            }
            blocks.extend(image_blocks);
            if blocks.is_empty() {
                return Err(protocol_error(
                    "ACP turn requires non-empty text or attachments",
                ));
            }
            let app_context: Vec<_> = input
                .app_context
                .iter()
                .filter(|entry| {
                    !slash
                        && (compaction_marker.is_some()
                            || !state.effective_context_matches(&entry.key, &entry.text))
                })
                .cloned()
                .collect();
            let mut text_blocks: Vec<String> = app_context
                .iter()
                .map(|entry| format!("<external_{0}>{1}</external_{0}>", entry.key, entry.text))
                .collect();
            let main_block_idx = (!text.is_empty()).then(|| {
                let idx = text_blocks.len();
                text_blocks.push(text.clone());
                idx
            });
            if send_notes {
                text_blocks.push(notes.clone());
            }
            blocks.splice(
                0..0,
                app_context.iter().map(|entry| {
                    obj().with("type", "text").with(
                        "text",
                        format!("<external_{0}>{1}</external_{0}>", entry.key, entry.text),
                    )
                }),
            );
            if send_notes {
                blocks.push(obj().with("type", "text").with("text", notes.clone()));
            }
            let pending_delivery = Delivery {
                seq: state.next_delivery_seq(),
                app_context,
                instruction_state: (text != message_text).then_some(instruction_state),
                notes: send_notes.then_some(notes.clone()),
                compaction_marker,
                compaction_epoch,
            };
            let mut params = obj()
                .with("sessionId", session_id.clone())
                .with("prompt", J::Arr(blocks));
            let prompt_id = if flavor.completion == Completion::XAiPromptComplete {
                state.prompt_seq += 1;
                let id = format!("t3-xai-prompt-{}", state.prompt_seq);
                params = params.with(
                    "_meta",
                    obj()
                        .with("promptId", id.clone())
                        .with("requestId", id.clone()),
                );
                Some(id)
            } else {
                None
            };
            state.step_boundary = step_boundary;
            state.resumed_outcome = false;
            state.queue_steers = false;
            state.clear_prompt_settlement();
            state.initial_prompt.clear();
            state.prompt_texts.clear();
            state.echo_state.reset();
            state.echo_message_id = None;
            state.trailing_echo_blocks.clear();
            state.abort_pending_superseded_settle();
            state.deliveries.clear();
            state.superseded_requests.clear();
            state.incomplete_turn_usage = false;
            if flavor.driver == "antigravity" {
                let initial_echoes = build_echo_candidates(
                    &text_blocks,
                    main_block_idx,
                    &[&input.message.text, &user_text, &text],
                );
                for candidate in &initial_echoes {
                    state.prompt_texts.insert(candidate.clone());
                }
                for block in &text_blocks {
                    if !block.is_empty() {
                        state.prompt_texts.insert(block.clone());
                    }
                }
                if send_notes && !notes.is_empty() {
                    state.trailing_echo_blocks.push(notes);
                }
                state.initial_prompt = InitialPrompt::Pending {
                    retrying: false,
                    echoes: initial_echoes,
                    changed: Arc::new(tokio::sync::Notify::new()),
                };
            }
            state.active_prompt = Some((generation, prompt_id.unwrap_or_default()));
            if state.snapshot_enabled {
                state.snapshot.remember_input(&input);
            }
            // Send the initial `session/prompt` before emitting `provider_turn.updated(running)`
            // so any steer promoted on `turn.started` is always ordered after it on the wire.
            // State remains locked across `begin_turn` and `deliver`, so `drive` still observes
            // the turn before any reply arrives.
            state.retry_prompt = (flavor.driver == "antigravity").then(|| params.clone());
            state.prompt_request = connection.send("session/prompt", params).await;
            if let Some(request_id) = state.prompt_request {
                state.set_delivery(request_id, pending_delivery);
            }
            let outs = state.mapper.begin_turn(&input, &session_id, &user_text);
            let _ = inner.queue_outs(&mut state, outs, inner.can_flush_interrupt_outs());
            if state.prompt_request.is_none() {
                state.active_prompt = None;
                state.deliveries.clear();
                state.retry_prompt = None;
                state.initial_prompt.clear();
                state.restart_required = true;
                let outs = state.mapper.prompt_settled(PromptOutcome::Failed {
                    message: "The ACP agent closed before accepting this prompt.".to_owned(),
                    code: None,
                });
                inner.deliver_and_unlock(state, outs).await;
                return Err(ProviderError::SessionStopped);
            }
            inner.arm_inactivity(&mut state);
        }
        inner.drain_events(false).await;
        Ok(())
    }

    /// Starts the agent, `initialize`, then `session/new` (T3's `openSession` start).
    pub(crate) async fn open(
        config: Config,
        spawner: Spawner,
        env: Box<dyn Env + Sync>,
        events: mpsc::Sender<ProviderEvent>,
    ) -> ProviderResult<(Self, Value)> {
        Self::open_with(config, spawner, env, events, OpenControl::default())
            .await
            .map_err(ProviderError::from)
    }

    /// [`Self::open`] with an abort and step reports. On any failure the agent is stopped
    /// and its files are removed before this returns, as T3's scoped runtime does.
    pub(crate) async fn open_with(
        config: Config,
        spawner: Spawner,
        env: Box<dyn Env + Sync>,
        events: mpsc::Sender<ProviderEvent>,
        control: OpenControl,
    ) -> Result<(Self, Value), OpenError> {
        let mut mapper = Mapper::new(
            DynEnv(env),
            config.flavor,
            &config.instance_id,
            &config.provider_session_id,
        );
        mapper.tool_results = config.tool_results.clone();
        let runtime_mode = config.runtime_mode.clone();
        let inner = Arc::new(Inner {
            spawner,
            activation: Mutex::new(()),
            steer_serial: Mutex::new(()),
            event_drain_lock: Mutex::new(()),
            interrupt_sending: std::sync::atomic::AtomicUsize::new(0),
            command_updates: tokio::sync::Notify::new(),
            #[cfg(test)]
            settlement_gate: std::sync::Mutex::new(None),
            pending_background: std::sync::atomic::AtomicBool::new(false),
            state: Mutex::new(State {
                mapper,
                events: Some(events),
                pending_events: std::collections::VecDeque::new(),
                runtime: None,
                stopper: None,
                generation: 0,
                session_id: None,
                initialize: Value::Null,
                setup: Value::Null,
                prompt_seq: 0,
                active_prompt: None,
                detached_requests: Vec::new(),
                step_boundary: -1,
                resumed_outcome: false,
                last_progress: tokio::time::Instant::now(),
                prompt_watchdog: None,
                resumed_session_awaiting_first_prompt: None,
                unsettled_reply_verify_generation: 0,
                unsettled_reply_verify: None,
                commands: None,
                previous_mode: None,
                prompt_request: None,
                prompt_settling: None,
                retry_prompt: None,
                profile_mcp_log: None,
                initial_prompt: InitialPrompt::default(),
                pending_steer: None,
                queued_steers: std::collections::VecDeque::new(),
                superseded_requests: Vec::new(),
                incomplete_turn_usage: false,
                pending_superseded_settle: None,
                pending_interrupt_outs: Vec::new(),
                queue_steers: false,
                prompt_texts: Default::default(),
                echo_state: EchoAccumulator::Fresh,
                echo_message_id: None,
                trailing_echo_blocks: Vec::new(),
                instruction_state: None,
                delivered_notes: None,
                delivered_context: Default::default(),
                delivery_seq: 0,
                cleared_compaction_epoch: 0,
                snapshot: Default::default(),
                loading_snapshot: None,
                snapshot_enabled: false,
                snapshot_needs_load: false,
                app_thread: None,
                activation_epoch: 0,
                replay_activity: None,
                deliveries: Vec::new(),
                flush_timer: None,
                subagent_flush_timer: None,
                restart_required: false,
                closed: false,
                runtime_mode,
                policy: config.policy.clone(),
                active_model: None,
                ordered_calls: Vec::new(),
                config_updates: 0,
                startup_updates: Vec::new(),
                update_steps: std::collections::HashSet::new(),
                held_updates: Some(Vec::new()),
            }),
            config,
            abandoned_run: std::sync::Mutex::new(None),
            spawning: Mutex::new(None),
        });
        let OpenControl {
            abort,
            on_step,
            session_new,
        } = control;
        let steps = Self::open_steps(&inner, on_step.as_deref(), session_new.as_deref());
        let outcome = match abort {
            Some(abort) => tokio::select! {
                biased;
                () = abort => Err(OpenError::Aborted),
                outcome = steps => outcome,
            },
            None => steps.await,
        };
        match outcome {
            Ok(session_id) => {
                let session = Self {
                    id: inner.config.provider_session_id.as_str().into(),
                    inner,
                };
                Ok((session, json!({"sessionId": session_id})))
            }
            Err(error) => {
                inner.stop_runtime().await;
                Err(error)
            }
        }
    }

    async fn open_steps(
        inner: &Arc<Inner>,
        on_step: Option<&(dyn Fn(conn_provider::CheckStep) + Send + Sync)>,
        session_new: Option<&std::sync::Mutex<SessionNew>>,
    ) -> Result<String, OpenError> {
        let step = |step: conn_provider::CheckStep| {
            if let Some(on_step) = on_step {
                on_step(step);
            }
        };
        let connection = inner.start_runtime().await?;
        inner.start_session(&connection, &step, session_new).await
    }

    /// The agent's `initialize` result and the session setup result, as last seen.
    pub(crate) async fn handshake(&self) -> (Value, Value) {
        let state = self.inner.state.lock().await;
        (state.initialize.clone(), state.setup.clone())
    }

    pub(crate) async fn bind_thread(&self, thread: &str) {
        self.inner.state.lock().await.app_thread = Some(thread.to_owned());
    }

    pub(crate) async fn negotiated_capabilities(&self, mut base: Value) -> Value {
        let s = self.inner.state.lock().await;
        let caps = &s.initialize["agentCapabilities"];
        base["threads"]["canForkThread"] = json!(
            caps["sessionCapabilities"]["fork"].is_object()
                || s.initialize["capabilities"]["session"]["fork"].is_object()
        );
        base["threads"]["canForkFromTurn"] = json!(false);
        base["threads"]["canReadThreadSnapshot"] = json!(s.snapshot_enabled);
        base["checkpointing"]["providerCanReadConversationSnapshot"] = json!(s.snapshot_enabled);
        base
    }

    /// `setConfigOption`, then `drainEvents`: sets a session config option and waits until
    /// the driver has applied every update the agent sent before its reply. Returns the
    /// session's config options after it.
    pub(crate) async fn set_config_option_in_order(
        &self,
        config_id: &str,
        value: &str,
    ) -> ProviderResult<Value> {
        let (reply_tx, reply) = tokio::sync::oneshot::channel();
        let before = {
            // Held across the send, so the driver sees the waiter before the reply.
            let mut state = self.inner.state.lock().await;
            let Some(runtime) = &state.runtime else {
                return Err(ProviderError::SessionStopped);
            };
            let connection = runtime.connection.clone();
            let params = obj()
                .with("sessionId", state.session_id.clone().unwrap_or_default())
                .with("configId", config_id)
                .with("value", value);
            let Some(id) = connection.send("session/set_config_option", params).await else {
                return Err(ProviderError::SessionStopped);
            };
            state.ordered_calls.push((id, reply_tx));
            state.config_updates
        };
        let reply = reply
            .await
            .map_err(|_| ProviderError::SessionStopped)?
            .map_err(|e| failed(self.inner.config.flavor, "session/set_config_option", &e))?;
        let mut state = self.inner.state.lock().await;
        self.inner
            .apply_config_reply(&mut state, before, config_id, value, &reply);
        Ok(state.setup["configOptions"].clone())
    }

    /// The driver published the session (T3's `onSessionStarted`): the catalog updates held
    /// since the start reach the observer now, in order, and later ones as they come.
    pub(crate) async fn release_catalog_updates(&self) {
        let mut state = self.inner.state.lock().await;
        let held = state.held_updates.take().unwrap_or_default();
        if let Some(observer) = &self.inner.config.observer {
            for update in &held {
                notify_observer(observer, update);
            }
        }
    }

    /// `drainEvents`: waits until the driver has handled everything the agent sent so far.
    pub(crate) async fn drain(&self) {
        let connection = {
            let state = self.inner.state.lock().await;
            state.runtime.as_ref().map(|r| r.connection.clone())
        };
        if let Some(connection) = connection {
            connection.barrier().await;
        }
    }

    #[cfg(test)]
    pub(crate) fn pause_prompt_settlement(
        &self,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        std::sync::mpsc::Sender<()>,
    ) {
        let (entered, waiting) = tokio::sync::oneshot::channel();
        let (release, resume) = std::sync::mpsc::channel();
        *self.inner.settlement_gate.lock().expect("settlement gate") = Some((entered, resume));
        (waiting, release)
    }

    #[cfg(test)]
    pub(crate) async fn pending_requests(&self) -> usize {
        self.inner.state.lock().await.mapper.pending_len()
    }

    #[cfg(test)]
    pub(crate) async fn has_turn(&self) -> bool {
        self.inner.state.lock().await.mapper.has_turn()
    }

    #[cfg(test)]
    pub(crate) async fn background_state_empty(&self) -> bool {
        self.inner
            .state
            .lock()
            .await
            .mapper
            .background_state_empty()
    }
}

impl Inner {
    /// T3's `waitForAntigravityProfileMcpServers` before a runtime's first prompt: agy loads
    /// `config/mcp_config.json` servers after the session starts, so a prompt sent at once
    /// misses their tools. Asks this agy process's own language server (its port is in the
    /// process's `--log-file`) every 250 ms until each enabled server is ready, failed or
    /// disabled, at most 10 seconds. The profile's shared `antigravity-acp/mcp/` cache does
    /// not count: another agy process of the instance rewrites it too. When Stop or a close
    /// ends the wait, the check stays pending for the next prompt on this process.
    async fn await_profile_mcp_servers(&self, run_id: &str) -> ProviderResult<()> {
        let log = self.state.lock().await.profile_mcp_log.clone();
        let (Some(log), Some(profile)) = (log, self.config.profile.clone()) else {
            return Ok(());
        };
        let (names, port) = tokio::task::spawn_blocking({
            let log = log.clone();
            move || {
                let names = crate::antigravity::profile_mcp_servers(&profile);
                let port = if names.is_empty() {
                    None
                } else {
                    std::fs::read_to_string(&log)
                        .ok()
                        .and_then(|text| crate::antigravity::language_server_port(&text))
                };
                (names, port)
            }
        })
        .await
        .unwrap_or_default();
        if let Some(port) = port {
            let deadline = tokio::time::Instant::now() + PROFILE_MCP_WAIT;
            let poll = async {
                loop {
                    let ready = tokio::time::timeout_at(
                        deadline,
                        crate::antigravity::profile_mcp_servers_ready(port, &names),
                    )
                    .await
                    .unwrap_or(true);
                    if ready || tokio::time::Instant::now() >= deadline {
                        return;
                    }
                    tokio::time::sleep_until(
                        deadline.min(tokio::time::Instant::now() + PROFILE_MCP_POLL),
                    )
                    .await;
                }
            };
            tokio::select! {
                () = poll => {}
                error = self.stopped(run_id) => return Err(error),
            }
        }
        // Checked for this process; a newer process keeps its own pending check.
        let mut state = self.state.lock().await;
        if state.profile_mcp_log.as_ref() == Some(&log) {
            state.profile_mcp_log = None;
        }
        Ok(())
    }

    /// Resolves when Stop abandoned `run_id`'s start or the session closed: T3's
    /// `stopProfileMcpWait`, checked every 100 ms.
    async fn stopped(&self, run_id: &str) -> ProviderError {
        loop {
            tokio::time::sleep(Duration::from_millis(100)).await;
            if let Err(error) = self.check_abandoned(run_id) {
                return error;
            }
            if self.state.lock().await.closed {
                return ProviderError::SessionStopped;
            }
        }
    }

    /// Spawns the agent and the task that reads it. The spawn slot stays locked until the
    /// agent is installed or stopped, so a close waits for either ([`Self::stop_cancelled_spawn`]).
    async fn start_runtime(self: &Arc<Self>) -> ProviderResult<Connection> {
        let mut spawning = self.spawning.lock().await;
        let spawner = self.spawner.clone();
        let task = spawning.insert(conn_provider_support::agent_scope::spawn_blocking(
            move || spawner(),
        ));
        let joined = task.await;
        *spawning = None;
        let spawned =
            joined.unwrap_or_else(|error| Err(SpawnError::Io(std::io::Error::other(error))));
        let spawned = spawned.map_err(|error| match error {
            SpawnError::Setup(detail) => ProviderError::Failed {
                operation: "start",
                detail: detail.to_owned(),
            },
            SpawnError::Io(error) => ProviderError::Failed {
                operation: "spawn",
                detail: format!("could not start {}: {error}", self.config.flavor.driver),
            },
        })?;
        let (connection, incoming, generation) = {
            let mut state = self.state.lock().await;
            if state.closed {
                drop(state);
                spawned.stop_unread(StopKind::Kill).await;
                return Err(ProviderError::SessionStopped);
            }
            let Spawned {
                writer,
                events,
                profile_mcp_log,
                stop,
            } = spawned;
            let (connection, incoming) = Connection::start_with_signal(
                writer,
                events,
                EVENT_CAPACITY,
                self.config.flavor.stdout_signal,
            );
            state.clear_prompt_settlement();
            state.generation += 1;
            state.prompt_seq = 0;
            state.instruction_state = None;
            state.delivered_notes = None;
            state.abort_pending_superseded_settle();
            state.deliveries.clear();
            state.superseded_requests.clear();
            state.incomplete_turn_usage = false;
            state.mapper.reset_compaction();
            state.cleared_compaction_epoch = state.mapper.compaction_epoch();
            state.profile_mcp_log = profile_mcp_log.filter(|_| self.config.profile.is_some());
            let stopper = Stopper::new(stop);
            state.stopper = Some(stopper.clone());
            state.runtime = Some(Runtime {
                connection: connection.clone(),
                stopper,
                generation: state.generation,
            });
            (connection, incoming, state.generation)
        };
        drop(spawning);
        tokio::spawn(drive(Arc::downgrade(self), incoming, generation));
        Ok(connection)
    }

    /// `initialize`, `session/new` and the model (T3's `start`): returns the root session id.
    /// Startup metadata the agent sent for that session before its reply is applied then.
    /// `step` hears T3's check steps; `session_new` follows what became of `session/new`.
    async fn start_session(
        self: &Arc<Self>,
        connection: &Connection,
        step: &(dyn Fn(conn_provider::CheckStep) + Sync),
        session_new: Option<&std::sync::Mutex<SessionNew>>,
    ) -> Result<String, OpenError> {
        let record = |state: SessionNew| {
            if let Some(slot) = session_new {
                *crate::lock(slot) = state;
            }
        };
        let initialize = self.send_initialize(connection).await?;
        step(conn_provider::CheckStep::Initialized);
        self.authenticate(connection, &initialize).await?;
        record(SessionNew::Sent);
        let setup = setup_call_authenticating(
            connection,
            &initialize,
            self.config.auth_method.as_deref(),
            "session/new",
            self.session_setup_params(&initialize, None),
        )
        .await
        .map_err(|(operation, e)| call_failed(self.config.flavor, operation, e))?;
        let session_id = setup["sessionId"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| protocol_error("session/new returned no session id"))?
            .to_owned();
        record(SessionNew::Created(session_id.clone()));
        {
            let mut state = self.state.lock().await;
            state.session_id = Some(session_id.clone());
            state.mapper.set_root_session(&session_id);
            state.snapshot_enabled = supports_snapshots(&initialize);
            state.initialize = initialize;
            state.mapper.model_window = grok_window(&setup, &state.initialize, &self.config.model);
            state.setup = setup;
            let buffered = std::mem::take(&mut state.startup_updates);
            for params in buffered
                .iter()
                .filter(|p| p["sessionId"] == session_id.as_str())
            {
                self.root_update(&mut state, params);
            }
        }
        self.drain_events(false).await;
        step(conn_provider::CheckStep::Verifying);
        let model = self.config.model.clone();
        let effort = self.config.effort.clone();
        if let Err(err) = self
            .configure(connection, &model, effort.as_deref(), &[])
            .await
        {
            self.state.lock().await.session_id = None;
            return Err(err.into());
        }
        // T3's start commits only when no termination was recorded (Antigravity's sign-in
        // URL right behind the last reply).
        if let Some(failure) = connection.failure() {
            return Err(failure.into());
        }
        Ok(session_id)
    }

    /// Called with the transition permit, so two starts cannot create competing subprocesses.
    // An import or fork can change the active native conversation on this runtime.
    // Each prompt and resume must reselect its own thread under the transition permit.
    async fn ensure_active_thread(self: &Arc<Self>, thread: &ProviderThread) -> ProviderResult<()> {
        let native = acp_native_thread_id(thread)?;
        if thread.driver != self.config.flavor.driver
            || thread.provider_instance_id != self.config.instance_id
        {
            return Err(protocol_error(
                "The conversation belongs to another ACP provider instance",
            ));
        }
        self.restart_if_needed(native, false).await?;
        let state = self.state.lock().await;
        if state.closed {
            return Err(ProviderError::SessionStopped);
        }
        if state.session_id.as_deref() != Some(native) {
            let connection = state
                .runtime
                .as_ref()
                .ok_or(ProviderError::SessionStopped)?
                .connection
                .clone();
            let initialize = state.initialize.clone();
            drop(state);
            self.activate_running(&connection, &initialize, native, false)
                .await?;
        }
        Ok(())
    }

    /// A conversation from before per-thread app-data folders is still in the profile's shared
    /// folder: copies it into this session's folder (`antigravity_slot::migrate`). True when
    /// anything was copied. Only for a session whose app-data folder is a slot.
    async fn copy_legacy_conversation(&self, session_id: &str) -> bool {
        let (Some(slot), Some(profile)) = (&self.config.app_data, &self.config.profile) else {
            return false;
        };
        let legacy = profile.join(crate::antigravity_slot::LEGACY);
        if slot == &legacy {
            return false;
        }
        let (slot, id) = (slot.clone(), session_id.to_owned());
        match tokio::task::spawn_blocking(move || {
            crate::antigravity_slot::migrate(&legacy, &slot, &id)
        })
        .await
        {
            Ok(Ok(copied)) => copied,
            Ok(Err(error)) => {
                eprintln!(
                    "Could not copy the Antigravity conversation into its thread folder: {error}"
                );
                false
            }
            Err(_) => false,
        }
    }

    /// Activates `session_id` on the running agent. When a legacy conversation was copied into
    /// the slot just now, the agent started without it: it is restarted once first, so it
    /// boots with the conversation on disk (agy 1.5.25 also finds a file copied after boot;
    /// the restart keeps later releases that index at boot safe).
    async fn activate_running(
        self: &Arc<Self>,
        connection: &Connection,
        initialize: &Value,
        session_id: &str,
        for_snapshot: bool,
    ) -> ProviderResult<Option<Box<crate::snapshot::Snapshot>>> {
        if self.copy_legacy_conversation(session_id).await {
            self.end_runtime().await;
            self.state.lock().await.restart_required = true;
            return self.restart_if_needed(session_id, for_snapshot).await;
        }
        self.activate(connection, initialize, session_id, for_snapshot)
            .await
    }

    async fn restart_if_needed(
        self: &Arc<Self>,
        target: &str,
        for_snapshot: bool,
    ) -> ProviderResult<Option<Box<crate::snapshot::Snapshot>>> {
        let state = self.state.lock().await;
        if !state.restart_required {
            return Ok(None);
        }
        drop(state);
        // Before the boot, so the agent starts with the conversation on disk.
        self.copy_legacy_conversation(target).await;
        let connection = self.start_runtime().await?;
        let restored = async {
            let initialize = self.initialize(&connection).await?;
            let snapshot = self
                .activate(&connection, &initialize, target, for_snapshot)
                .await?;
            Ok::<_, ProviderError>((initialize, snapshot))
        }
        .await;
        let (initialize, snapshot) = match restored {
            Ok(restored) => restored,
            Err(e) => {
                self.end_runtime().await;
                return Err(e);
            }
        };
        let mut state = self.state.lock().await;
        state.snapshot_enabled = supports_snapshots(&initialize);
        state.initialize = initialize;
        state.restart_required = false;
        state.active_model = None;
        Ok(snapshot)
    }

    /// Activate the saved native conversation before publishing its thread or accepting input.
    async fn activate(
        self: &Arc<Self>,
        connection: &Connection,
        initialize: &Value,
        session_id: &str,
        for_snapshot: bool,
    ) -> ProviderResult<Option<Box<crate::snapshot::Snapshot>>> {
        let agent = &initialize["agentCapabilities"];
        let caps = &initialize["capabilities"]["session"];
        let method = if !for_snapshot
            && self.config.flavor.resume
            && (agent["sessionCapabilities"]["resume"].is_object() || caps["resume"].is_object())
        {
            "session/resume"
        } else if supports_snapshots(initialize) {
            "session/load"
        } else if for_snapshot {
            return Err(ProviderError::Unsupported {
                operation: "read_thread_snapshot",
            });
        } else {
            return Err(protocol_error(
                "The ACP agent did not advertise conversation loading or resumption",
            ));
        };
        let params = self.session_setup_params(initialize, Some(session_id));
        let (tx, mut rx) = tokio::sync::watch::channel(None);
        // A prompt may proceed after Grok stops emitting replay. An import needs the
        // load acknowledgement: a quiet interval is not the end of the transcript.
        let allow_idle = !for_snapshot
            && method == "session/load"
            && self.config.flavor.completion == Completion::XAiPromptComplete;
        let (epoch, generation) = {
            let mut state = self.state.lock().await;
            if state.mapper.has_turn()
                || state.closed
                || (for_snapshot && state.mapper.pending_background_work())
            {
                return Err(protocol_error(
                    "Cannot activate a saved ACP conversation while work is running or after close",
                ));
            }
            state.loading_snapshot = Some(crate::snapshot::Snapshot::for_load(for_snapshot));
            state.activation_epoch += 1;
            state.replay_activity = Some((session_id.to_owned(), tx));
            (state.activation_epoch, state.generation)
        };
        let idle = async {
            loop {
                let at = *rx.borrow_and_update();
                if let Some(at) = at {
                    tokio::select! {
                        () = tokio::time::sleep_until(at + Duration::from_secs(2)) => break,
                        changed = rx.changed() => if changed.is_err() { std::future::pending::<()>().await; },
                    }
                } else if rx.changed().await.is_err() {
                    std::future::pending::<()>().await;
                }
            }
        };
        let conn = connection.clone();
        let auth_initialize = initialize.clone();
        let auth_method = self.config.auth_method.clone();
        let mut reply = tokio::spawn(async move {
            setup_call_authenticating(
                &conn,
                &auth_initialize,
                auth_method.as_deref(),
                method,
                params,
            )
            .await
        });
        let result = tokio::select! {
            biased;
            result = &mut reply => Some(result.unwrap_or(Err((method, CallError::Closed)))),
            () = idle, if allow_idle => None,
        };
        connection.barrier().await;
        let mut state = self.state.lock().await;
        state.replay_activity = None;
        let mut loaded = state.loading_snapshot.take().unwrap_or_default();
        let uncached = loaded.take_uncached_read();
        let buffered = std::mem::take(&mut state.startup_updates);
        if state.closed || state.generation != generation {
            return Err(ProviderError::SessionStopped);
        }
        let completed_load = result.is_some() && method == "session/load";
        let setup = match result {
            Some(result) => result.map_err(|(operation, e)| match e {
                CallError::Closed => ProviderError::SessionStopped,
                other => failed(self.config.flavor, operation, &other),
            })?,
            None => {
                let weak = Arc::downgrade(self);
                let connection = connection.clone();
                tokio::spawn(async move {
                    let (Ok(Ok(setup)), Some(inner)) = (reply.await, weak.upgrade()) else {
                        return;
                    };
                    connection.barrier().await;
                    let mut state = inner.state.lock().await;
                    if state.closed
                        || state.activation_epoch != epoch
                        || state.generation != generation
                    {
                        return;
                    }
                    state.snapshot_needs_load = false;
                    // A streamed config/mode change or a local write is newer than this reply.
                    if let (Some(current), Some(late)) =
                        (state.setup.as_object_mut(), setup.as_object())
                    {
                        for (key, value) in late {
                            current.entry(key.clone()).or_insert_with(|| value.clone());
                        }
                    }
                    state.mapper.model_window =
                        grok_window(&state.setup, &state.initialize, &inner.config.model);
                });
                json!({})
            }
        };
        if state.session_id.as_deref() != Some(session_id) {
            state.instruction_state = None;
            state.delivered_notes = None;
            state.delivered_context.clear();
            state.commands = None;
            state.previous_mode = None;
        }
        if method == "session/load" || state.session_id.as_deref() != Some(session_id) {
            state.snapshot = loaded;
            // Native resume selects a conversation without replaying its existing messages.
            state.snapshot_needs_load = !completed_load;
        }
        state.session_id = Some(session_id.to_owned());
        state.resumed_session_awaiting_first_prompt =
            (method == "session/resume").then(|| session_id.to_owned());
        state.mapper.set_root_session(session_id);
        state.mapper.model_window = grok_window(&setup, initialize, &self.config.model);
        state.setup = setup;
        for params in buffered.iter().filter(|p| p["sessionId"] == session_id) {
            self.root_update(&mut state, params);
        }
        state.active_model = None;
        drop(state);
        self.drain_events(false).await;
        Ok(uncached)
    }

    /// Opens a fresh `session/new` on the existing live `Connection` without killing the child
    /// process (keeping any dev servers the agent started alive). Falls back to restarting the
    /// runtime only when `restart_required` is set, no runtime is live, or the runtime belongs to
    /// another thread.
    async fn start_fresh_session(self: &Arc<Self>, thread_id: &str) -> ProviderResult<String> {
        let live = {
            let state = self.state.lock().await;
            if state.closed {
                return Err(ProviderError::SessionStopped);
            }
            if state.mapper.has_turn() {
                return Err(protocol_error(
                    "Cannot start a fresh ACP session while a turn is active",
                ));
            }
            let same_thread = state
                .app_thread
                .as_deref()
                .is_none_or(|current| current == thread_id);
            if !state.restart_required
                && same_thread
                && let Some(runtime) = &state.runtime
            {
                Some((
                    runtime.connection.clone(),
                    state.initialize.clone(),
                    state.generation,
                ))
            } else {
                None
            }
        };
        let Some((connection, initialize, generation)) = live else {
            self.restart_runtime().await?;
            let mut state = self.state.lock().await;
            if state.closed {
                return Err(ProviderError::SessionStopped);
            }
            let Some(runtime) = &state.runtime else {
                return Err(ProviderError::SessionStopped);
            };
            let connection = runtime.connection.clone();
            let initialize = state.initialize.clone();
            let generation = state.generation;
            state.app_thread = Some(thread_id.to_owned());
            drop(state);
            return self
                .create_session_on_connection(&connection, &initialize, generation, thread_id)
                .await;
        };
        self.create_session_on_connection(&connection, &initialize, generation, thread_id)
            .await
    }

    async fn create_session_on_connection(
        self: &Arc<Self>,
        connection: &Connection,
        initialize: &Value,
        generation: u64,
        thread_id: &str,
    ) -> ProviderResult<String> {
        let params = self.session_setup_params(initialize, None);
        let setup = connection
            .call("session/new", params)
            .await
            .map_err(|e| match e {
                CallError::Closed => ProviderError::SessionStopped,
                other => failed(self.config.flavor, "session/new", &other),
            })?;
        let Some(session_id) = setup["sessionId"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
        else {
            return Err(protocol_error("ACP session/new did not return a sessionId"));
        };
        let cancelled_requests = {
            let mut state = self.state.lock().await;
            if state.closed || state.generation != generation {
                return Err(ProviderError::SessionStopped);
            }
            state.session_id = Some(session_id.clone());
            state.resumed_session_awaiting_first_prompt = None;
            state.mapper.set_root_session(&session_id);
            state.mapper.model_window = grok_window(&setup, &state.initialize, &self.config.model);
            state.setup = setup;
            state.active_model = None;
            state.instruction_state = None;
            state.delivered_notes = None;
            state.delivered_context.clear();
            state.commands = None;
            state.previous_mode = None;
            state.snapshot = Default::default();
            state.snapshot_needs_load = false;
            state.app_thread = Some(thread_id.to_owned());
            std::mem::take(&mut state.detached_requests)
        };
        for (id, _) in cancelled_requests {
            connection
                .reply(&id, json!({"outcome": {"outcome": "cancelled"}}).into())
                .await;
        }
        self.drain_events(false).await;
        Ok(session_id)
    }

    async fn restart_runtime(self: &Arc<Self>) -> ProviderResult<()> {
        self.end_runtime().await;
        let connection = self.start_runtime().await?;
        let initialize = match self.initialize(&connection).await {
            Ok(init) => init,
            Err(e) => {
                self.end_runtime().await;
                return Err(e);
            }
        };
        let mut state = self.state.lock().await;
        if state.closed {
            drop(state);
            self.end_runtime().await;
            return Err(ProviderError::SessionStopped);
        }
        state.snapshot_enabled = supports_snapshots(&initialize);
        state.initialize = initialize;
        state.restart_required = false;
        state.active_model = None;
        Ok(())
    }

    /// Ends the current runtime as a close does, and keeps the session: a failed restart
    /// leaves no agent, no `run-*` folder and (on Linux) no process tree behind. The driver
    /// ignores its exit; when it is ending the agent already, this waits for it.
    async fn end_runtime(&self) {
        let stopper = {
            let mut state = self.state.lock().await;
            state.pending_steer.take();
            state.queued_steers.clear();
            state.mapper.clear_steer_hold();
            state.initial_prompt.clear();
            state.echo_state.reset();
            state.echo_message_id = None;
            state.trailing_echo_blocks.clear();
            state.abort_pending_superseded_settle();
            state.deliveries.clear();
            state.superseded_requests.clear();
            state.incomplete_turn_usage = false;
            state.clear_prompt_settlement();
            state.generation += 1;
            state.runtime = None;
            state.stopper.clone()
        };
        if let Some(stopper) = stopper {
            stopper.stop(StopKind::Kill).await;
        }
    }

    fn finish_superseded_prompt(
        &self,
        state: &mut State<DynEnv>,
        request_id: i64,
        result: &Result<Value, CallError>,
    ) {
        let delivery = state.take_delivery(Some(request_id));
        let Ok(reply) = result else {
            state.incomplete_turn_usage = true;
            return;
        };
        let reason = reply["stopReason"].as_str().unwrap_or("end_turn");
        if reason == "cancelled" || reason == "refusal" || reason == "error" {
            state.incomplete_turn_usage = true;
            return;
        }
        if self.config.flavor.driver == "antigravity" {
            if let Some(usage) = reply.get("usage")
                && usage["inputTokens"].as_u64().is_some()
                && usage["outputTokens"].as_u64().is_some()
            {
                state.mapper.record_prompt_usage(usage);
            } else {
                state.incomplete_turn_usage = true;
            }
        }
        if let Some(delivery) = delivery {
            state.commit_delivery(delivery);
        }
    }

    fn accept_steer(
        self: &Arc<Self>,
        state: &mut State<DynEnv>,
        mut steer: PendingSteer,
        spawn_next: bool,
    ) {
        if let Some((prev_id, prev_result)) = steer.previous_reply.take() {
            self.finish_superseded_prompt(state, prev_id, &prev_result);
        } else if state.active_prompt.is_some()
            && let Some(prev_id) = state.prompt_request
            && prev_id != steer.request
            && !state.superseded_requests.contains(&prev_id)
        {
            state.superseded_requests.push(prev_id);
        }
        let incomplete_usage = state.incomplete_turn_usage || !state.superseded_requests.is_empty();
        state.mapper.set_incomplete_usage(incomplete_usage);
        state.prompt_request = Some(steer.request);
        state.retry_prompt = None;
        state.initial_prompt.clear();
        state.echo_state.reset();
        state.echo_message_id = None;
        state.mapper.resume_deferred_turn();
        state.active_prompt = Some((state.generation, String::new()));
        state.set_delivery(steer.request, std::mem::take(&mut steer.delivery));
        self.arm_inactivity(state);
        if let Some(accepted) = steer.accepted.take() {
            let _ = accepted.send(Ok(()));
        }
        if spawn_next
            && !state.queued_steers.is_empty()
            && !state.closed
            && !state.mapper.turn_interrupted()
        {
            self.spawn_next_queued_steer(state.generation, None);
        }
    }

    fn spawn_next_queued_steer(
        self: &Arc<Self>,
        generation: u64,
        previous_reply: Option<(i64, Result<Value, CallError>)>,
    ) {
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            let Some(inner) = weak.upgrade() else { return };
            let mut state = inner.state.lock().await;
            if state.closed
                || state.generation != generation
                || state.pending_steer.is_some()
                || state.mapper.turn_interrupted()
                || !state.mapper.has_turn()
                || state.pending_superseded_settle.is_some()
            {
                return;
            }
            let Some(next) = state.queued_steers.pop_front() else {
                return;
            };
            let Some(connection) = state.runtime.as_ref().map(|r| r.connection.clone()) else {
                return;
            };
            if let Some(request) = connection.send("session/prompt", next.params.clone()).await {
                state.echo_state.reset();
                state.echo_message_id = None;
                state.last_progress = tokio::time::Instant::now();
                state.mapper.hold_for_steer();
                state.pending_steer = Some(PendingSteer {
                    request,
                    message_id: next.message_id,
                    params: next.params,
                    echoes: next.echoes,
                    delivery: next.delivery,
                    accepted: None,
                    previous_reply,
                    retry_timer: None,
                    busy_deadline: None,
                });
            }
        });
    }

    /// One `session/update` of the root session: its config options and commands, then the
    /// mapper. Purely synchronous under `state`; callers drain events after dropping `state`.
    fn root_update(self: &Arc<Self>, state: &mut State<DynEnv>, params: &Value) {
        // `ConfigOptionsUpdated` and `AvailableCommandsUpdated`: the session's options follow
        // the agent, and the observer hears both.
        let update = &params["update"];
        let kind = update["sessionUpdate"].as_str().unwrap_or("");
        if kind == "user_message_chunk"
            && update["content"]["type"] == "text"
            && let Some(echo) = update["content"]["text"].as_str()
        {
            let message_id = update["messageId"].as_str();
            if message_id.is_some() && state.echo_message_id.as_deref() != message_id {
                state.echo_state.reset();
                state.echo_message_id = message_id.map(str::to_owned);
            }
            if !matches!(
                state.initial_prompt,
                InitialPrompt::Pending { retrying: true, .. }
            ) {
                if state
                    .initial_prompt
                    .advance_echo(echo, &mut state.echo_state)
                {
                    state.initial_prompt.mark_ready();
                    state.retry_prompt = None;
                    state.echo_message_id = None;
                } else if state.echo_state.is_fresh()
                    && let Some(pos) = state.trailing_echo_blocks.iter().position(|b| b == echo)
                {
                    // Consume a known trailing block (e.g. `<runtime_info>`) from the initial
                    // prompt without transitioning the matcher into `Rejected`.
                    state.trailing_echo_blocks.remove(pos);
                } else if let Some(steer) = state.pending_steer.as_ref()
                    && state.echo_state.advance(&steer.echoes, echo)
                    && let Some(steer) = state.pending_steer.take()
                {
                    state.echo_message_id = None;
                    self.accept_steer(state, steer, true);
                }
            }
        } else if kind != "user_message_chunk" && !is_echo_sideband_update(kind) {
            state.echo_state.reset();
            state.echo_message_id = None;
        }
        if matches!(
            kind,
            "agent_message_chunk"
                | "agent_thought_chunk"
                | "agent_message"
                | "agent_thought"
                | "tool_call"
                | "tool_call_update"
                | "plan"
                | "plan_update"
                | "compaction_update"
                | "usage_update"
        ) {
            state.last_progress = tokio::time::Instant::now();
        }
        if kind == "current_mode_update" {
            state.setup["modes"]["currentModeId"] = update["currentModeId"].clone();
        }
        if kind == "config_option_update"
            && let Some(options) = update.get("configOptions").filter(|o| o.is_array())
        {
            state.setup["configOptions"] = options.clone();
            state.config_updates += 1;
            self.observe(state, HeldUpdate::ConfigOptions(options.clone()));
        }
        if kind == "available_commands_update"
            && let Some(commands) = update.get("availableCommands").filter(|c| c.is_array())
        {
            state.commands = commands.as_array().map(|a| {
                a.iter()
                    .filter_map(|c| c["name"].as_str().map(str::to_owned))
                    .collect()
            });
            state.mapper.native_goals = self.config.flavor.driver == crate::antigravity::DRIVER
                && state
                    .commands
                    .as_ref()
                    .is_some_and(|c| c.iter().any(|n| n == "goal"));
            self.command_updates.notify_waiters();
            self.observe(state, HeldUpdate::AvailableCommands(commands.clone()));
        }
        if state.initial_prompt.is_retrying() {
            // The initial prompt was rejected as busy and is awaiting retry; draining turn-owned
            // updates belong to the prior prompt and must not be attributed to this retrying turn.
            if kind == "compaction_update"
                && update["status"] == "completed"
                && let Some(id) = update["compactionId"].as_str()
            {
                let session_id = params["sessionId"].as_str().unwrap_or("");
                state
                    .mapper
                    .mark_compacted(Some(&format!("{session_id}\u{0}{id}")));
            }
            if let Some(outs) = state.mapper.detached_tool_update(params) {
                let _ = self.queue_outs(state, outs, self.can_flush_interrupt_outs());
                return;
            }
            if matches!(kind, "usage_update" | "session_info_update") {
                let (outs, _) = state.mapper.session_update_with_activity(params);
                let _ = self.queue_outs(state, outs, self.can_flush_interrupt_outs());
            }
            return;
        }
        let (outs, turn_execution) = state.mapper.session_update_with_activity(params);
        if kind == "compaction_update" || turn_execution {
            state.retry_prompt = None;
        }
        if turn_execution {
            if state.initial_prompt.is_awaiting_evidence() {
                state.initial_prompt.mark_ready();
            } else if state.steer_evidence(kind != "tool_call_update")
                && let Some(steer) = state.pending_steer.take()
            {
                self.accept_steer(state, steer, true);
            }
        }
        let _ = self.queue_outs(state, outs, self.can_flush_interrupt_outs());
    }

    async fn configure_mode(&self, connection: &Connection, policy: &Value) -> ProviderResult<()> {
        if self.config.flavor.driver != "antigravity" {
            return Ok(());
        }
        let mut state = self.state.lock().await;
        let config = state.setup["configOptions"]
            .as_array()
            .and_then(|o| {
                o.iter()
                    .find(|o| o["category"] == "mode" && o["type"] == "select")
            })
            .cloned();
        let modes = &state.setup["modes"];
        let current = config
            .as_ref()
            .and_then(|o| o["currentValue"].as_str())
            .or_else(|| modes["currentModeId"].as_str())
            .unwrap_or("default")
            .to_owned();
        let mut available = Vec::new();
        if let Some(opts) = config.as_ref().and_then(|c| c["options"].as_array()) {
            for opt in opts {
                if let Some(v) = opt["value"].as_str() {
                    available.push(v.to_owned())
                } else if let Some(group) = opt["options"].as_array() {
                    available.extend(
                        group
                            .iter()
                            .filter_map(|c| c["value"].as_str().map(str::to_owned)),
                    );
                }
            }
        } else if let Some(opts) = modes["availableModes"].as_array() {
            available.extend(
                opts.iter()
                    .filter_map(|c| c["id"].as_str().map(str::to_owned)),
            );
        }
        let plan = policy["interactionMode"] == "plan";
        let desired = if plan {
            let Some(id) = available
                .iter()
                .find(|id| id.eq_ignore_ascii_case("plan") || id.eq_ignore_ascii_case("architect"))
            else {
                return Ok(());
            };
            if *id != current && state.previous_mode.is_none() {
                state.previous_mode = Some(current.clone());
            }
            id.clone()
        } else if policy["runtimeMode"] == "auto" && available.iter().any(|s| s == "auto") {
            "auto".to_owned()
        } else if let Some(previous) = &state.previous_mode {
            previous.clone()
        } else if current == "auto" || current == "plan" {
            "default".to_owned()
        } else {
            return Ok(());
        };
        if desired == current || !available.contains(&desired) {
            return Ok(());
        }
        let id = state
            .session_id
            .clone()
            .ok_or(ProviderError::SessionStopped)?;
        let config_id = config
            .as_ref()
            .and_then(|v| v["id"].as_str())
            .map(str::to_owned);
        drop(state);
        let (method, params) = if let Some(key) = config_id.as_deref() {
            (
                "session/set_config_option",
                obj()
                    .with("sessionId", id)
                    .with("configId", key)
                    .with("value", desired.clone()),
            )
        } else {
            (
                "session/set_mode",
                obj().with("sessionId", id).with("modeId", desired.clone()),
            )
        };
        let reply = connection
            .setup_call(method, params)
            .await
            .map_err(|e| failed(self.config.flavor, method, &e))?;
        let mut state = self.state.lock().await;
        if reply["configOptions"].is_array() {
            state.setup["configOptions"] = reply["configOptions"].clone();
        } else if let Some(key) = config_id
            && let Some(opts) = state.setup["configOptions"].as_array_mut()
            && let Some(opt) = opts.iter_mut().find(|v| v["id"] == key)
        {
            opt["currentValue"] = json!(desired);
        }
        if state.setup["modes"].is_object() {
            state.setup["modes"]["currentModeId"] = json!(desired);
        }
        if !plan {
            state.previous_mode = None;
        }
        Ok(())
    }

    /// `initialize`, as `AcpSessionRuntime.initializeOnce` and effect-acp's negotiating
    /// request send it: the v2 fields, then the v1 ones.
    async fn initialize(&self, connection: &Connection) -> ProviderResult<Value> {
        let initialize = self.send_initialize(connection).await?;
        self.authenticate(connection, &initialize).await?;
        Ok(initialize)
    }

    /// The `initialize` request alone (T3's `runtime.initialize()`).
    async fn send_initialize(&self, connection: &Connection) -> Result<Value, OpenError> {
        let flavor = self.config.flavor;
        let (name, version) = match flavor.client_info {
            Some(info) => info(),
            None => ("t3-code".to_owned(), self.config.client_version.clone()),
        };
        let params = initialize_params(flavor, &name, &version, true);
        let initialize = connection
            .setup_call("initialize", params)
            .await
            .map_err(|e| call_failed(flavor, "initialize", e))?;
        if flavor.driver == crate::antigravity::DRIVER
            && let Some(detail) = crate::antigravity::refused_runtime(&initialize)
        {
            return Err(OpenError::Other(ProviderError::Failed {
                operation: "initialize",
                detail,
            }));
        }
        Ok(initialize)
    }

    /// The eager `authenticate` that T3's `start` sends first, for a flavor that wants it.
    async fn authenticate(
        &self,
        connection: &Connection,
        initialize: &Value,
    ) -> Result<(), OpenError> {
        if !self.config.flavor.authenticate_eagerly {
            return Ok(());
        }
        // The configured method is authoritative: Antigravity accepts methods it does not
        // list. effect-acp names it by the protocol generation of the reply's shape.
        let method = if initialize.get("info").is_some() {
            "auth/login"
        } else {
            "authenticate"
        };
        connection
            .setup_call(
                method,
                obj().with(
                    "methodId",
                    self.config.auth_method.clone().unwrap_or_default(),
                ),
            )
            .await
            .map(drop)
            .map_err(|e| call_failed(self.config.flavor, "authenticate", e))
    }

    /// Ends the agent of a session that did not open, and waits until it is gone and its
    /// files are removed, also when it exited first and the drive task is ending it.
    async fn stop_runtime(&self) {
        {
            let mut state = self.state.lock().await;
            state.closed = true;
            state.events = None;
        }
        self.stop_cancelled_spawn().await;
        self.end_runtime().await;
    }

    /// Waits until a start in flight has installed or stopped its agent, and stops the agent
    /// of a start that was cancelled while its spawn ran.
    async fn stop_cancelled_spawn(&self) {
        let task = self.spawning.lock().await.take();
        if let Some(task) = task
            && let Ok(Ok(spawned)) = task.await
        {
            spawned.stop_unread(StopKind::Kill).await;
        }
    }

    /// `configureSession`'s model part: switch the session's model (and Grok's reasoning
    /// effort) when the flavor says so. A rejected effort is dropped and the switch sent
    /// again without it, as T3 does. A config-option flavor then applies the chosen
    /// thinking level from `options` (the selection's).
    async fn configure(
        &self,
        connection: &Connection,
        model: &str,
        effort: Option<&str>,
        options: &[Value],
    ) -> ProviderResult<()> {
        let key = format!("{model}\u{0}{}", effort.unwrap_or(""));
        if self.config.flavor.model_switch == ModelSwitch::ConfigOption {
            self.configure_option(connection, model, key).await?;
            return self.configure_thinking(connection, options).await;
        }
        let (session_id, switch, current) = {
            let state = self.state.lock().await;
            if state.active_model.as_deref() == Some(key.as_str()) {
                return Ok(());
            }
            let switch =
                (self.config.flavor.select_model)(&state.setup, &state.initialize, model, effort);
            let current = state.setup["models"]["currentModelId"]
                .as_str()
                .map(str::to_owned);
            (
                state.session_id.clone().unwrap_or_default(),
                switch,
                current,
            )
        };
        let mut sent = None;
        if let Some((model_id, effort)) = &switch {
            let call = |effort: Option<&String>| {
                let meta = effort.map(|e| obj().with("reasoningEffort", e.clone()));
                connection.setup_call(
                    "session/set_model",
                    obj()
                        .with("sessionId", session_id.clone())
                        .with("modelId", model_id.clone())
                        .with_opt("_meta", meta),
                )
            };
            match call(effort.as_ref()).await {
                Ok(_) => sent = Some(model_id.clone()),
                Err(CallError::Rpc(_)) if effort.is_some() => {
                    // `skipEffort`, then the selection without it.
                    let retry = crate::grok::apply_selection(current.as_deref(), model, None);
                    if let Some((model_id, _)) = retry {
                        let meta: Option<J> = None;
                        connection
                            .setup_call(
                                "session/set_model",
                                obj()
                                    .with("sessionId", session_id.clone())
                                    .with("modelId", model_id.clone())
                                    .with_opt("_meta", meta),
                            )
                            .await
                            .map_err(|e| failed(self.config.flavor, "session/set_model", &e))?;
                        sent = Some(model_id);
                    }
                }
                Err(e) => return Err(failed(self.config.flavor, "session/set_model", &e)),
            }
        }
        let mut state = self.state.lock().await;
        if let Some(model_id) = sent {
            state.setup["models"]["currentModelId"] = json!(model_id);
        }
        state.mapper.model_window = grok_window(&state.setup, &state.initialize, model);
        state.active_model = Some(key);
        Ok(())
    }

    /// The model through the session's `model` config option (`applyAntigravityAcpModelSelection`,
    /// `runtime.setModel` / `setConfigOption`).
    async fn configure_option(
        &self,
        connection: &Connection,
        model: &str,
        key: String,
    ) -> ProviderResult<()> {
        let (session_id, switch, before) = {
            let state = self.state.lock().await;
            if state.active_model.as_deref() == Some(key.as_str()) {
                return Ok(());
            }
            (
                state.session_id.clone().unwrap_or_default(),
                crate::antigravity::model_switch(
                    &state.setup,
                    model,
                    self.config.default_model.as_deref(),
                ),
                state.config_updates,
            )
        };
        let switch = switch.map_err(|detail| ProviderError::Failed {
            operation: "session/set_config_option",
            detail,
        })?;
        if let Some((config_id, value)) = switch {
            let reply = connection
                .setup_call(
                    "session/set_config_option",
                    obj()
                        .with("sessionId", session_id)
                        .with("configId", config_id.clone())
                        .with("value", value.clone()),
                )
                .await
                .map_err(|e| failed(self.config.flavor, "session/set_config_option", &e))?;
            let mut state = self.state.lock().await;
            self.apply_config_reply(&mut state, before, &config_id, &value, &reply);
        }
        self.state.lock().await.active_model = Some(key);
        Ok(())
    }

    /// The chosen thinking level, after the model: T3 writes each chosen option the live
    /// session offers, and skips a value the agent rejects as invalid (`-32602`, or `-32002`
    /// from agy 1.5.23 for the unknown session it used to report as `-32602`).
    async fn configure_thinking(
        &self,
        connection: &Connection,
        options: &[Value],
    ) -> ProviderResult<()> {
        let (session_id, write, before) = {
            let state = self.state.lock().await;
            (
                state.session_id.clone().unwrap_or_default(),
                crate::antigravity::thinking_write(&state.setup["configOptions"], options),
                state.config_updates,
            )
        };
        let Some((config_id, value)) = write else {
            return Ok(());
        };
        let params = obj()
            .with("sessionId", session_id)
            .with("configId", config_id.clone())
            .with("value", value.clone());
        match connection
            .setup_call("session/set_config_option", params)
            .await
        {
            Ok(reply) => {
                let mut state = self.state.lock().await;
                self.apply_config_reply(&mut state, before, &config_id, &value, &reply);
                Ok(())
            }
            Err(CallError::Rpc(error)) if error.is_invalid_params_or_unknown_session() => Ok(()),
            Err(e) => Err(failed(self.config.flavor, "session/set_config_option", &e)),
        }
    }

    /// A `session/set_config_option` reply: its options, or the value written, unless the
    /// agent pushed an update while the write was in flight; that update is newer (T3's
    /// `configOptionUpdates` check). The observer hears the options it applied.
    fn apply_config_reply(
        &self,
        state: &mut State<DynEnv>,
        before: u64,
        config_id: &str,
        value: &str,
        reply: &Value,
    ) {
        if state.config_updates != before {
            return;
        }
        match reply.get("configOptions") {
            Some(options) if options.is_array() => {
                state.setup["configOptions"] = options.clone();
            }
            _ => crate::antigravity::set_current(&mut state.setup, config_id, value),
        }
        let options = state.setup["configOptions"].clone();
        self.observe(state, HeldUpdate::ConfigOptions(options));
    }

    /// Tells the observer about `update`, or holds it until the session is published.
    fn observe(&self, state: &mut State<DynEnv>, update: HeldUpdate) {
        let Some(observer) = &self.config.observer else {
            return;
        };
        match &mut state.held_updates {
            Some(held) => {
                held.retain(|h| std::mem::discriminant(h) != std::mem::discriminant(&update));
                held.push(update);
            }
            None => notify_observer(observer, &update),
        }
    }

    /// `session/new` (or load) params: `cwd`, then `mcpServers` (`sessionMcpServers`).
    fn session_setup_params(&self, initialize: &Value, load: Option<&str>) -> J {
        let params = match load {
            Some(session_id) => obj().with("sessionId", session_id),
            None => obj(),
        };
        let setup = self.config.flavor.session_setup;
        let directories = setup
            .filter(|s| s.attachments_directory)
            .and(self.config.attachments_dir.as_ref())
            .map(|dir| J::Arr(vec![J::from(dir.display().to_string())]));
        // T3 #51858: agy keeps both copies of a same-named server and renames the second
        // `<name>_<hash>`, so drop servers the profile's own config already loads.
        let profile_mcp: std::collections::HashSet<String> =
            if self.config.flavor.driver == "antigravity" {
                self.config
                    .profile
                    .as_deref()
                    .map(crate::antigravity::profile_mcp_servers)
                    .unwrap_or_default()
                    .into_iter()
                    .collect()
            } else {
                std::collections::HashSet::new()
            };
        let filtered_mcp: Vec<McpServer>;
        let mcp_servers = if profile_mcp.is_empty() {
            self.config.mcp_servers.as_slice()
        } else {
            filtered_mcp = self
                .config
                .mcp_servers
                .iter()
                .filter(|server| !profile_mcp.contains(&server.name))
                .cloned()
                .collect();
            filtered_mcp.as_slice()
        };
        params
            .with("cwd", self.config.cwd.clone())
            .with_opt("additionalDirectories", directories)
            .with(
                "mcpServers",
                J::Arr(self.session_mcp_servers(initialize, mcp_servers)),
            )
            .with_opt(
                "_meta",
                setup.and_then(|s| (s.meta)(initialize, mcp_servers)),
            )
    }

    /// `sessionMcpServers` over `acpMcpContext`: the HTTP entry when the agent offers HTTP
    /// and the flavor sets `mcpOverHttp`; otherwise the stdio bridge, which every ACP agent
    /// must accept. T3's `acp` entry (MCP over ACP) is not built: an agent that offers `acp`
    /// gets the same as one that does not (no built flavor offers it).
    fn session_mcp_servers(&self, initialize: &Value, servers: &[McpServer]) -> Vec<J> {
        mcp_entries(
            self.config.flavor,
            servers,
            &self.config.self_command,
            initialize,
        )
    }

    /// `resolvePromptParts`' image blocks: each native image attachment read from the
    /// attachments folder, as `{type: image, data, mimeType}` after the text.
    async fn attachment_text(&self, text: &str, attachments: &[Value]) -> ProviderResult<String> {
        if attachments.is_empty() {
            return Ok(text.to_owned());
        }
        let (text, files, dir) = (
            text.to_owned(),
            attachments.to_vec(),
            self.config.attachments_dir.clone(),
        );
        tokio::task::spawn_blocking(move || {
            conn_provider_support::attachments::prompt_text(&text, &files, dir.as_deref())
        })
        .await
        .map_err(|_| protocol_error("attachment paths"))
    }

    async fn image_blocks(&self, attachments: &[Value]) -> ProviderResult<Vec<J>> {
        use conn_provider_support::attachments::{is_native_image, saved_path};
        if self.config.flavor.driver == "antigravity" {
            let state = self.state.lock().await;
            let caps = state.initialize["agentCapabilities"]["promptCapabilities"].clone();
            drop(state);
            let dir = self.config.attachments_dir.clone();
            let attachments = attachments.to_vec();
            return tokio::task::spawn_blocking(move || {
                crate::antigravity::attachment_blocks(&attachments, dir.as_deref(), &caps)
            })
            .await
            .map_err(|_| protocol_error("Could not read Antigravity attachments"))?
            .map_err(protocol_error);
        }
        let mut blocks = Vec::new();
        for attachment in attachments.iter().filter(|a| is_native_image(a)) {
            let id = attachment["id"].as_str().unwrap_or("").to_owned();
            let Some(path) = saved_path(self.config.attachments_dir.as_deref(), attachment) else {
                return Err(protocol_error(format!("Invalid attachment id '{id}'")));
            };
            let bytes = tokio::task::spawn_blocking(move || std::fs::read(path))
                .await
                .ok()
                .and_then(Result::ok)
                .ok_or_else(|| protocol_error(format!("Failed to read attachment '{id}'")))?;
            let mime = conn_provider_support::attachments::image_mime_type_from_bytes(&bytes)
                .unwrap_or_else(|| attachment["mimeType"].as_str().unwrap_or(""));
            blocks.push(
                obj()
                    .with("type", "image")
                    .with("data", conn_support::base64::encode(&bytes))
                    .with("mimeType", mime.to_owned()),
            );
        }
        Ok(blocks)
    }

    fn has_t3_mcp(&self) -> bool {
        self.config.mcp_servers.iter().any(|s| s.name == "conn")
    }

    fn can_flush_interrupt_outs(&self) -> bool {
        self.interrupt_sending
            .load(std::sync::atomic::Ordering::Acquire)
            == 0
    }

    /// Synchronously queues `Out::Event`s onto `state.pending_events` in exact FIFO order, updates
    /// turn/background state, arms timers/flushes, and returns any `Out::Reply` wire replies to
    /// send after releasing `state`. Never awaits while holding `state`.
    fn queue_outs(
        self: &Arc<Self>,
        state: &mut State<DynEnv>,
        outs: Vec<Out>,
        flush_interrupt_outs: bool,
    ) -> Vec<(RequestId, J)> {
        let outs = if (flush_interrupt_outs || !state.mapper.has_turn())
            && !state.pending_interrupt_outs.is_empty()
        {
            let mut combined = std::mem::take(&mut state.pending_interrupt_outs);
            combined.extend(outs);
            combined
        } else {
            outs
        };
        if !state.mapper.has_turn() {
            state.pending_steer.take();
            state.queued_steers.clear();
            state.retry_prompt = None;
            state.prompt_texts.clear();
            state.echo_state.reset();
            state.echo_message_id = None;
            state.trailing_echo_blocks.clear();
            state.abort_pending_superseded_settle();
            state.deliveries.clear();
            state.superseded_requests.clear();
            state.incomplete_turn_usage = false;
            state.initial_prompt.clear();
            state.queue_steers = false;
        }
        self.pending_background.store(
            state.mapper.pending_background_work(),
            std::sync::atomic::Ordering::Release,
        );
        let mut replies = Vec::new();
        let mut arm = false;
        let mut arm_subagent = false;
        for out in outs {
            match out {
                Out::Event(event) => {
                    if state.snapshot_enabled
                        && let ProviderEvent::MessageUpdated { message } = &event
                    {
                        state.snapshot.remember(message);
                    }
                    if state.events.is_some() {
                        state.pending_events.push_back(event);
                    }
                }
                Out::Reply { id, result } => replies.push((id, result)),
                Out::ScheduleFlush => arm = true,
                Out::ScheduleSubagentFlush => arm_subagent = true,
                Out::Timer(timer) => self.run_timer(timer),
            }
        }
        // `None` (replays) holds both flushes, as T3's paused test clock does.
        let Some(interval) = self.config.flush_interval else {
            return replies;
        };
        if arm_subagent && state.subagent_flush_timer.is_none() && !state.closed {
            let weak = Arc::downgrade(self);
            state.subagent_flush_timer = Some(tokio::spawn(async move {
                tokio::time::sleep(SUBAGENT_FLUSH_INTERVAL).await;
                let Some(inner) = weak.upgrade() else { return };
                {
                    let mut state = inner.state.lock().await;
                    state.subagent_flush_timer = None;
                    if state.closed {
                        return;
                    }
                    let outs = state.mapper.flush_subagent_text();
                    let _ = inner.queue_outs(&mut state, outs, inner.can_flush_interrupt_outs());
                }
                inner.drain_events(false).await;
            }));
        }
        if arm && state.flush_timer.is_none() && !state.closed {
            let weak = Arc::downgrade(self);
            state.flush_timer = Some(tokio::spawn(async move {
                tokio::time::sleep(interval).await;
                let Some(inner) = weak.upgrade() else { return };
                {
                    let mut state = inner.state.lock().await;
                    state.flush_timer = None;
                    if state.closed {
                        return;
                    }
                    // A flush emits text only; it schedules nothing.
                    let outs = state.mapper.flush_text();
                    let _ = inner.queue_outs(&mut state, outs, inner.can_flush_interrupt_outs());
                }
                inner.drain_events(false).await;
            }));
        }
        replies
    }

    /// Drains `state.pending_events` into `state.events` in strict FIFO order without ever
    /// holding `state` across `tx.reserve().await`.
    ///
    /// Cancel-safe: an event is popped from `state.pending_events` only *after* a channel permit
    /// has been reserved, and `permit.send(event)` is synchronous, so aborting/dropping a caller
    /// mid-drain can never lose an event.
    ///
    /// When `clear_sender_when_empty` is `true` (used by `close()`), `state.events` is cleared
    /// atomically in the same `state` critical section that observes `pending_events.is_empty()`.
    ///
    /// Strict one-way lock order: ALWAYS `event_drain_lock -> state`.
    async fn drain_events(&self, clear_sender_when_empty: bool) {
        let _drain_guard = self.event_drain_lock.lock().await;
        loop {
            let tx = {
                let mut state = self.state.lock().await;
                if state.pending_events.is_empty() {
                    if clear_sender_when_empty {
                        state.events = None;
                    }
                    return;
                }
                match state.events.clone() {
                    Some(tx) => tx,
                    None => {
                        state.pending_events.clear();
                        return;
                    }
                }
            };
            let Ok(permit) = tx.reserve().await else {
                let mut state = self.state.lock().await;
                state.events = None;
                state.pending_events.clear();
                return;
            };
            let mut state = self.state.lock().await;
            if state.events.is_none() {
                state.pending_events.clear();
                return;
            }
            if let Some(event) = state.pending_events.pop_front() {
                permit.send(event);
            }
        }
    }

    /// Queues `outs` under `state`, drops `state`, sends any wire replies, and drains queued
    /// events without holding `state` across wire or event-channel awaits.
    async fn deliver_and_unlock(
        self: &Arc<Self>,
        mut state: tokio::sync::MutexGuard<'_, State<DynEnv>>,
        outs: Vec<Out>,
    ) {
        let replies = self.queue_outs(&mut state, outs, self.can_flush_interrupt_outs());
        let connection = (!replies.is_empty())
            .then(|| state.runtime.as_ref().map(|r| r.connection.clone()))
            .flatten();
        drop(state);
        if let Some(connection) = connection {
            for (id, result) in replies {
                connection.reply(&id, result).await;
            }
        }
        self.drain_events(false).await;
    }

    /// Runs a mapper timer; when it fires, the mapper decides under the state lock.
    fn run_timer(self: &Arc<Self>, timer: mapper::Timer) {
        let delay = match &timer {
            mapper::Timer::Finalize {
                open_reply: true, ..
            } => Duration::from_secs(120),
            mapper::Timer::Finalize { .. } => self.config.finalize_debounce,
            mapper::Timer::Hydration { .. } => mapper::HYDRATION_WAIT,
            mapper::Timer::InjectedReport { .. } => mapper::INJECTED_REPORT_WAIT,
        };
        let elapsed = tokio::time::sleep(delay);
        #[cfg(feature = "fixture-replay")]
        let elapsed = {
            let release = self
                .config
                .deferred_finalize_gate
                .as_ref()
                .filter(|_| {
                    matches!(
                        timer,
                        mapper::Timer::Finalize {
                            open_reply: false,
                            ..
                        }
                    )
                })
                .and_then(|gate| {
                    let (receipt, release) = tokio::sync::oneshot::channel();
                    gate.send(receipt).ok().map(|()| release)
                });
            async move {
                match release {
                    Some(release) => {
                        let _ = release.await;
                    }
                    None => elapsed.await,
                }
            }
        };
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            elapsed.await;
            let Some(inner) = weak.upgrade() else { return };
            let mut state = inner.state.lock().await;
            if let Some(profile) = inner.config.app_data.clone()
                && state.mapper.recheck_reply(&timer)
                && let Some(session) = state.session_id.clone()
            {
                drop(state);
                let pending = tokio::task::spawn_blocking(move || {
                    crate::antigravity_work::pending_reply(&profile, &session)
                })
                .await
                .unwrap_or(false);
                state = inner.state.lock().await;
                if pending && state.mapper.recheck_reply(&timer) {
                    let out = state.mapper.wait_for_native_reply();
                    inner.deliver_and_unlock(state, out).await;
                    return;
                }
            }
            let outs = state.mapper.timer_fired(timer);
            inner.deliver_and_unlock(state, outs).await;
        });
    }

    fn arm_inactivity(self: &Arc<Self>, state: &mut State<DynEnv>) {
        if let Some(previous) = state.prompt_watchdog.take() {
            previous.abort();
        }
        if self.config.flavor.driver != "antigravity" {
            return;
        }
        let weak = Arc::downgrade(self);
        let generation = state.generation;
        let turn = state.mapper.current_provider_turn_id().map(str::to_owned);
        state.last_progress = tokio::time::Instant::now();
        state.prompt_watchdog = Some(tokio::spawn(async move {
            const LIMIT: Duration = Duration::from_secs(15 * 60);
            loop {
                let slice = std::time::Instant::now();
                tokio::time::sleep(Duration::from_secs(30)).await;
                let Some(inner) = weak.upgrade() else { return };
                let mut state = inner.state.lock().await;
                if state.generation != generation
                    || state.active_prompt.is_none()
                    || state.mapper.current_provider_turn_id() != turn.as_deref()
                {
                    return;
                }
                if slice.elapsed() > Duration::from_secs(60)
                    || state.mapper.waiting_for_input_or_tool()
                {
                    state.last_progress = tokio::time::Instant::now();
                    continue;
                }
                if state.last_progress.elapsed() < LIMIT {
                    continue;
                }
                state.active_prompt = None;
                state.prompt_request = None;
                state.retry_prompt = None;
                state.abort_pending_superseded_settle();
                state.deliveries.clear();
                state.superseded_requests.clear();
                state.incomplete_turn_usage = false;
                let decline_outs = state.decline_all_steers();
                if !decline_outs.is_empty() {
                    let _ = inner.queue_outs(&mut state, decline_outs, false);
                }
                state.mapper.clear_steer_hold();
                state.initial_prompt.clear();
                let outs = state.mapper.prompt_settled(PromptOutcome::Failed {
                    message: "The Antigravity agent stopped responding for 15 minutes.".into(),
                    code: None,
                });
                let _ = inner.queue_outs(&mut state, outs, true);
                state.restart_required = true;
                state.prompt_watchdog.take();
                state.clear_prompt_settlement();
                state.generation += 1;
                let stopper = state.runtime.take().map(|runtime| runtime.stopper);
                drop(state);
                if let Some(stopper) = stopper {
                    stopper.stop(StopKind::Kill).await;
                }
                inner.drain_events(false).await;
                return;
            }
        }));
    }

    /// After `usage_update` closes an Antigravity reply while `session/prompt` stays silent,
    /// verify the native trajectory after 10 seconds and complete + recycle the runtime if the
    /// final planner step is DONE with no tool calls and no pending reply.
    fn arm_unsettled_reply_verify(self: &Arc<Self>, state: &mut State<DynEnv>) {
        state.cancel_unsettled_reply_verify();
        if self.config.flavor.driver != crate::antigravity::DRIVER
            || state.active_prompt.is_none()
            || state.prompt_request.is_none()
            || state.mapper.turn_interrupted()
            || state.mapper.waiting_for_input_or_tool()
            || state.mapper.pending_background_work()
            || !state.queued_steers.is_empty()
            || state.pending_steer.is_some()
        {
            return;
        }
        let Some(profile) = self.config.app_data.clone() else {
            return;
        };
        let Some(session) = state.session_id.clone() else {
            return;
        };
        let generation = state.generation;
        let verify_generation = state.unsettled_reply_verify_generation;
        let prompt_request = state.prompt_request;
        let after = state.step_boundary;
        let weak = Arc::downgrade(self);
        state.unsettled_reply_verify = Some(tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(10)).await;
            let Some(inner) = weak.upgrade() else { return };
            {
                let state = inner.state.lock().await;
                if state.generation != generation
                    || state.unsettled_reply_verify_generation != verify_generation
                    || state.prompt_request != prompt_request
                    || state.active_prompt.is_none()
                    || state.mapper.turn_interrupted()
                    || state.mapper.waiting_for_input_or_tool()
                    || state.mapper.pending_background_work()
                    || !state.queued_steers.is_empty()
                    || state.pending_steer.is_some()
                {
                    return;
                }
            }
            let (is_final, pending) = tokio::task::spawn_blocking(move || {
                let is_final = crate::antigravity_work::planner_final(&profile, &session, after);
                let pending =
                    is_final && crate::antigravity_work::pending_reply(&profile, &session);
                (is_final, pending)
            })
            .await
            .unwrap_or((false, true));
            if !is_final || pending {
                return;
            }
            let stopper = {
                let mut state = inner.state.lock().await;
                if state.generation != generation
                    || state.unsettled_reply_verify_generation != verify_generation
                    || state.prompt_request != prompt_request
                    || state.active_prompt.is_none()
                    || state.mapper.turn_interrupted()
                    || state.mapper.waiting_for_input_or_tool()
                    || state.mapper.pending_background_work()
                    || !state.queued_steers.is_empty()
                    || state.pending_steer.is_some()
                {
                    return;
                }
                state.active_prompt = None;
                state.prompt_request = None;
                state.retry_prompt = None;
                state.abort_pending_superseded_settle();
                state.deliveries.clear();
                state.superseded_requests.clear();
                state.incomplete_turn_usage = false;
                state.initial_prompt.clear();
                let outs = state.mapper.finalize("completed", None);
                let _ = inner.queue_outs(&mut state, outs, true);
                state.restart_required = true;
                if let Some(watchdog) = state.prompt_watchdog.take() {
                    watchdog.abort();
                }
                state.unsettled_reply_verify = None;
                state.clear_prompt_settlement();
                state.generation += 1;
                state.runtime.take().map(|runtime| runtime.stopper)
            };
            if let Some(stopper) = stopper {
                stopper.stop(StopKind::Terminate).await;
            }
            inner.drain_events(false).await;
        }));
    }

    async fn reconcile_children(self: &Arc<Self>, generation: u64) {
        if self.config.flavor.driver != "antigravity" {
            return;
        }
        let state = self.state.lock().await;
        let ids = state.mapper.running_child_ids();
        if ids.is_empty() {
            return;
        }
        let turn = state.mapper.current_provider_turn_id().map(str::to_owned);
        let session = state.session_id.clone().unwrap_or_default();
        drop(state);
        let (active, models) = if let Some(profile) = self.config.app_data.clone() {
            tokio::task::spawn_blocking(move || {
                let active = crate::antigravity_work::active_children(&profile, &session, &ids);
                let models = crate::antigravity_work::child_models(&profile, &session, &ids);
                (active, models)
            })
            .await
            .unwrap_or_default()
        } else {
            (Vec::new(), std::collections::HashMap::new())
        };
        let mut state = self.state.lock().await;
        if state.generation != generation
            || state.mapper.current_provider_turn_id() != turn.as_deref()
        {
            return;
        }
        let mut out = state.mapper.update_subagent_models(&models);
        out.extend(state.mapper.idle_recorded_children(&active));
        self.deliver_and_unlock(state, out).await;
    }

    /// Settles the running prompt once (reply, or Grok's completion notification).
    async fn settle(
        self: &Arc<Self>,
        generation: u64,
        prompt_id: Option<&str>,
        request: Option<i64>,
        usage: Option<Value>,
        outcome: PromptOutcome,
    ) {
        if request.is_some() && self.state.lock().await.prompt_request != request {
            return;
        }
        self.reconcile_children(generation).await;
        let mut outcome = outcome;
        let mut native_reply_pending = false;
        let mut executed_model = None;
        if let Some(profile) = self.config.app_data.clone()
            && matches!(&outcome,PromptOutcome::Stopped(r) if r=="end_turn" || r=="refusal")
        {
            let state = self.state.lock().await;
            let (session, after, request) = (
                state.session_id.clone().unwrap_or_default(),
                state.step_boundary,
                state.prompt_request,
            );
            drop(state);
            let refusal = matches!(&outcome, PromptOutcome::Stopped(r) if r == "refusal");
            #[cfg(test)]
            let gate = self.settlement_gate.lock().expect("settlement gate").take();
            let (failure, next_boundary, pending, model) = tokio::task::spawn_blocking(move || {
                #[cfg(test)]
                if let Some((entered, resume)) = gate {
                    let _ = entered.send(());
                    resume.recv().expect("release settlement");
                }
                let failure =
                    crate::antigravity_work::terminal_error(&profile, &session, after, refusal);
                let boundary = if failure.as_ref().is_some_and(|f| f.resume) {
                    crate::antigravity_work::last_step(&profile, &session)
                } else {
                    None
                };
                let pending = failure.is_none()
                    && !refusal
                    && crate::antigravity_work::pending_reply(&profile, &session);
                let model = crate::antigravity_work::executed_model(&profile, &session);
                (failure, boundary, pending, model)
            })
            .await
            .unwrap_or_default();
            native_reply_pending = pending;
            executed_model = model;
            if self.state.lock().await.prompt_request != request {
                return;
            }
            if let Some(failure) = failure {
                let mut state = self.state.lock().await;
                if state.generation != generation || state.prompt_request != request {
                    return;
                }
                if failure.resume
                    && !state.resumed_outcome
                    && !state.mapper.turn_interrupted()
                    && crate::antigravity::version_triple(
                        state.initialize["agentInfo"]["version"].as_str(),
                    )
                    .is_some_and(|v| v >= [1, 5, 0])
                    && let (Some(boundary), Some(rt)) = (next_boundary, state.runtime.as_ref())
                {
                    let params = obj()
                        .with("sessionId", state.session_id.clone().unwrap_or_default())
                        .with(
                            "prompt",
                            J::Arr(vec![obj().with("type", "text").with("text", "continue")]),
                        );
                    let retry = params.clone();
                    if let Some(id) = rt.connection.send("session/prompt", params).await {
                        if let Some(prev) = request.or(state.prompt_request) {
                            state.rekey_delivery(prev, id);
                        }
                        state.retry_prompt = Some(retry);
                        state.initial_prompt.clear();
                        state.initial_prompt = InitialPrompt::Ready {
                            echoes: vec!["continue".into()],
                        };
                        state.resumed_outcome = true;
                        state.prompt_request = Some(id);
                        state.step_boundary = boundary;
                        self.arm_inactivity(&mut state);
                        return;
                    }
                }
                outcome = PromptOutcome::Native(failure);
            }
        }
        let mut state = self.state.lock().await;
        if state.generation != generation || (request.is_some() && request != state.prompt_request)
        {
            return;
        }
        if let Some(prompt_id) = prompt_id
            && state.active_prompt.as_ref().map(|(_, id)| id.as_str()) != Some(prompt_id)
        {
            return;
        }
        if state.active_prompt.take().is_none() {
            return;
        }
        state.retry_prompt = None;
        state.initial_prompt.clear();
        if self.config.flavor.driver == "antigravity" {
            if let Some(usage) = usage
                && usage["inputTokens"].as_u64().is_some()
                && usage["outputTokens"].as_u64().is_some()
            {
                state.mapper.record_prompt_usage(&usage);
            } else {
                state.incomplete_turn_usage = true;
            }
        } else if let Some(usage) = usage {
            state.mapper.record_prompt_usage(&usage);
        }
        let outcome = state.mapper.prompt_outcome(outcome);
        if let Some(timer) = state.prompt_watchdog.take() {
            timer.abort();
        }
        let delivery = state.take_delivery(request);
        let ok_stop = matches!(
            &outcome,
            PromptOutcome::Stopped(reason)
                if reason != "cancelled" && reason != "refusal" && reason != "error"
        );
        // Grok cancels locally, refusals discard the prompt, and errors need a retry.
        // Earlier superseded requests still in flight commit only when their own successful reply arrives.
        if ok_stop && let Some(delivery) = delivery {
            state.commit_delivery(delivery);
        }
        if native_reply_pending {
            state.mapper.mark_native_reply_pending();
        }
        if let Some(model) = executed_model {
            state.mapper.record_executed_model(model);
        }
        // If a steer succeeded before an earlier superseded prompt replied and nothing else holds
        // deferred finalization open, wait briefly pre-terminal so late usage can merge before
        // emitting `turn.terminal` (never emit `provider_turn.updated` after `turn.terminal`).
        if self.config.flavor.driver == "antigravity"
            && ok_stop
            && !state.superseded_requests.is_empty()
            && !state.mapper.turn_interrupted()
            && !state.mapper.has_deferred_work()
        {
            state.abort_pending_superseded_settle();
            let weak = Arc::downgrade(self);
            let timer = tokio::spawn(async move {
                tokio::time::sleep(SUPERSEDED_USAGE_WAIT).await;
                let Some(inner) = weak.upgrade() else { return };
                let should_drain = {
                    let mut state = inner.state.lock().await;
                    if state
                        .pending_superseded_settle
                        .as_ref()
                        .is_some_and(|pending| {
                            pending.generation == generation && !pending.cancelling
                        })
                    {
                        inner.flush_pending_superseded_settle_queued(&mut state, true, false);
                        true
                    } else {
                        false
                    }
                };
                if should_drain {
                    inner.drain_events(false).await;
                }
            });
            state.pending_superseded_settle = Some(PendingSupersededSettle {
                generation,
                outcome,
                timer: Some(timer),
                cancelling: false,
                pre_terminal_outs: Vec::new(),
            });
            return;
        }
        self.finish_settled_turn_queued(&mut state, generation, outcome, Vec::new(), false);
        drop(state);
        self.drain_events(false).await;
    }

    fn flush_pending_superseded_settle_queued(
        self: &Arc<Self>,
        state: &mut State<DynEnv>,
        from_timer: bool,
        teardown: bool,
    ) {
        let Some(pending) = state.pending_superseded_settle.take() else {
            return;
        };
        if !from_timer && let Some(timer) = pending.timer {
            timer.abort();
        }
        self.finish_settled_turn_queued(
            state,
            pending.generation,
            pending.outcome,
            pending.pre_terminal_outs,
            teardown,
        );
    }

    fn finish_settled_turn_queued(
        self: &Arc<Self>,
        state: &mut State<DynEnv>,
        generation: u64,
        outcome: PromptOutcome,
        pre_terminal_outs: Vec<Out>,
        teardown: bool,
    ) {
        if state.generation != generation {
            return;
        }
        if !teardown
            && matches!(&outcome, PromptOutcome::Stopped(r) if r == "cancelled")
            && !state.mapper.turn_interrupted()
            && let Some(turn_id) = state.mapper.current_provider_turn_id().map(str::to_owned)
        {
            if !pre_terminal_outs.is_empty() {
                let _ = self.queue_outs(state, pre_terminal_outs, self.can_flush_interrupt_outs());
            }
            let weak = Arc::downgrade(self);
            tokio::spawn(async move {
                tokio::time::sleep(ACP_UNREQUESTED_CANCEL_EXIT_GRACE).await;
                let Some(inner) = weak.upgrade() else { return };
                let should_drain = {
                    let mut state = inner.state.lock().await;
                    if state.generation != generation
                        || state.closed
                        || state.mapper.current_provider_turn_id() != Some(&turn_id)
                    {
                        false
                    } else {
                        let outs = state
                            .mapper
                            .prompt_settled(PromptOutcome::Stopped("cancelled".into()));
                        let _ = inner.queue_outs(&mut state, outs, true);
                        true
                    }
                };
                if should_drain {
                    inner.drain_events(false).await;
                }
            });
            return;
        }
        let incomplete_usage = state.incomplete_turn_usage || !state.superseded_requests.is_empty();
        state.mapper.set_incomplete_usage(incomplete_usage);
        let settled_outs = if teardown {
            state.mapper.prompt_settled_immediate(outcome)
        } else {
            state.mapper.prompt_settled(outcome)
        };
        let mut outs = pre_terminal_outs;
        outs.extend(settled_outs);
        if teardown {
            // Do not await wire replies or schedule new timers during EOF/close teardown.
            outs.retain(|out| matches!(out, Out::Event(_)));
        }
        let _ = self.queue_outs(state, outs, teardown || self.can_flush_interrupt_outs());
        if teardown {
            return;
        }
        if self.config.flavor.driver == "antigravity"
            && let Some(turn) = state.mapper.current_provider_turn_id().map(str::to_owned)
        {
            let weak = Arc::downgrade(self);
            state.last_progress = tokio::time::Instant::now();
            state.prompt_watchdog = Some(tokio::spawn(async move {
                let limit = Duration::from_secs(30 * 60);
                let mut delay = limit;
                loop {
                    tokio::time::sleep(delay).await;
                    let Some(inner) = weak.upgrade() else { return };
                    let (finished, should_drain) = {
                        let mut state = inner.state.lock().await;
                        if state.generation != generation
                            || state.mapper.current_provider_turn_id() != Some(&turn)
                            || state.active_prompt.is_some()
                            || state.closed
                        {
                            return;
                        }
                        delay = limit.saturating_sub(state.last_progress.elapsed());
                        if !delay.is_zero() {
                            continue;
                        }
                        let out = state.mapper.expire_command_hold();
                        let _ = inner.queue_outs(&mut state, out, inner.can_flush_interrupt_outs());
                        (!state.mapper.has_turn(), true)
                    };
                    if should_drain {
                        inner.drain_events(false).await;
                    }
                    if finished {
                        return;
                    }
                    delay = limit;
                }
            }));
        }
    }

    /// Converts one JSON-RPC reply to `session/prompt` into its usage + `PromptOutcome`
    /// and settles the turn.
    async fn settle_prompt_reply(
        self: &Arc<Self>,
        generation: u64,
        id: i64,
        result: Result<Value, CallError>,
    ) {
        let usage = result
            .as_ref()
            .ok()
            .filter(|_| self.config.flavor.driver == "antigravity")
            .and_then(|r| r.get("usage"))
            .cloned();
        let outcome = match result {
            Ok(reply) => PromptOutcome::Stopped(
                reply["stopReason"]
                    .as_str()
                    .unwrap_or("end_turn")
                    .to_owned(),
            ),
            Err(CallError::Rpc(error)) => PromptOutcome::Failed {
                message: error.message,
                code: Some(error.code),
            },
            Err(CallError::Closed | CallError::Provider(_)) => return,
        };
        self.settle(generation, None, Some(id), usage, outcome)
            .await;
    }
}

struct OwnedSendingGuard(Arc<Inner>);

impl OwnedSendingGuard {
    fn acquire(inner: Arc<Inner>) -> Self {
        inner
            .interrupt_sending
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        Self(inner)
    }
}

impl Drop for OwnedSendingGuard {
    fn drop(&mut self) {
        self.0
            .interrupt_sending
            .fetch_sub(1, std::sync::atomic::Ordering::Release);
    }
}

/// Reads one runtime's agent frames until it exits.
async fn drive(inner: Weak<Inner>, mut incoming: mpsc::Receiver<Incoming>, generation: u64) {
    while let Some(message) = incoming.recv().await {
        let Some(inner) = inner.upgrade() else { return };
        match message {
            Incoming::Notification { method, params } => {
                handle_notification(&inner, generation, &method, &params).await;
            }
            Incoming::Request { id, method, params } => {
                if inner.config.flavor.driver == "grok"
                    && matches!(
                        method.as_str(),
                        "x.ai/exit_plan_mode" | "_x.ai/exit_plan_mode"
                    )
                {
                    let mut state = inner.state.lock().await;
                    if state.generation != generation {
                        continue;
                    }
                    let mut outs = state.mapper.capture_exit_plan(&params);
                    outs.push(Out::Reply{id,result:obj().with("outcome","abandoned").with("feedback","The client captured your proposed plan. Stop here and wait for the user's feedback or implementation request in a later turn.")});
                    inner.deliver_and_unlock(state, outs).await;
                    continue;
                }
                if method == "elicitation/create" {
                    let mut state = inner.state.lock().await;
                    if state.generation != generation {
                        continue;
                    }
                    let schema = &params["requestedSchema"];
                    let out = if state.mapper.has_turn()
                        && params["mode"] == "form"
                        && let Some(questions) = crate::elicitation::form_questions(
                            schema,
                            params["message"].as_str().unwrap_or("Choose an option."),
                        ) {
                        let native_id = format!(
                            "{}:elicitation:{}",
                            state.session_id.as_deref().unwrap_or(""),
                            id.to_value()
                        );
                        state.mapper.user_input_request(
                            id,
                            &native_id,
                            &native_id,
                            questions,
                            mapper::Pending::Form(schema.clone()),
                        )
                    } else {
                        vec![Out::Reply {
                            id,
                            result: obj().with("action", "decline"),
                        }]
                    };
                    inner.deliver_and_unlock(state, out).await;
                    continue;
                }
                if method == "session/request_permission" {
                    handle_permission(&inner, generation, id, &params).await;
                    continue;
                }
                if method == "fs/read_text_file" && inner.config.flavor.client_file_reads {
                    handle_read_text_file(&inner, generation, id, params).await;
                    continue;
                }
                let mut state = inner.state.lock().await;
                if state.generation != generation {
                    continue;
                }
                let question = (inner.config.flavor.completion == Completion::XAiPromptComplete
                    && matches!(
                        method.as_str(),
                        "x.ai/ask_user_question" | "_x.ai/ask_user_question"
                    ))
                .then(|| crate::grok::question_request(&params))
                .flatten();
                let outs = match question {
                    Some((native_request_id, native_item_id, questions))
                        if state.mapper.has_turn() =>
                    {
                        state.mapper.user_input_request(
                            id,
                            &native_item_id,
                            &native_request_id,
                            questions,
                            mapper::Pending::XAiQuestion(params.clone()),
                        )
                    }
                    _ => {
                        let label = format!("agent request {method}");
                        state.mapper.skip(&label);
                        if let Some(runtime) = &state.runtime {
                            runtime
                                .connection
                                .reply_error(&id, -32601, &format!("Method not found: {method}"))
                                .await;
                        }
                        Vec::new()
                    }
                };
                inner.deliver_and_unlock(state, outs).await;
            }
            Incoming::Barrier(done) => {
                let _ = done.send(());
            }
            Incoming::Reply { id, result } => {
                let waiter = {
                    let mut state = inner.state.lock().await;
                    let at = state.ordered_calls.iter().position(|(call, _)| *call == id);
                    at.map(|at| state.ordered_calls.swap_remove(at).1)
                };
                if let Some(waiter) = waiter {
                    let _ = waiter.send(result);
                    continue;
                }
                let (id, result, busy_retry, settling) = {
                    let mut state = inner.state.lock().await;
                    if state.generation != generation {
                        continue;
                    }
                    let (id, result) = if let Some(mut steer) =
                        state.pending_steer.take_if(|steer| steer.request == id)
                    {
                        match result {
                            Err(CallError::Rpc(ref error))
                                if inner.config.flavor.driver == crate::antigravity::DRIVER
                                    && error.message.starts_with("Agent is already processing")
                                    && !state.closed
                                    && !state.mapper.turn_interrupted()
                                    && state.mapper.has_turn()
                                    && state.pending_superseded_settle.is_none()
                                    && steer
                                        .busy_deadline
                                        .is_none_or(|d| tokio::time::Instant::now() < d) =>
                            {
                                // Transient busy error on steer `session/prompt`: retry when idle
                                // (mirroring T3's `sendPromptWhenIdle`), aborting cleanly on
                                // interrupt, finalize, or supersede. After
                                // `STEER_BUSY_RETRY_LIMIT` the next busy reply declines it.
                                steer.busy_deadline.get_or_insert_with(|| {
                                    tokio::time::Instant::now() + STEER_BUSY_RETRY_LIMIT
                                });
                                let weak = Arc::downgrade(&inner);
                                let params = steer.params.clone();
                                let retry_id = id;
                                let timer = tokio::spawn(async move {
                                    tokio::time::sleep(STEER_BUSY_RETRY_INTERVAL).await;
                                    let Some(inner) = weak.upgrade() else { return };
                                    let mut state = inner.state.lock().await;
                                    if state.closed
                                        || state.generation != generation
                                        || state.mapper.turn_interrupted()
                                        || !state.mapper.has_turn()
                                        || state.pending_superseded_settle.is_some()
                                    {
                                        return;
                                    }
                                    if state.pending_steer.as_ref().map(|s| s.request)
                                        != Some(retry_id)
                                    {
                                        return;
                                    }
                                    let Some(connection) =
                                        state.runtime.as_ref().map(|r| r.connection.clone())
                                    else {
                                        return;
                                    };
                                    if let Some(new_id) =
                                        connection.send("session/prompt", params).await
                                    {
                                        if let Some(s) = state.pending_steer.as_mut()
                                            && s.request == retry_id
                                        {
                                            s.request = new_id;
                                            s.retry_timer = None;
                                        }
                                        state.echo_state.reset();
                                        state.echo_message_id = None;
                                        state.last_progress = tokio::time::Instant::now();
                                    }
                                });
                                steer.retry_timer = Some(timer);
                                state.pending_steer = Some(steer);
                                continue;
                            }
                            Err(error) => {
                                let mut outs = state.mapper.on_steer_rejected(&steer.message_id);
                                while let Some(queued) = state.queued_steers.pop_front() {
                                    outs.extend(state.mapper.on_steer_rejected(&queued.message_id));
                                }
                                if let Some(accepted) = steer.accepted.take() {
                                    let _ = accepted.send(Err(failed(
                                        inner.config.flavor,
                                        "session/prompt",
                                        &error,
                                    )));
                                }
                                if let Some(previous) = steer.previous_reply.take() {
                                    state.prompt_request = Some(previous.0);
                                    state.active_prompt = Some((state.generation, String::new()));
                                    state.mapper.clear_steer_hold();
                                    if !outs.is_empty() {
                                        inner.queue_outs(&mut state, outs, false);
                                    }
                                    previous
                                } else {
                                    outs.extend(state.mapper.release_steer_hold());
                                    inner.deliver_and_unlock(state, outs).await;
                                    continue;
                                }
                            }
                            Ok(reply) if reply["stopReason"] == "refusal" => {
                                let mut outs = state.mapper.on_steer_rejected(&steer.message_id);
                                while let Some(queued) = state.queued_steers.pop_front() {
                                    outs.extend(state.mapper.on_steer_rejected(&queued.message_id));
                                }
                                if let Some(accepted) = steer.accepted.take() {
                                    let _ = accepted.send(Err(protocol_error(
                                        "Antigravity refused the steer prompt",
                                    )));
                                }
                                if let Some(previous) = steer.previous_reply.take() {
                                    state.prompt_request = Some(previous.0);
                                    state.active_prompt = Some((state.generation, String::new()));
                                    state.mapper.clear_steer_hold();
                                    if !outs.is_empty() {
                                        inner.queue_outs(&mut state, outs, false);
                                    }
                                    previous
                                } else {
                                    outs.extend(state.mapper.release_steer_hold());
                                    inner.deliver_and_unlock(state, outs).await;
                                    continue;
                                }
                            }
                            Ok(reply)
                                if state.mapper.turn_interrupted()
                                    && reply["stopReason"] == "cancelled" =>
                            {
                                let mut decline_outs =
                                    state.mapper.on_steer_rejected(&steer.message_id);
                                decline_outs.extend(state.decline_all_steers());
                                if !decline_outs.is_empty() {
                                    let _ = inner.queue_outs(&mut state, decline_outs, false);
                                }
                                if let Some((prev_id, prev_result)) = steer.previous_reply.take() {
                                    inner.finish_superseded_prompt(
                                        &mut state,
                                        prev_id,
                                        &prev_result,
                                    );
                                }
                                state.prompt_request = Some(steer.request);
                                state.retry_prompt = None;
                                state.initial_prompt.clear();
                                state.echo_state.reset();
                                state.echo_message_id = None;
                                state.mapper.clear_steer_hold();
                                state.active_prompt = Some((state.generation, String::new()));
                                drop(steer.accepted.take());
                                (id, Ok(reply))
                            }
                            Ok(reply) => {
                                let has_queued = !state.queued_steers.is_empty()
                                    && !state.closed
                                    && !state.mapper.turn_interrupted();
                                inner.accept_steer(&mut state, steer, !has_queued);
                                if has_queued {
                                    // Keep the turn open while the next FIFO queued steer
                                    // dispatches, carrying this reply as `previous_reply` so a
                                    // subsequent refusal/failure settles cleanly instead of hanging.
                                    state.prompt_request = None;
                                    state.active_prompt = None;
                                    inner.spawn_next_queued_steer(
                                        state.generation,
                                        Some((id, Ok(reply))),
                                    );
                                    continue;
                                }
                                (id, Ok(reply))
                            }
                        }
                    } else if state.prompt_request == Some(id) {
                        if state.mapper.turn_interrupted()
                            && state
                                .pending_steer
                                .as_ref()
                                .is_some_and(|s| s.retry_timer.is_some())
                        {
                            let decline_outs = state.decline_all_steers();
                            if !decline_outs.is_empty() {
                                let _ = inner.queue_outs(&mut state, decline_outs, false);
                            }
                            state.mapper.clear_steer_hold();
                            (id, result)
                        } else if let Some(steer) = state.pending_steer.as_mut() {
                            // Keep the original prompt's reply until attributable steer evidence
                            // (echo, post-reply turn-owned update, or steer's own non-refusal
                            // reply) proves the steer was accepted.
                            steer.previous_reply = Some((id, result));
                            continue;
                        } else {
                            (id, result)
                        }
                    } else if state.mapper.has_turn()
                        && (state.has_delivery(id) || state.superseded_requests.contains(&id))
                    {
                        state.superseded_requests.retain(|&req| req != id);
                        inner.finish_superseded_prompt(&mut state, id, &result);
                        let incomplete_usage =
                            state.incomplete_turn_usage || !state.superseded_requests.is_empty();
                        state.mapper.set_incomplete_usage(incomplete_usage);
                        // While `interrupt_turn` is awaiting wire cancels (`pending.cancelling`),
                        // record late usage/delivery only and let `interrupt_turn` or teardown
                        // flush the cancelling hold after `session/cancel` goes out.
                        let should_drain = if state.superseded_requests.is_empty()
                            && state
                                .pending_superseded_settle
                                .as_ref()
                                .is_some_and(|pending| !pending.cancelling)
                        {
                            inner.flush_pending_superseded_settle_queued(&mut state, false, false);
                            true
                        } else {
                            false
                        };
                        drop(state);
                        if should_drain {
                            inner.drain_events(false).await;
                        }
                        continue;
                    } else {
                        continue;
                    };
                    let busy_retry = inner.config.flavor.driver == "antigravity"
                        && state.retry_prompt.is_some()
                        && matches!(&result, Err(CallError::Rpc(error)) if error.message.starts_with("Agent is already processing"));
                    if busy_retry {
                        state.initial_prompt.mark_retrying();
                    }
                    // Claim settlement before releasing the lock: settle() reads native state
                    // on spawn_blocking and may fail, finalize, or send a recovery prompt.
                    let settling = (!busy_retry).then(|| Arc::new(tokio::sync::Notify::new()));
                    state.prompt_settling = settling.clone();
                    (id, result, busy_retry, settling)
                };
                if busy_retry {
                    // A new turn can be busy while the preceding turn's native work drains.
                    // A steer rejection already returned to the engine above.
                    let weak = Arc::downgrade(&inner);
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        let Some(inner) = weak.upgrade() else { return };
                        let mut state = inner.state.lock().await;
                        if state.closed
                            || state.generation != generation
                            || state.prompt_request != Some(id)
                            || state.active_prompt.is_none()
                        {
                            return;
                        }
                        // The peer rejected this request already and has nothing left to cancel.
                        if state.mapper.turn_interrupted() {
                            drop(state);
                            inner
                                .settle(
                                    generation,
                                    None,
                                    Some(id),
                                    None,
                                    PromptOutcome::Stopped("cancelled".into()),
                                )
                                .await;
                            return;
                        }
                        if let (Some(runtime), Some(params)) = (&state.runtime, &state.retry_prompt)
                        {
                            let new_request = runtime
                                .connection
                                .send("session/prompt", params.clone())
                                .await;
                            state.prompt_request = new_request;
                            if let Some(new_id) = new_request {
                                state.rekey_delivery(id, new_id);
                                state.echo_state.reset();
                                state.echo_message_id = None;
                                state.initial_prompt.reset_after_retry();
                            }
                        }
                    });
                    continue;
                }
                inner.settle_prompt_reply(generation, id, result).await;
                let mut state = inner.state.lock().await;
                if state
                    .prompt_settling
                    .as_ref()
                    .zip(settling.as_ref())
                    .is_some_and(|(current, finished)| Arc::ptr_eq(current, finished))
                {
                    state.clear_prompt_settlement();
                }
            }
            Incoming::Closed { exit, failure } => {
                let kind = if exit.is_some() {
                    StopKind::Exited
                } else {
                    StopKind::Kill
                };
                let stopper = {
                    let mut state = inner.state.lock().await;
                    if state.generation != generation {
                        return;
                    }
                    let stopper = state.runtime.take().map(|runtime| runtime.stopper);
                    if state.pending_superseded_settle.is_some() {
                        inner.flush_pending_superseded_settle_queued(&mut state, false, true);
                    }
                    state.active_prompt = None;
                    state.prompt_request = None;
                    state.retry_prompt = None;
                    state.abort_pending_superseded_settle();
                    state.deliveries.clear();
                    state.superseded_requests.clear();
                    state.incomplete_turn_usage = false;
                    let decline_outs = state.decline_all_steers();
                    if !decline_outs.is_empty() {
                        let _ = inner.queue_outs(&mut state, decline_outs, false);
                    }
                    state.mapper.clear_steer_hold();
                    state.initial_prompt.clear();
                    state.echo_state.reset();
                    state.echo_message_id = None;
                    state.trailing_echo_blocks.clear();
                    if let Some(timer) = state.prompt_watchdog.take() {
                        timer.abort();
                    }
                    state.detached_requests.clear();
                    state.ordered_calls.clear();
                    state.restart_required = true;
                    let detail = match (failure, exit) {
                        (Some(ProviderError::Failed { detail, .. }), _) => detail,
                        (Some(failure), _) => failure.to_string(),
                        (None, Some(exit)) => format!("the agent exited ({})", exit.describe()),
                        (None, None) => "the agent closed its output".to_owned(),
                    };
                    let outs = state.mapper.agent_exited(&detail);
                    let _ = inner.queue_outs(&mut state, outs, true);
                    stopper
                };
                // The agent's own folder goes; the process tree too while it still runs.
                if let Some(stopper) = stopper {
                    stopper.stop(kind).await;
                }
                inner.drain_events(false).await;
                return;
            }
        }
    }
}

/// `clientFileSystem.readTextFile`: a file under the turn's workspace or the attachments
/// folder, read off the runtime thread.
async fn handle_read_text_file(inner: &Arc<Inner>, generation: u64, id: RequestId, params: Value) {
    let (connection, cwd, extra_roots) = {
        let state = inner.state.lock().await;
        if state.generation != generation {
            return;
        }
        let Some(runtime) = &state.runtime else {
            return;
        };
        let cwd = state.policy["cwd"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map_or_else(|| inner.config.cwd.clone(), str::to_owned);
        let extra_roots: Vec<std::path::PathBuf> = state.policy["workspace"]["extraRoots"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(|root| {
                let path = std::path::PathBuf::from(root);
                if path.is_absolute() {
                    path
                } else {
                    std::path::Path::new(&cwd).join(path)
                }
            })
            .collect();
        (runtime.connection.clone(), cwd, extra_roots)
    };
    use conn_provider::{ProviderHost, ReadTextFile};
    let cwd_path = std::path::PathBuf::from(&cwd);
    let mut roots = vec![cwd_path.clone()];
    roots.extend(extra_roots);
    roots.extend(inner.config.attachments_dir.clone());
    let request = ReadTextFile {
        path: params["path"].as_str().unwrap_or("").into(),
        line: params["line"].as_u64().and_then(|n| u32::try_from(n).ok()),
        limit: params["limit"].as_u64().and_then(|n| u32::try_from(n).ok()),
    };
    let files = if cwd_path.is_absolute() {
        conn_provider_support::host_files::RootedFiles::new(roots).with_cwd(cwd_path)
    } else {
        conn_provider_support::host_files::RootedFiles::new(roots)
    };
    let read = files.read_text_file(request).await;
    match read {
        Ok(content) => {
            connection.reply(&id, obj().with("content", content)).await;
        }
        Err(error) => {
            connection
                .reply_error(&id, error.code(), &error.to_string())
                .await;
        }
    }
}

/// `handleRequestPermission`: an immediate allow or deny under the policy, or a request the
/// user answers.
async fn handle_permission(inner: &Arc<Inner>, generation: u64, id: RequestId, params: &Value) {
    if inner.config.flavor.driver == "antigravity" {
        let mut state = inner.state.lock().await;
        if state.generation != generation {
            return;
        }
        if !state.mapper.has_turn() && state.session_id.as_deref() == params["sessionId"].as_str() {
            let mut outs = Vec::new();
            state.mapper.offer_continuation(&mut outs);
            if !outs.is_empty() || !state.detached_requests.is_empty() {
                if state.detached_requests.len() < 64 {
                    state.detached_requests.push((id, params.clone()));
                } else {
                    outs.push(Out::Reply {
                        id,
                        result: obj().with("outcome", obj().with("outcome", "cancelled")),
                    });
                }
                inner.deliver_and_unlock(state, outs).await;
                return;
            }
        } else if state.mapper.has_turn()
            && state.session_id.as_deref() == params["sessionId"].as_str()
        {
            if !state.mapper.prompt_settled_flag() && state.initial_prompt.is_awaiting_evidence() {
                state.initial_prompt.mark_ready();
            } else if state.steer_evidence(true)
                && let Some(steer) = state.pending_steer.take()
            {
                inner.accept_steer(&mut state, steer, true);
            }
        }
    }
    let (params, policy, kind, locations) = {
        let state = inner.state.lock().await;
        if state.generation != generation {
            return;
        }
        let params = state.mapper.with_tracked_tool(params);
        let tool_call_id = params["toolCall"]["toolCallId"].as_str().unwrap_or("");
        let kind = params["toolCall"]["kind"]
            .as_str()
            .map(str::to_owned)
            .or_else(|| state.mapper.tracked_tool_kind(tool_call_id));
        let locations = state
            .mapper
            .permission_paths(&params["toolCall"])
            .unwrap_or_default();
        (params, state.policy.clone(), kind, locations)
    };
    if inner.config.flavor.driver == "antigravity"
        && let Some(key) = params["toolCall"]["toolCallId"]
            .as_str()
            .filter(|s| s.starts_with("interaction_"))
    {
        let mut state = inner.state.lock().await;
        if state.generation != generation {
            return;
        }
        let out = if state.mapper.has_turn()
            && let Some(questions) = crate::elicitation::permission_question(&params)
        {
            state.mapper.user_input_request(
                id,
                key,
                key,
                questions.clone(),
                mapper::Pending::AntigravityQuestion(questions),
            )
        } else {
            vec![Out::Reply {
                id,
                result: obj().with("outcome", obj().with("outcome", "cancelled")),
            }]
        };
        inner.deliver_and_unlock(state, out).await;
        return;
    }
    let flavor = inner.config.flavor;
    let disposition = match (flavor.permission_override)(&policy) {
        Some(disposition) => disposition,
        None => {
            let policy = policy.clone();
            tokio::task::spawn_blocking(move || {
                policy::disposition(&policy, kind.as_deref(), &locations)
            })
            .await
            .unwrap_or(Disposition::Ask)
        }
    };
    let mut state = inner.state.lock().await;
    if state.generation != generation {
        return;
    }
    let outs = match disposition {
        Disposition::Ask => state.mapper.permission_request(id, &params),
        immediate => vec![Out::Reply {
            id,
            result: mapper::immediate_reply(&mapper::permission_options(&params), immediate),
        }],
    };
    inner.deliver_and_unlock(state, outs).await;
}

async fn handle_notification(inner: &Arc<Inner>, generation: u64, method: &str, params: &Value) {
    if method == "session/update" {
        if inner.config.flavor.driver == "antigravity"
            && params["update"]["sessionUpdate"] == "usage_update"
            && inner.state.lock().await.active_prompt.is_none()
        {
            inner.reconcile_children(generation).await;
        }
        let enriched = if inner.config.flavor.driver == "antigravity"
            && params["update"]["content"]
                .as_array()
                .is_some_and(|c| c.iter().any(|v| v["type"] == "diff"))
        {
            let mut params = params.clone();
            let cwd = inner.config.cwd.clone();
            tokio::task::spawn_blocking(move || {
                crate::antigravity_edits::enrich(&mut params, std::path::Path::new(&cwd));
                params
            })
            .await
            .ok()
        } else {
            None
        };
        let params = enriched.as_ref().unwrap_or(params);
        let mut state = inner.state.lock().await;
        if state.generation != generation {
            return;
        }
        let planned = if inner.config.flavor.driver == crate::antigravity::DRIVER {
            match crate::antigravity::update_steps_plan(&mut state.update_steps, params) {
                Some(None) => return,
                planned => planned.flatten(),
            }
        } else {
            None
        };
        let params = planned.as_ref().unwrap_or(params);
        let replaying = state
            .replay_activity
            .as_ref()
            .filter(|(target, _)| params["sessionId"] == target.as_str());
        let loading = replaying.is_some();
        if let Some((_, activity)) = replaying {
            let update = &params["update"];
            let progress = match update["sessionUpdate"].as_str() {
                Some("agent_message_chunk" | "agent_thought_chunk") => update["content"]["text"]
                    .as_str()
                    .is_some_and(|t| !t.is_empty()),
                Some("agent_message" | "agent_thought") => {
                    update["content"].as_array().is_some_and(|items| {
                        items
                            .iter()
                            .any(|v| v["text"].as_str().is_some_and(|t| !t.is_empty()))
                    })
                }
                Some(
                    "tool_call"
                    | "tool_call_update"
                    | "plan"
                    | "plan_update"
                    | "plan_removed"
                    | "available_commands_update"
                    | "current_mode_update"
                    | "config_option_update"
                    | "session_info_update"
                    | "usage_update"
                    | "compaction_update"
                    | "compaction_summary_chunk",
                ) => true,
                _ => false,
            };
            if params["_meta"]["isReplay"] == true || progress {
                activity.send_replace(Some(tokio::time::Instant::now()));
            }
            if let Some(snapshot) = state.loading_snapshot.as_mut() {
                snapshot.update(params, inner.config.flavor.driver == "grok");
            }
            // A load can replay the user's entire history. The engine already owns those turns.
            if !is_startup_metadata(params) {
                return;
            }
        }
        let replay = params["_meta"]["isReplay"] == true;
        if !loading
            && state.snapshot_enabled
            && params["sessionId"].as_str() == state.session_id.as_deref()
            && (replay || !state.mapper.has_turn())
        {
            state
                .snapshot
                .update(params, inner.config.flavor.driver == "grok");
        }
        if replay && !is_startup_metadata(params) {
            return;
        }
        let Some(root) = state.session_id.clone().filter(|_| !loading) else {
            // Starting: keep the latest metadata per session and kind until the root is known.
            if is_startup_metadata(params) {
                let kind = &params["update"]["sessionUpdate"];
                state.startup_updates.retain(|p| {
                    p["sessionId"] != params["sessionId"] || p["update"]["sessionUpdate"] != *kind
                });
                state.startup_updates.push(params.clone());
                if state.startup_updates.len() > MAX_STARTUP_UPDATES {
                    state.startup_updates.remove(0);
                }
            }
            return;
        };
        if params["sessionId"] != root.as_str() {
            // One runtime projects one root session. Only a flavor with subagents routes a
            // child session's updates, through its mapper, never into the root's metadata.
            if inner.config.flavor.background.is_some() {
                let outs = state.mapper.session_update(params);
                inner.deliver_and_unlock(state, outs).await;
            }
            return;
        }
        inner.root_update(&mut state, params);
        if inner.config.flavor.driver == crate::antigravity::DRIVER {
            match params["update"]["sessionUpdate"].as_str() {
                Some("usage_update") => {
                    if state.active_prompt.is_some() && state.prompt_request.is_some() {
                        inner.arm_unsettled_reply_verify(&mut state);
                    }
                }
                Some(
                    "agent_message_chunk"
                    | "agent_thought_chunk"
                    | "agent_message"
                    | "agent_thought"
                    | "tool_call"
                    | "tool_call_update"
                    | "plan"
                    | "plan_update",
                ) => {
                    state.cancel_unsettled_reply_verify();
                }
                _ => {}
            }
        }
        drop(state);
        inner.drain_events(false).await;
        return;
    }
    if let Some(hooks) = inner.config.flavor.background
        && let Some(life) = (hooks.lifecycle)(method, params)
    {
        let mut state = inner.state.lock().await;
        if state.generation != generation {
            return;
        }
        let outs = state.mapper.apply_background_task_mutation(life);
        inner.deliver_and_unlock(state, outs).await;
        return;
    }
    if inner.config.flavor.background.is_some()
        && let Some((child, status, result)) = xai_subagent_finished(method, params)
    {
        let mut state = inner.state.lock().await;
        if state.generation != generation {
            return;
        }
        let session_id = params["sessionId"].as_str().unwrap_or("");
        let outs = state
            .mapper
            .finish_subagent(session_id, &child, status, result);
        inner.deliver_and_unlock(state, outs).await;
        return;
    }
    if inner.config.flavor.completion == Completion::XAiPromptComplete
        && let Some((prompt_id, outcome)) = xai_prompt_complete(method, params)
    {
        inner
            .settle(generation, Some(&prompt_id), None, None, outcome)
            .await;
        return;
    }
    let mut state = inner.state.lock().await;
    let label = format!("notification {method}");
    state.mapper.skip(&label);
}

/// `xAiSubagentFinishedNotice`: Grok's `subagent_finished` session notification (child
/// session, status, result text).
fn xai_subagent_finished(
    method: &str,
    params: &Value,
) -> Option<(String, &'static str, Option<String>)> {
    if !matches!(
        method,
        "x.ai/session_notification" | "_x.ai/session_notification" | "_x.ai/session/update"
    ) {
        return None;
    }
    let update = &params["update"];
    if update["sessionUpdate"] != "subagent_finished" {
        return None;
    }
    let child = update["child_session_id"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_owned();
    let status = match update["status"].as_str()? {
        "completed" => "completed",
        "failed" => "failed",
        "cancelled" => "cancelled",
        _ => return None,
    };
    let text = if status == "completed" {
        &update["output"]
    } else {
        &update["error"]
    };
    let result = text
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    Some((child, status, result))
}

/// Grok's prompt completion (`makeXAiPromptCompletionRuntime`): `prompt_complete`, or a
/// `turn_completed` session notification that names the prompt. The outcome follows
/// `promptResponseFromXAi` and `xAiPromptFailure`.
fn xai_prompt_complete(method: &str, params: &Value) -> Option<(String, PromptOutcome)> {
    let (prompt_id, stop_reason, agent_result) = match method {
        "x.ai/session/prompt_complete" | "_x.ai/session/prompt_complete" => (
            params["promptId"].as_str()?.to_owned(),
            params["stopReason"].as_str().map(str::to_owned),
            params.get("agentResult").cloned(),
        ),
        "x.ai/session_notification" | "_x.ai/session_notification" | "_x.ai/session/update" => {
            let update = &params["update"];
            if update["sessionUpdate"] != "turn_completed" {
                return None;
            }
            let id = update["prompt_id"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    update["promptId"]
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                })?;
            if id.starts_with("task-completed-") {
                return None;
            }
            let stop = update["stop_reason"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    update["stopReason"]
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                })
                .map(str::to_owned);
            (id.to_owned(), stop, update.get("agent_result").cloned())
        }
        _ => return None,
    };
    let outcome = match stop_reason.as_deref() {
        Some("rate_limit") => PromptOutcome::Failed {
            message: "Grok usage limit reached. Try again later.".into(),
            code: Some(-32003),
        },
        Some("error") => PromptOutcome::Failed {
            message: agent_result
                .as_ref()
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map_or_else(
                    || "Grok ended the turn with an error.".to_owned(),
                    str::to_owned,
                ),
            code: Some(-32603),
        },
        // `normalizeXAiStopReason`.
        Some(r @ ("cancelled" | "end_turn" | "max_tokens" | "max_turn_requests" | "refusal")) => {
            PromptOutcome::Stopped(r.to_owned())
        }
        _ => PromptOutcome::Stopped("end_turn".into()),
    };
    Some((prompt_id, outcome))
}

/// `acpMcpContext` + `sessionMcpServers` for each `/mcp` server (see
/// `Inner::session_mcp_servers`).
pub(crate) fn apply_thread_environment(
    env: &mut Vec<(String, String)>,
    thread_id: &str,
    servers: &[McpServer],
    command: &str,
) {
    let Some(server) = servers.iter().find(|s| s.name == "conn") else {
        return;
    };
    let Some((_, auth)) = server
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
    else {
        return;
    };
    for (name, value) in [
        ("T3CODE_THREAD_ID", thread_id),
        ("T3_ACP_MCP_NODE", command),
        ("T3_ACP_MCP_ENDPOINT", server.url.as_str()),
        ("T3_ACP_MCP_AUTHORIZATION", auth),
        // The stdio bridge prefers this one: a persisted MCP entry from another thread can
        // still carry its own `T3_ACP_MCP_AUTHORIZATION`, but never this name.
        ("CONN_ACP_MCP_AUTHORIZATION", auth),
    ] {
        env.retain(|(k, _)| k != name);
        env.push((name.to_owned(), value.to_owned()));
    }
}

fn acp_native_thread_id(thread: &ProviderThread) -> ProviderResult<&str> {
    thread
        .native_thread_ref
        .as_ref()
        .and_then(|native| native.native_id.as_deref())
        .filter(|id| !id.trim().is_empty())
        .ok_or_else(|| protocol_error("Missing native ACP session ID"))
}

fn supports_snapshots(initialize: &Value) -> bool {
    initialize["agentCapabilities"]["loadSession"] == true
        || initialize["capabilities"]["session"]["load"].is_object()
}

fn grok_window(setup: &Value, initialize: &Value, model: &str) -> Option<u64> {
    let models = setup["models"]["availableModels"]
        .as_array()
        .or_else(|| initialize["_meta"]["modelState"]["availableModels"].as_array())?;
    models.iter().find(|m| m["modelId"] == model)?["_meta"]["totalContextTokens"]
        .as_u64()
        .filter(|n| *n > 0)
}

fn mcp_entries(
    flavor: &Flavor,
    servers: &[McpServer],
    self_command: &str,
    initialize: &Value,
) -> Vec<J> {
    let http = initialize["agentCapabilities"]["mcpCapabilities"]["http"] == true
        || !initialize["capabilities"]["session"]["mcp"]["http"].is_null();
    servers
        .iter()
        .map(|server| {
            let authorization = server
                .headers
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case("authorization"))
                .map(|(_, value)| value.clone())
                .unwrap_or_default();
            if flavor.mcp_over_http && http {
                return obj()
                    .with("type", "http")
                    .with("name", server.name.clone())
                    .with("url", server.url.clone())
                    .with(
                        "headers",
                        J::Arr(vec![
                            obj()
                                .with("name", "Authorization")
                                .with("value", authorization),
                        ]),
                    );
            }
            let env = |name: &str, value: String| obj().with("name", name).with("value", value);
            let mut vars = vec![
                // T3 sets it so an Electron executable runs as Node; this server's
                // binary ignores it. Kept so the agent sees T3's environment list.
                env("ELECTRON_RUN_AS_NODE", "1".into()),
                env("T3_ACP_MCP_ENDPOINT", server.url.clone()),
            ];
            // Without it the bridge reads `CONN_ACP_MCP_AUTHORIZATION` from the agent's own
            // environment (`apply_thread_environment`).
            if !flavor.mcp_credential_from_process_env {
                vars.push(env("T3_ACP_MCP_AUTHORIZATION", authorization));
            }
            obj()
                .with("name", server.name.clone())
                .with("command", self_command.to_owned())
                .with("args", J::Arr(vec![J::from("acp-mcp-bridge")]))
                .with("env", J::Arr(vars))
        })
        .collect()
}

impl Session for AcpSession {
    fn provider_session_id(&self) -> &ProviderSessionId {
        &self.id
    }

    fn ensure_thread(
        &self,
        input: EnsureThreadInput,
    ) -> BoxFuture<'_, ProviderResult<ProviderThread>> {
        Box::pin(async move {
            let _transition = self.inner.activation.lock().await;
            let mut state = self.inner.state.lock().await;
            state.app_thread = Some(input.thread_id.as_str().to_owned());
            let Some(session_id) = state.session_id.clone() else {
                return Err(protocol_error("ACP runtime did not produce a session id"));
            };
            let thread = state
                .mapper
                .make_provider_thread(input.thread_id.as_str(), &session_id);
            from_json(thread).map_err(|e| protocol_error(format!("provider thread: {e}")))
        })
    }

    fn rollback_thread(
        &self,
        input: conn_provider::RollbackThreadInput,
    ) -> BoxFuture<'_, ProviderResult<conn_provider::ThreadSnapshot>> {
        Box::pin(async move {
            let _transition = self.inner.activation.lock().await;
            let app_thread_id = input
                .provider_thread
                .app_thread_id
                .as_deref()
                .unwrap_or_default()
                .to_owned();
            let session_id = match self.inner.start_fresh_session(&app_thread_id).await {
                Ok(id) => id,
                Err(_) => self.inner.start_fresh_session(&app_thread_id).await?,
            };
            let mut state = self.inner.state.lock().await;
            let thread = state
                .mapper
                .make_provider_thread(&app_thread_id, &session_id);
            let provider_thread: ProviderThread =
                from_json(thread).map_err(|e| protocol_error(format!("provider thread: {e}")))?;
            Ok(conn_provider::ThreadSnapshot {
                provider_thread,
                provider_turns: Vec::new(),
                messages: Vec::new(),
                reasoning_message_ids: Vec::new(),
                runtime_requests: Vec::new(),
            })
        })
    }

    fn resume_thread(
        &self,
        input: ResumeThreadInput,
    ) -> BoxFuture<'_, ProviderResult<ProviderThread>> {
        Box::pin(async move {
            let mut thread = to_json(&input.provider_thread);
            let inner = &self.inner;
            let _transition = inner.activation.lock().await;
            inner.ensure_active_thread(&input.provider_thread).await?;
            thread["providerSessionId"] = json!(self.inner.config.provider_session_id);
            thread["status"] = json!("idle");
            from_json(thread).map_err(|e| protocol_error(format!("provider thread: {e}")))
        })
    }

    fn start_turn(&self, input: TurnInput) -> BoxFuture<'_, ProviderResult<()>> {
        Box::pin(async move {
            let run_id = input.run_id.as_str().to_owned();
            let result = Box::pin(self.start_turn_checked(input)).await;
            let mut abandoned = self
                .inner
                .abandoned_run
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if abandoned.as_deref() == Some(run_id.as_str()) {
                *abandoned = None;
            }
            result
        })
    }

    fn read_thread_snapshot(
        &self,
        thread: ProviderThread,
    ) -> BoxFuture<'_, ProviderResult<conn_provider::ThreadSnapshot>> {
        Box::pin(async move {
            let inner = &self.inner;
            let native = acp_native_thread_id(&thread)?;
            if thread.driver != inner.config.flavor.driver
                || thread.provider_instance_id != inner.config.instance_id
            {
                return Err(protocol_error(
                    "The snapshot belongs to another provider instance",
                ));
            }
            let _transition = inner.activation.lock().await;
            let mut uncached = inner.restart_if_needed(native, true).await?;
            let mut state = inner.state.lock().await;
            if state.closed {
                return Err(ProviderError::SessionStopped);
            }
            if !state.snapshot_enabled {
                return Err(ProviderError::Unsupported {
                    operation: "read_thread_snapshot",
                });
            }
            if uncached.is_none()
                && (state.session_id.as_deref() != Some(native)
                    || state.snapshot_needs_load
                    || state.snapshot.needs_load())
            {
                let connection = state
                    .runtime
                    .as_ref()
                    .ok_or(ProviderError::SessionStopped)?
                    .connection
                    .clone();
                let initialize = state.initialize.clone();
                drop(state);
                uncached = inner
                    .activate_running(&connection, &initialize, native, true)
                    .await?;
                state = inner.state.lock().await;
            }
            if state.closed || state.session_id.as_deref() != Some(native) {
                return Err(ProviderError::SessionStopped);
            }
            if let Some(transcript) = uncached {
                let app_thread = state.app_thread.clone();
                let session_id = inner.config.provider_session_id.clone();
                drop(state);
                drop(_transition);
                return tokio::task::spawn_blocking(move || {
                    transcript.read(&thread, &session_id, app_thread.as_deref())
                })
                .await
                .map_err(|e| {
                    protocol_error(format!("Could not assemble the ACP transcript: {e}"))
                })?;
            }
            state.snapshot.read(
                &thread,
                &inner.config.provider_session_id,
                state.app_thread.as_deref(),
            )
        })
    }

    fn fork_thread(
        &self,
        input: conn_provider::ForkThreadInput,
    ) -> BoxFuture<'_, ProviderResult<ProviderThread>> {
        Box::pin(async move {
            if !self.inner.config.flavor.native_fork {
                return Err(ProviderError::Unsupported {
                    operation: "fork_thread",
                });
            }
            let source = to_json(&input.source_provider_thread);
            let native = source["nativeThreadRef"]["nativeId"]
                .as_str()
                .filter(|id| !id.is_empty())
                .ok_or_else(|| protocol_error("The fork source has no native ACP session id"))?;
            let inner = &self.inner;
            if source["driver"] != inner.config.flavor.driver
                || source["providerInstanceId"] != inner.config.instance_id
            {
                return Err(protocol_error(
                    "The fork source belongs to another provider instance",
                ));
            }
            if let Some(turn) = &input.provider_turn_id {
                let turns: Vec<_> = input
                    .source_provider_turns
                    .iter()
                    .map(to_json)
                    .filter(|t| t["providerThreadId"] == source["id"])
                    .collect();
                let head = turns.iter().map(|t| t["ordinal"].as_u64()).max().flatten();
                if !turns.iter().any(|t| {
                    t["id"] == turn.as_str() && t["ordinal"].as_u64() == head && head.is_some()
                }) {
                    return Err(protocol_error(
                        "This ACP agent can only fork the native conversation head",
                    ));
                }
            }
            let _activation = inner.activation.lock().await;
            let mut s = inner.state.lock().await;
            if s.closed || s.mapper.has_turn() {
                return Err(protocol_error(
                    "Cannot fork while the ACP session is busy or closed",
                ));
            }
            if !s.initialize["agentCapabilities"]["sessionCapabilities"]["fork"].is_object()
                && !s.initialize["capabilities"]["session"]["fork"].is_object()
            {
                return Err(ProviderError::Unsupported {
                    operation: "fork_thread",
                });
            }
            let connection = s
                .runtime
                .as_ref()
                .ok_or(ProviderError::SessionStopped)?
                .connection
                .clone();
            let params = inner.session_setup_params(&s.initialize, Some(native));
            let initialize = s.initialize.clone();
            let generation = s.generation;
            s.activation_epoch += 1;
            drop(s);
            let setup = setup_call_authenticating(
                &connection,
                &initialize,
                inner.config.auth_method.as_deref(),
                "session/fork",
                params,
            )
            .await
            .map_err(|(operation, e)| failed(inner.config.flavor, operation, &e))?;
            let child = setup["sessionId"]
                .as_str()
                .filter(|id| !id.trim().is_empty() && *id != native)
                .ok_or_else(|| protocol_error("session/fork returned no new native session"))?
                .to_owned();
            let mut s = inner.state.lock().await;
            if s.closed || s.generation != generation {
                return Err(ProviderError::SessionStopped);
            }
            s.snapshot = Default::default();
            // A native fork includes its parent's transcript. ACP fork does not send it.
            s.snapshot_needs_load = true;
            s.session_id = Some(child.clone());
            s.mapper.set_root_session(&child);
            s.mapper.model_window = grok_window(&setup, &s.initialize, &inner.config.model);
            s.setup = setup;
            s.commands = None;
            s.active_model = None;
            s.previous_mode = None;
            s.instruction_state = None;
            s.delivered_context.clear();
            s.delivered_notes = None;
            let mut thread = s
                .mapper
                .make_provider_thread(input.target_thread_id.as_str(), &child);
            thread["ownerNodeId"] = json!(input.owner_node_id.as_ref().map(|id| id.as_str()));
            thread["forkedFrom"] = json!({"providerThreadId": source["id"]});
            if let Some(turn) = &input.provider_turn_id {
                thread["forkedFrom"]["providerTurnId"] = json!(turn.as_str());
            }
            s.mapper.remember_thread(&thread);
            from_json(thread).map_err(|e| protocol_error(format!("forked provider thread: {e}")))
        })
    }

    fn has_pending_background_work(&self) -> bool {
        self.inner
            .pending_background
            .load(std::sync::atomic::Ordering::Acquire)
    }

    fn await_background_tasks(
        &self,
        input: conn_provider::AwaitBackgroundTasksInput,
    ) -> BoxFuture<'_, ProviderResult<Vec<String>>> {
        Box::pin(async move {
            let inner = &self.inner;
            if inner.config.flavor.tool_outlives_prompt.is_none() {
                return Err(ProviderError::Unsupported {
                    operation: "await_background_tasks",
                });
            }
            let thread = to_json(&input.provider_thread);
            let Some(native) = thread["nativeThreadRef"]["nativeId"].as_str() else {
                return Ok(Vec::new());
            };
            let mut state = inner.state.lock().await;
            let (matched, outs) =
                state
                    .mapper
                    .await_background_tasks(native, &input.task_ids, input.awaited);
            inner.deliver_and_unlock(state, outs).await;
            Ok(matched)
        })
    }

    fn steer_turn(&self, input: conn_provider::SteerInput) -> BoxFuture<'_, ProviderResult<()>> {
        Box::pin(async move {
            let inner = &self.inner;
            // Scope FIFO steer serialization to Antigravity only so Grok `_x.ai/interject`
            // RPCs never block behind an earlier slow interjection.
            let _steer_guard = if inner.config.flavor.driver == crate::antigravity::DRIVER {
                Some(inner.steer_serial.lock().await)
            } else {
                None
            };
            let attachments: Vec<_> = input.message.attachments.iter().map(to_json).collect();
            let images = inner.image_blocks(&attachments).await?;
            let text = inner
                .attachment_text(&input.message.text, &attachments)
                .await?;
            let mut state = inner.state.lock().await;
            if state.mapper.current_provider_turn_id() != Some(input.provider_turn_id.as_str())
                || state.mapper.turn_interrupted()
                || state.pending_superseded_settle.is_some()
            {
                return Err(protocol_error("The ACP turn is no longer active"));
            }
            if inner.config.flavor.driver == "grok" {
                let connection = state
                    .runtime
                    .as_ref()
                    .ok_or(ProviderError::SessionStopped)?
                    .connection
                    .clone();
                let native = state
                    .session_id
                    .clone()
                    .ok_or(ProviderError::SessionStopped)?;
                let entries: Vec<_> = input
                    .app_context
                    .into_iter()
                    .filter(|e| {
                        !input.message.text.trim_start().starts_with('/')
                            && !state.effective_context_matches(&e.key, &e.text)
                    })
                    .collect();
                let notes: Vec<_> = entries
                    .iter()
                    .map(|e| format!("<external_{0}>{1}</external_{0}>", e.key, e.text))
                    .collect();
                let text = if notes.is_empty() {
                    text
                } else {
                    [notes.join("\n"), text].join("\n\n")
                };
                let params = obj()
                    .with("sessionId", native)
                    .with("text", text)
                    .with_opt("content", (!images.is_empty()).then_some(J::Arr(images)));
                let generation = state.generation;
                let epoch = state.activation_epoch;
                let compaction_marker = state.mapper.compaction_marker();
                let compaction_epoch = state.mapper.compaction_epoch();
                let seq = state.next_delivery_seq();
                let delivery_id = -i64::try_from(seq).unwrap_or(i64::MAX);
                state.set_delivery(
                    delivery_id,
                    Delivery {
                        seq,
                        app_context: entries.clone(),
                        instruction_state: None,
                        notes: None,
                        compaction_marker,
                        compaction_epoch,
                    },
                );
                drop(state);
                let reply = connection.setup_call("_x.ai/interject", params).await;
                let reply = match reply {
                    Ok(reply) if reply["result"]["status"] == "queued" => Ok(reply),
                    Ok(_) => Err(protocol_error("Grok did not queue the interjection")),
                    Err(e) => Err(failed(inner.config.flavor, "_x.ai/interject", &e)),
                };
                let mut state = inner.state.lock().await;
                if state.generation == generation && state.activation_epoch == epoch {
                    let _ = state.take_delivery(Some(delivery_id));
                }
                let _reply = reply?;
                if state.generation == generation && state.activation_epoch == epoch {
                    state.commit_delivery(Delivery {
                        seq,
                        app_context: entries,
                        instruction_state: None,
                        notes: None,
                        compaction_marker,
                        compaction_epoch,
                    });
                }
                return Ok(());
            }
            if !crate::antigravity::version_triple(
                state.initialize["agentInfo"]["version"].as_str(),
            )
            .is_some_and(|v| v >= [1, 5, 0])
            {
                return Err(ProviderError::Unsupported {
                    operation: "steer_turn",
                });
            }
            // Wait for attributable peer admission evidence on the initial prompt without
            // discarding `initial_prompt` / `retry_prompt` on timeout.
            let mut admission_deadline = None;
            loop {
                if state.closed
                    || state.mapper.current_provider_turn_id()
                        != Some(input.provider_turn_id.as_str())
                    || state.mapper.turn_interrupted()
                    || state.pending_superseded_settle.is_some()
                {
                    return Err(protocol_error("The ACP turn is no longer active"));
                }
                if let Some(changed) = state.prompt_settling.clone() {
                    let notified = changed.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    drop(state);
                    notified.await;
                    state = inner.state.lock().await;
                    continue;
                }
                match &state.initial_prompt {
                    InitialPrompt::Ready { .. } => break,
                    InitialPrompt::Pending { retrying: true, .. } => {
                        return Err(protocol_error(
                            "An earlier Antigravity message is awaiting delivery",
                        ));
                    }
                    InitialPrompt::Pending {
                        retrying: false,
                        changed,
                        ..
                    } => {
                        // agy no longer echoes a prompt, so admission evidence is its first
                        // execution, which can take many seconds. Wait for it, for a busy
                        // decline, or for the turn to end; each changes this state.
                        let deadline = *admission_deadline
                            .get_or_insert_with(|| tokio::time::Instant::now() + STEER_ACK_TIMEOUT);
                        if tokio::time::Instant::now() >= deadline {
                            return Err(protocol_error(
                                "An earlier Antigravity message is awaiting delivery",
                            ));
                        }
                        let changed = changed.clone();
                        let notified = changed.notified();
                        tokio::pin!(notified);
                        notified.as_mut().enable();
                        drop(state);
                        tokio::select! {
                            () = &mut notified => {}
                            () = tokio::time::sleep(INITIAL_PROMPT_RECHECK) => {}
                            () = tokio::time::sleep_until(deadline) => {}
                        }
                        state = inner.state.lock().await;
                    }
                }
            }
            let connection = state
                .runtime
                .as_ref()
                .ok_or(ProviderError::SessionStopped)?
                .connection
                .clone();
            let native = state
                .session_id
                .clone()
                .ok_or(ProviderError::SessionStopped)?;
            let compaction_marker = state.mapper.compaction_marker();
            let compaction_epoch = state.mapper.compaction_epoch();
            let entries: Vec<_> = input
                .app_context
                .into_iter()
                .filter(|e| {
                    !input.message.text.trim_start().starts_with('/')
                        && !state.effective_context_matches(&e.key, &e.text)
                })
                .collect();
            let notes: Vec<_> = entries
                .iter()
                .map(|e| format!("<external_{0}>{1}</external_{0}>", e.key, e.text))
                .collect();
            let mut text_blocks = notes.clone();
            let main_block_idx = (!text.is_empty()).then(|| {
                let idx = text_blocks.len();
                text_blocks.push(text.clone());
                idx
            });
            let echoes: Vec<String> =
                build_echo_candidates(&text_blocks, main_block_idx, &[&input.message.text, &text])
                    .into_iter()
                    .filter(|candidate| state.prompt_texts.insert(candidate.clone()))
                    .collect();
            for block in &notes {
                if !block.is_empty() {
                    state.prompt_texts.insert(block.clone());
                }
            }
            let mut blocks: Vec<_> = notes
                .into_iter()
                .map(|s| obj().with("type", "text").with("text", s))
                .collect();
            blocks.push(obj().with("type", "text").with("text", text));
            blocks.extend(images);
            let params = obj()
                .with("sessionId", native)
                .with("prompt", J::Arr(blocks));
            let message_id = input.message.message_id.as_str().to_owned();
            let delivery = Delivery {
                seq: state.next_delivery_seq(),
                app_context: entries,
                instruction_state: None,
                notes: None,
                compaction_marker,
                compaction_epoch,
            };
            if state.pending_steer.is_some() {
                state.queued_steers.push_back(QueuedSteer {
                    message_id: message_id.clone(),
                    params,
                    echoes,
                    delivery,
                });
                let outs = state.mapper.on_steer_dispatched(&message_id);
                inner.deliver_and_unlock(state, outs).await;
                return Ok(());
            }
            let request = connection
                .send("session/prompt", params.clone())
                .await
                .ok_or(ProviderError::SessionStopped)?;
            state.echo_state.reset();
            state.echo_message_id = None;
            state.last_progress = tokio::time::Instant::now();
            state.mapper.hold_for_steer();
            state.pending_steer = Some(PendingSteer {
                request,
                message_id: message_id.clone(),
                params,
                echoes,
                delivery,
                accepted: None,
                previous_reply: None,
                retry_timer: None,
                busy_deadline: None,
            });
            let outs = state.mapper.on_steer_dispatched(&message_id);
            inner.deliver_and_unlock(state, outs).await;
            Ok(())
        })
    }

    /// Stop ended the run before the agent accepted the turn: the start finishes the step it
    /// is in (an agent restart is not cut short, so no half-started process is left) and
    /// sends nothing more, no prompt, as T3's interrupted `startTurn` sends none.
    fn abandon_turn_start(&self, input: conn_provider::AbandonTurnStartInput) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            *self
                .inner
                .abandoned_run
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                Some(input.run_id.as_str().to_owned());
        })
    }

    fn stop_background_work(&self, input: InterruptInput) -> BoxFuture<'_, ProviderResult<()>> {
        Box::pin(async move {
            let inner = &self.inner;
            let thread = to_json(&input.provider_thread);
            let mut state = inner.state.lock().await;
            if state.mapper.has_turn()
                || !state.mapper.pending_background_work()
                || thread["providerInstanceId"] != inner.config.instance_id
                || thread["nativeThreadRef"]["nativeId"].as_str() != state.session_id.as_deref()
            {
                return Ok(());
            }
            let runtime = state.runtime.take();
            state.clear_prompt_settlement();
            state.generation += 1;
            state.restart_required = true;
            let outs = state.mapper.stop_background_work();
            let _ = inner.queue_outs(&mut state, outs, true);
            inner
                .pending_background
                .store(false, std::sync::atomic::Ordering::Release);
            drop(state);
            if let Some(runtime) = runtime {
                runtime.stopper.stop(StopKind::Terminate).await;
            }
            inner.drain_events(false).await;
            Ok(())
        })
    }

    fn interrupt_turn(&self, input: InterruptInput) -> BoxFuture<'_, ProviderResult<()>> {
        Box::pin(async move {
            let inner = &self.inner;
            let mut state = inner.state.lock().await;
            if state.mapper.current_provider_turn_id() != Some(input.provider_turn_id.as_str()) {
                return Ok(());
            }
            let mut cancel_replies = Vec::new();
            let mut non_reply_outs = Vec::new();
            for out in state.mapper.interrupt() {
                match out {
                    Out::Reply { id, result } => cancel_replies.push((id, result)),
                    other => non_reply_outs.push(other),
                }
            }
            state.initial_prompt.clear();
            match inner.config.flavor.stop {
                StopStyle::KillProcessGroup => {
                    state.abort_pending_superseded_settle();
                    let _ = inner.queue_outs(&mut state, non_reply_outs, true);
                    // Finalize before the kill, as T3 does for a hard restart.
                    let outs = state.mapper.finalize("interrupted", None);
                    let _ = inner.queue_outs(&mut state, outs, true);
                    state.active_prompt = None;
                    state.restart_required = true;
                    state.clear_prompt_settlement();
                    state.generation += 1;
                    let runtime = state.runtime.take();
                    let (done_tx, done_rx) = oneshot::channel();
                    let inner_owned = inner.clone();
                    tokio::spawn(async move {
                        if let Some(runtime) = runtime {
                            if !cancel_replies.is_empty() {
                                let _ = tokio::time::timeout(KILL_REPLY_FLUSH_TIMEOUT, async {
                                    for (id, result) in cancel_replies {
                                        if !runtime.connection.reply_flushed(&id, result).await {
                                            break;
                                        }
                                    }
                                })
                                .await;
                            }
                            runtime.stopper.stop(StopKind::Terminate).await;
                        }
                        inner_owned.drain_events(false).await;
                        let _ = done_tx.send(Ok(()));
                    });
                    drop(state);
                    done_rx.await.unwrap_or(Ok(()))
                }
                StopStyle::Cancel => {
                    // Stop the grace timer, mark the hold as cancelling, and stash any non-wire
                    // cancellation events without awaiting event delivery while holding `state`:
                    // a full bounded provider-event channel must not block wire cancels
                    // (permission-cancel replies / `session/cancel`) or starve `close()` / EOF.
                    // The wire-write + settlement tail runs in a spawned owner task so dropping
                    // the caller's `interrupt_turn` future never strands `cancelling = true` or
                    // drops `OwnedSendingGuard` before `session/cancel` flushes to child stdin.
                    let (grace_generation, sending_guard) =
                        if let Some(pending) = state.pending_superseded_settle.as_mut() {
                            if let Some(timer) = pending.timer.take() {
                                timer.abort();
                            }
                            pending.cancelling = true;
                            pending.outcome = PromptOutcome::Stopped("cancelled".to_owned());
                            pending.pre_terminal_outs.extend(non_reply_outs);
                            (Some(pending.generation), None)
                        } else {
                            state.pending_interrupt_outs.extend(non_reply_outs);
                            (None, Some(OwnedSendingGuard::acquire(inner.clone())))
                        };
                    inner.pending_background.store(
                        state.mapper.pending_background_work(),
                        std::sync::atomic::Ordering::Release,
                    );
                    let session_id = state.session_id.clone().unwrap_or_default();
                    let connection = state.runtime.as_ref().map(|r| r.connection.clone());
                    let (done_tx, done_rx) = oneshot::channel();
                    let inner_owned = inner.clone();
                    let turn_id = input.provider_turn_id;
                    tokio::spawn(async move {
                        let notified = if let Some(connection) = connection {
                            let mut ok = true;
                            for (id, result) in cancel_replies {
                                if !connection.reply_flushed(&id, result).await {
                                    ok = false;
                                    break;
                                }
                            }
                            if ok {
                                let params = obj().with("sessionId", session_id).with_opt(
                                    "_meta",
                                    inner_owned.config.flavor.cancel_meta.map(|m| m()),
                                );
                                connection.notify_flushed("session/cancel", params).await
                            } else {
                                false
                            }
                        } else {
                            false
                        };
                        drop(sending_guard);
                        if let Some(generation) = grace_generation {
                            {
                                let mut state = inner_owned.state.lock().await;
                                if state.generation == generation
                                    && state.mapper.current_provider_turn_id()
                                        == Some(turn_id.as_str())
                                {
                                    inner_owned.flush_pending_superseded_settle_queued(
                                        &mut state, false, false,
                                    );
                                }
                            }
                            inner_owned.drain_events(false).await;
                            let res = if notified {
                                Ok(())
                            } else {
                                Err(ProviderError::SessionStopped)
                            };
                            let _ = done_tx.send(res);
                            return;
                        }
                        {
                            let mut state = inner_owned.state.lock().await;
                            if inner_owned.can_flush_interrupt_outs()
                                && !state.pending_interrupt_outs.is_empty()
                            {
                                let _ = inner_owned.queue_outs(&mut state, Vec::new(), true);
                            }
                        }
                        inner_owned.drain_events(false).await;
                        let deadline = tokio::time::Instant::now() + STOP_CONFIRM_TIMEOUT;
                        loop {
                            if done_tx.is_closed() {
                                return;
                            }
                            if !inner_owned.state.lock().await.mapper.has_turn() {
                                let _ = done_tx.send(Ok(()));
                                return;
                            }
                            if tokio::time::Instant::now() >= deadline {
                                // The agent still owns the requests. Keep a pending steer's
                                // reply tracking and watchdog until it replies or stops.
                                let _ = done_tx.send(Err(ProviderError::InterruptTimeout {
                                    timeout_ms: STOP_CONFIRM_TIMEOUT
                                        .as_millis()
                                        .try_into()
                                        .unwrap_or(u64::MAX),
                                }));
                                return;
                            }
                            tokio::time::sleep(Duration::from_millis(20)).await;
                        }
                    });
                    drop(state);
                    done_rx.await.unwrap_or(Err(ProviderError::SessionStopped))
                }
            }
        })
    }

    fn respond_to_runtime_request(
        &self,
        input: RuntimeRequestResponse,
    ) -> BoxFuture<'_, ProviderResult<()>> {
        Box::pin(async move {
            let inner = &self.inner;
            let mut state = inner.state.lock().await;
            let decision = input
                .decision
                .and_then(|d| serde_json::to_value(d).ok())
                .and_then(|v| v.as_str().map(str::to_owned));
            let answers = input.answers.as_ref().map(to_json);
            let outs = state
                .mapper
                .respond(
                    input.request_id.as_str(),
                    decision.as_deref(),
                    answers.as_ref(),
                )
                .ok_or_else(|| {
                    protocol_error(format!(
                        "No pending ACP runtime request {} (or it needs a decision)",
                        input.request_id.as_str()
                    ))
                })?;
            inner.deliver_and_unlock(state, outs).await;
            Ok(())
        })
    }

    fn close(&self) -> BoxFuture<'_, Closed> {
        Box::pin(async move {
            let inner = &self.inner;
            let (connection, session_id, can_close, stop) = {
                let mut state = inner.state.lock().await;
                if state.closed {
                    return Closed::RuntimeStopped;
                }
                state.closed = true;
                if state.pending_superseded_settle.is_some() {
                    inner.flush_pending_superseded_settle_queued(&mut state, false, true);
                }
                state.pending_steer.take();
                state.queued_steers.clear();
                state.abort_pending_superseded_settle();
                state.superseded_requests.clear();
                state.incomplete_turn_usage = false;
                state.mapper.clear_steer_hold();
                state.initial_prompt.clear();
                state.echo_state.reset();
                state.echo_message_id = None;
                state.trailing_echo_blocks.clear();
                state.deliveries.clear();
                if let Some(timer) = state.prompt_watchdog.take() {
                    timer.abort();
                }
                if let Some(timer) = state.flush_timer.take() {
                    timer.abort();
                }
                if let Some(timer) = state.subagent_flush_timer.take() {
                    timer.abort();
                }
                state.detached_requests.clear();
                let outs = state.mapper.close_background();
                let _ = inner.queue_outs(&mut state, outs, true);
                let can_close =
                    !state.initialize["agentCapabilities"]["sessionCapabilities"]["close"]
                        .is_null()
                        || !state.initialize["capabilities"]["session"].is_null();
                let runtime = state.runtime.take();
                state.clear_prompt_settlement();
                state.generation += 1;
                let (connection, stop) = match runtime {
                    Some(runtime) => (Some(runtime.connection.clone()), Some(runtime.stopper)),
                    None => (None, state.stopper.clone()),
                };
                (connection, state.session_id.clone(), can_close, stop)
            };
            if let (Some(connection), Some(session_id), true) = (connection, session_id, can_close)
            {
                let _ = tokio::time::timeout(
                    STOP_CONFIRM_TIMEOUT,
                    connection.call("session/close", obj().with("sessionId", session_id)),
                )
                .await;
            }
            inner.stop_cancelled_spawn().await;
            if let Some(stop) = stop {
                stop.stop(StopKind::Kill).await;
            }
            // Atomically clears `state.events = None` in the same critical section that observes
            // `pending_events.is_empty()` so no late event can be lost between drain and close.
            inner.drain_events(true).await;
            // One agent process per session.
            Closed::RuntimeStopped
        })
    }

    fn set_mcp_servers(&self, _servers: Vec<McpServer>) -> BoxFuture<'_, ProviderResult<()>> {
        // ACP declares MCP servers at session setup; T3 passes them at open only.
        Box::pin(async {
            Err(ProviderError::Unsupported {
                operation: "set_mcp_servers",
            })
        })
    }
}

impl Drop for AcpSession {
    fn drop(&mut self) {
        // A session dropped without `close`: its runtime's `Process` (inside `stop`) kills the
        // agent when the boxed closure drops with the state.
    }
}

/// A clock for real sessions.
pub(crate) fn system_env() -> Box<dyn Env + Sync> {
    Box::new(SystemEnv)
}

#[cfg(test)]
mod spawn_tests {
    use std::sync::atomic::{AtomicBool, Ordering::SeqCst};

    use super::*;

    fn config() -> Config {
        Config {
            flush_interval: None,
            finalize_debounce: FINALIZE_DEBOUNCE,
            #[cfg(feature = "fixture-replay")]
            deferred_finalize_gate: None,
            flavor: &crate::flavor::GROK,
            instance_id: "grok".into(),
            provider_session_id: "s".into(),
            cwd: "/tmp".into(),
            runtime_mode: "full-access".into(),
            policy: json!({}),
            effort: None,
            model: String::new(),
            mcp_servers: Vec::new(),
            client_version: "0.0.0".into(),
            attachments_dir: None,
            auth_method: None,
            self_command: "/conn-server".into(),
            default_model: None,
            profile: None,
            app_data: None,
            skill_cli: None,
            observer: None,
            tool_results: None,
        }
    }

    /// The spawner may block (folders, `fork` and `exec`): it runs off the runtime thread.
    #[tokio::test(flavor = "current_thread")]
    async fn the_spawner_runs_off_the_runtime_thread() {
        let runtime_thread = std::thread::current().id();
        let seen = Arc::new(std::sync::Mutex::new(None));
        let record = seen.clone();
        let spawner: Spawner = Arc::new(move || {
            *crate::lock(&record) = Some(std::thread::current().id());
            Err(SpawnError::Setup("no agent"))
        });
        let (tx, _events) = mpsc::channel(8);
        let opened =
            AcpSession::open_with(config(), spawner, system_env(), tx, OpenControl::default())
                .await;
        assert!(opened.is_err());
        let spawned_on = *crate::lock(&seen);
        assert!(spawned_on.is_some(), "the spawner did not run");
        assert_ne!(spawned_on, Some(runtime_thread));
    }

    /// An open aborted while its spawn runs still owns what the spawn starts: it returns
    /// only after that agent is stopped.
    #[tokio::test(flavor = "current_thread")]
    async fn a_spawn_aborted_meanwhile_is_stopped_before_the_open_returns() {
        let (abort_tx, abort_rx) = tokio::sync::oneshot::channel::<()>();
        let abort_tx = std::sync::Mutex::new(Some(abort_tx));
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = std::sync::Mutex::new(release_rx);
        let stopped = Arc::new(AtomicBool::new(false));
        let released = Arc::new(AtomicBool::new(false));
        let (stop_flag, release_flag) = (stopped.clone(), released.clone());
        let spawner: Spawner = Arc::new(move || {
            if let Some(abort) = crate::lock(&abort_tx).take() {
                let _ = abort.send(());
            }
            // Only the abort releases the spawn; on the runtime thread it never could.
            let release = crate::lock(&release_rx).recv_timeout(Duration::from_secs(5));
            release_flag.store(release.is_ok(), SeqCst);
            let (writer, _) = mpsc::channel(1);
            let (_, events) = mpsc::channel(1);
            let stop_flag = stop_flag.clone();
            Ok(Spawned {
                profile_mcp_log: None,
                writer: writer.into(),
                events,
                stop: Box::new(move |_| Box::pin(async move { stop_flag.store(true, SeqCst) })),
            })
        });
        let control = OpenControl {
            abort: Some(Box::pin(async move {
                let _ = abort_rx.await;
                let _ = release_tx.send(());
            })),
            ..OpenControl::default()
        };
        let (tx, _events) = mpsc::channel(8);
        let opened = AcpSession::open_with(config(), spawner, system_env(), tx, control).await;
        assert!(matches!(opened, Err(OpenError::Aborted)));
        assert!(
            released.load(SeqCst),
            "the abort did not run during the spawn"
        );
        assert!(stopped.load(SeqCst), "the spawned agent was not stopped");
    }

    /// An agent whose startup output filled the event channel still stops when its open is
    /// aborted: nothing reads that channel, so the stop must not wait on it.
    #[cfg(unix)]
    #[tokio::test(flavor = "current_thread")]
    async fn an_aborted_spawn_with_a_full_event_channel_still_stops() {
        use conn_provider_support::process::{LaunchSpec, Process, wait_gone};
        let (abort_tx, abort_rx) = tokio::sync::oneshot::channel::<()>();
        let abort_tx = std::sync::Mutex::new(Some(abort_tx));
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = std::sync::Mutex::new(release_rx);
        let pid = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let spawned_pid = pid.clone();
        let spawner: Spawner = Arc::new(move || {
            let lines = EVENT_CAPACITY + 64;
            let spec = LaunchSpec {
                program: "sh".into(),
                args: vec![
                    "-c".into(),
                    format!(
                        "i=0; while [ $i -lt {lines} ]; do echo '{{}}'; i=$((i+1)); done; exec sleep 30"
                    ),
                ],
                ..LaunchSpec::default()
            };
            let (events_tx, events) = mpsc::channel(EVENT_CAPACITY);
            let process = Process::spawn(&spec, 1024, events_tx)?;
            spawned_pid.store(process.pid, SeqCst);
            // The output fills all the slots before the abort.
            std::thread::sleep(Duration::from_millis(300));
            if let Some(abort) = crate::lock(&abort_tx).take() {
                let _ = abort.send(());
            }
            // Only the abort releases the spawn, so the open is aborted while it runs.
            let _ = crate::lock(&release_rx).recv_timeout(Duration::from_secs(5));
            let writer = process.writer();
            Ok(Spawned {
                profile_mcp_log: None,
                writer,
                events,
                stop: Box::new(move |kind| Box::pin(crate::stop_process(process, kind))),
            })
        });
        let control = OpenControl {
            abort: Some(Box::pin(async move {
                let _ = abort_rx.await;
                let _ = release_tx.send(());
            })),
            ..OpenControl::default()
        };
        let (tx, _events) = mpsc::channel(8);
        let opened = tokio::time::timeout(
            Duration::from_secs(10),
            AcpSession::open_with(config(), spawner, system_env(), tx, control),
        )
        .await;
        assert!(
            matches!(opened, Ok(Err(OpenError::Aborted))),
            "the stop did not complete"
        );
        let pid = pid.load(SeqCst);
        assert!(pid > 0 && wait_gone(pid, Duration::from_secs(5)).await);
    }

    /// T3's `authenticateAfterRequired`, as Grok 1.0.106 asks for it with an external auth
    /// provider (`GROK_AUTH_PROVIDER_COMMAND`, the AI router's token): `session/new` answers
    /// -32000, the client authenticates with the advertised `grok.com` method and asks again.
    /// Frames recorded from the live run, ids and the token left out.
    #[tokio::test(flavor = "current_thread")]
    async fn session_new_authenticates_after_authentication_required() {
        let script = crate::replay_agent::Script::new(
            vec![
                json!({"type": "expect_outbound", "frame": {"kind": "request", "method": "initialize", "params": "<any>"}}),
                json!({"type": "emit_inbound", "frame": {"kind": "response", "method": "initialize",
                    "result": {"protocolVersion": 1, "agentCapabilities": {"loadSession": true},
                        "authMethods": [{"id": "grok.com", "name": "Grok", "description": "Sign in with Grok",
                            "_meta": {"external_provider": true}}]}}}),
                json!({"type": "expect_outbound", "frame": {"kind": "request", "method": "session/new", "params": "<any>"}}),
                json!({"type": "emit_inbound", "frame": {"kind": "response", "method": "session/new",
                    "error": {"code": -32000, "message": "Authentication required", "data": "no auth method id provided"}}}),
                json!({"type": "expect_outbound", "frame": {"kind": "request", "method": "authenticate",
                    "params": {"methodId": "grok.com"}}}),
                json!({"type": "emit_inbound", "frame": {"kind": "response", "method": "authenticate",
                    "result": {"_meta": {"auth_mode": "External"}}}}),
                json!({"type": "expect_outbound", "frame": {"kind": "request", "method": "session/new", "params": "<any>"}}),
                json!({"type": "emit_inbound", "frame": {"kind": "response", "method": "session/new",
                    "result": {"sessionId": "s1", "models": {"currentModelId": "grok-4.7", "availableModels": []}}}}),
            ],
            "/tmp",
        );
        let spawner: Spawner = Arc::new(move || {
            let (writer, events) = crate::replay_agent::spawn(script.clone());
            Ok(Spawned {
                profile_mcp_log: None,
                writer: writer.into(),
                events,
                stop: Box::new(|_| Box::pin(async {})),
            })
        });
        let (tx, _events) = mpsc::channel(64);
        let (session, _) = tokio::time::timeout(
            Duration::from_secs(10),
            AcpSession::open_with(config(), spawner, system_env(), tx, OpenControl::default()),
        )
        .await
        .expect("the open finished")
        .expect("the session opened after authenticate");
        assert_eq!(
            session.inner.state.lock().await.session_id.as_deref(),
            Some("s1")
        );
        session.close().await;
    }

    /// A signed-out Grok with no auth provider (1.0.77 and 1.0.106 in an empty HOME) offers
    /// only its browser sign-in, `grok.com` without `type` or `_meta`. Conn sends no
    /// `authenticate`, which would open a browser and hang, and fails at once with the agent's
    /// "Authentication required".
    #[tokio::test(flavor = "current_thread")]
    async fn a_signed_out_grok_is_not_sent_to_its_browser_sign_in() {
        let script = crate::replay_agent::Script::new(
            vec![
                json!({"type": "expect_outbound", "frame": {"kind": "request", "method": "initialize", "params": "<any>"}}),
                json!({"type": "emit_inbound", "frame": {"kind": "response", "method": "initialize",
                    "result": {"protocolVersion": 1, "agentCapabilities": {"loadSession": true},
                        "authMethods": [{"id": "grok.com", "name": "Grok", "description": "Sign in with Grok"}]}}}),
                json!({"type": "expect_outbound", "frame": {"kind": "request", "method": "session/new", "params": "<any>"}}),
                json!({"type": "emit_inbound", "frame": {"kind": "response", "method": "session/new",
                    "error": {"code": -32000, "message": "Authentication required", "data": "no auth method id provided"}}}),
            ],
            "/tmp",
        );
        let spawner: Spawner = Arc::new(move || {
            let (writer, events) = crate::replay_agent::spawn(script.clone());
            Ok(Spawned {
                profile_mcp_log: None,
                writer: writer.into(),
                events,
                stop: Box::new(|_| Box::pin(async {})),
            })
        });
        let (tx, _events) = mpsc::channel(64);
        let opened = tokio::time::timeout(
            Duration::from_secs(5),
            AcpSession::open_with(config(), spawner, system_env(), tx, OpenControl::default()),
        )
        .await
        .expect("the open failed at once, without waiting on a sign-in");
        let Err(error) = opened else {
            panic!("a signed-out agent must not open a session");
        };
        let text = format!("{error:?}");
        assert!(text.contains("Authentication required"), "{text}");
        assert!(text.contains("session/new"), "{text}");
    }

    fn scripted(frames: Vec<Value>) -> Spawner {
        let script = crate::replay_agent::Script::new(frames, "/tmp");
        Arc::new(move || {
            let (writer, events) = crate::replay_agent::spawn(script.clone());
            Ok(Spawned {
                profile_mcp_log: None,
                writer: writer.into(),
                events,
                stop: Box::new(|_| Box::pin(async {})),
            })
        })
    }

    fn grok_router_init() -> Vec<Value> {
        vec![
            json!({"type": "expect_outbound", "frame": {"kind": "request", "method": "initialize", "params": "<any>"}}),
            json!({"type": "emit_inbound", "frame": {"kind": "response", "method": "initialize",
                "result": {"protocolVersion": 1, "agentCapabilities": {},
                    "authMethods": [{"id": "grok.com", "name": "Grok", "_meta": {"external_provider": true}}]}}}),
            json!({"type": "expect_outbound", "frame": {"kind": "request", "method": "session/new", "params": "<any>"}}),
            json!({"type": "emit_inbound", "frame": {"kind": "response", "method": "session/new",
                "error": {"code": -32000, "message": "Authentication required"}}}),
            json!({"type": "expect_outbound", "frame": {"kind": "request", "method": "authenticate",
                "params": {"methodId": "grok.com"}}}),
        ]
    }

    /// Grok quotes a failing `GROK_AUTH_PROVIDER_COMMAND` and its error in the `authenticate`
    /// error. That text goes through the redaction every ACP failure gets, labelled
    /// `authenticate`.
    #[tokio::test(flavor = "current_thread")]
    async fn a_failed_authenticate_is_redacted_and_labelled() {
        let mut frames = grok_router_init();
        frames.push(json!({"type": "emit_inbound", "frame": {"kind": "response", "method": "authenticate",
            "error": {"code": -32603, "message": "external auth provider `printf %s sk-abcdefghijklmnopqrstuvwx`: token=hunter2hunter2 rejected"}}}));
        let (tx, _events) = mpsc::channel(64);
        let opened = tokio::time::timeout(
            Duration::from_secs(10),
            AcpSession::open_with(
                config(),
                scripted(frames),
                system_env(),
                tx,
                OpenControl::default(),
            ),
        )
        .await
        .expect("the open finished");
        let Err(error) = opened else {
            panic!("the open must fail")
        };
        let error = ProviderError::from(error);
        let ProviderError::Failed { operation, detail } = &error else {
            panic!("{error:?}")
        };
        assert_eq!(*operation, "authenticate");
        assert!(!detail.contains("sk-abcdefghijklmnopqrstuvwx"), "{detail}");
        assert!(!detail.contains("hunter2"), "{detail}");
        assert!(detail.contains("[REDACTED]"), "{detail}");
    }

    /// A setup timeout while authenticating keeps its own operation.
    #[tokio::test(start_paused = true)]
    async fn an_authenticate_timeout_stays_a_setup_timeout() {
        let mut frames = grok_router_init();
        frames.push(json!({"type": "expect_outbound", "frame": {"kind": "request", "method": "never", "params": "<any>"}}));
        let (tx, _events) = mpsc::channel(64);
        let open = AcpSession::open_with(
            config(),
            scripted(frames),
            system_env(),
            tx,
            OpenControl::default(),
        );
        let opened = tokio::time::timeout(Duration::from_secs(200), open)
            .await
            .expect("the setup timeout ended the open");
        let Err(error) = opened else {
            panic!("the open must fail")
        };
        let error = ProviderError::from(error);
        assert!(
            matches!(&error, ProviderError::Failed { operation: "acp_setup_timeout", detail } if detail.contains("authenticate timed out")),
            "{error:?}"
        );
    }

    /// Antigravity: `session/new` asks for sign-in again after the eager `authenticate`, and the
    /// retry's `authenticate` is refused the same way. The flavor still classifies it as a
    /// sign-in, so the provider can show its sign-in state.
    #[tokio::test(flavor = "current_thread")]
    async fn antigravity_keeps_its_sign_in_classification_after_the_retry() {
        let frames = vec![
            json!({"type": "expect_outbound", "frame": {"kind": "request", "method": "initialize", "params": "<any>"}}),
            json!({"type": "emit_inbound", "frame": {"kind": "response", "method": "initialize",
                "result": {"protocolVersion": 1, "agentCapabilities": {}}}}),
            json!({"type": "expect_outbound", "frame": {"kind": "request", "method": "authenticate", "params": "<any>"}}),
            json!({"type": "emit_inbound", "frame": {"kind": "response", "method": "authenticate", "result": {}}}),
            json!({"type": "expect_outbound", "frame": {"kind": "request", "method": "session/new", "params": "<any>"}}),
            json!({"type": "emit_inbound", "frame": {"kind": "response", "method": "session/new",
                "error": {"code": -32000, "message": "Authentication required"}}}),
            json!({"type": "expect_outbound", "frame": {"kind": "request", "method": "authenticate",
                "params": {"methodId": "antigravity-key"}}}),
            json!({"type": "emit_inbound", "frame": {"kind": "response", "method": "authenticate",
                "error": {"code": -32000, "message": "Sign in at https://example.test/login?code=secret123"}}}),
        ];
        let mut config = config();
        config.flavor = &crate::antigravity::ANTIGRAVITY;
        config.instance_id = "antigravity".into();
        config.auth_method = Some("antigravity-key".into());
        let (tx, _events) = mpsc::channel(64);
        let opened = tokio::time::timeout(
            Duration::from_secs(10),
            AcpSession::open_with(
                config,
                scripted(frames),
                system_env(),
                tx,
                OpenControl::default(),
            ),
        )
        .await
        .expect("the open finished");
        let Err(error) = opened else {
            panic!("the open must fail")
        };
        assert!(
            matches!(
                &error,
                OpenError::Rpc {
                    method: "authenticate",
                    recognised: Some(_),
                    ..
                }
            ),
            "{error:?}"
        );
        let error = ProviderError::from(error);
        let ProviderError::Failed { operation, detail } = &error else {
            panic!("{error:?}")
        };
        assert_eq!(*operation, crate::antigravity::SIGN_IN_REQUIRED);
        assert!(!detail.contains("secret123"), "{detail}");
    }

    #[test]
    fn auth_methods_are_chosen_as_t3_chooses_them() {
        let init = json!({"authMethods": [
            {"id": "browser", "type": "terminal"},
            {"id": "grok.com", "_meta": {"external_provider": true}},
            {"id": "agent-key", "type": "agent"},
        ]});
        assert_eq!(select_auth_method(&init, None).unwrap()["id"], "grok.com");
        // Conn's difference from T3: an untyped or `agent` method without the external
        // provider marker is never chosen on its own (Grok's browser sign-in).
        let signed_out = json!({"authMethods": [
            {"id": "grok.com", "name": "Grok", "description": "Sign in with Grok"},
            {"id": "agent-key", "type": "agent"},
        ]});
        assert!(select_auth_method(&signed_out, None).is_none());
        assert_eq!(
            select_auth_method(&signed_out, Some("grok.com")).unwrap()["id"],
            "grok.com"
        );
        assert_eq!(
            select_auth_method(&init, Some("agent-key")).unwrap()["id"],
            "agent-key"
        );
        assert!(select_auth_method(&init, Some("missing")).is_none());
        assert!(select_auth_method(&json!({}), None).is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn close_preserves_terminal_when_command_watchdog_is_blocked_draining() {
        let script = crate::replay_agent::Script::new(
            vec![
                json!({"type": "expect_outbound", "frame": {"kind": "request", "method": "initialize", "params": "<any>"}}),
                json!({"type": "emit_inbound", "frame": {"kind": "response", "method": "initialize",
                    "result": {"protocolVersion": 1, "agentCapabilities": {}}}}),
                json!({"type": "expect_outbound", "frame": {"kind": "request", "method": "authenticate", "params": "<any>"}}),
                json!({"type": "emit_inbound", "frame": {"kind": "response", "method": "authenticate", "result": {}}}),
                json!({"type": "expect_outbound", "frame": {"kind": "request", "method": "session/new", "params": "<any>"}}),
                json!({"type": "emit_inbound", "frame": {"kind": "response", "method": "session/new",
                    "result": {"sessionId": "s1"}}}),
            ],
            "/tmp",
        );
        let spawner: Spawner = Arc::new(move || {
            let (writer, events) = crate::replay_agent::spawn(script.clone());
            Ok(Spawned {
                profile_mcp_log: None,
                writer: writer.into(),
                events,
                stop: Box::new(|_| Box::pin(async {})),
            })
        });
        let mut config = config();
        config.flavor = &crate::antigravity::ANTIGRAVITY;
        config.instance_id = "antigravity".into();
        let (tx, mut events) = mpsc::channel(1);
        let (session, _) =
            AcpSession::open_with(config, spawner, system_env(), tx, OpenControl::default())
                .await
                .unwrap();
        let inner = &session.inner;
        let fixture: Value =
            serde_json::from_str(include_str!("../testdata/grok/turn_interrupt.json")).unwrap();
        let input = crate::testing::turn_input(
            &fixture["calls"]
                .as_array()
                .unwrap()
                .iter()
                .find(|call| call["method"] == "startTurn")
                .unwrap()["input"],
        );
        {
            let mut state = inner.state.lock().await;
            let _ = state.mapper.begin_turn(&input, "s1", "build");
            let _ = state.mapper.session_update(&json!({
                "sessionId": "s1",
                "update": {"sessionUpdate": "tool_call", "toolCallId": "command",
                    "title": "Run command", "kind": "execute", "status": "in_progress",
                    "rawInput": {"CommandLine": "build", "WaitMsBeforeAsync": 1000}}
            }));
            let generation = state.generation;
            inner.finish_settled_turn_queued(
                &mut state,
                generation,
                PromptOutcome::Stopped("end_turn".into()),
                Vec::new(),
                false,
            );
            assert!(state.mapper.has_turn(), "the command must hold the turn");
            assert!(state.prompt_watchdog.is_some());
        }
        // Register the watchdog's sleep before advancing the paused clock.
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(30 * 60)).await;

        // The final provider-thread update follows provider_turn.updated and precedes
        // turn.terminal. Leave that update in the one-slot channel so the watchdog
        // blocks specifically while delivering turn.terminal.
        loop {
            let event = events.recv().await.expect("watchdog events");
            if serde_json::to_value(event).unwrap()["type"] == "provider_turn.updated" {
                break;
            }
        }
        tokio::task::yield_now().await;
        assert_eq!(events.len(), 1, "the final thread update fills the channel");
        assert!(inner.event_drain_lock.try_lock().is_err());
        assert!(!inner.state.lock().await.mapper.has_turn());

        // Poll close before releasing channel capacity: it must abort the watchdog
        // while the latter is blocked in drain_events.
        let mut close = session.close();
        std::future::poll_fn(|cx| {
            assert!(close.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
        assert!(inner.state.lock().await.closed);
        let (_, drained) = tokio::join!(close, async {
            let mut drained = Vec::new();
            while let Some(event) = events.recv().await {
                drained.push(serde_json::to_value(event).unwrap());
            }
            drained
        });
        assert_eq!(
            drained
                .iter()
                .map(|event| event["type"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["provider_thread.updated", "turn.terminal"],
            "close must preserve FIFO delivery without losing or duplicating the terminal event"
        );
        assert_eq!(drained[1]["status"], "completed");
    }

    /// `close` during a restart's spawn returns only after the new agent is stopped.
    #[tokio::test(flavor = "current_thread")]
    async fn close_waits_for_a_restart_spawn_in_flight() {
        let script = crate::replay_agent::Script::new(
            vec![
                json!({"type": "expect_outbound", "frame": {"kind": "request", "method": "initialize", "params": "<any>"}}),
                json!({"type": "emit_inbound", "frame": {"kind": "response", "method": "initialize",
                    "result": {"protocolVersion": 1, "agentCapabilities": {}}}}),
                json!({"type": "expect_outbound", "frame": {"kind": "request", "method": "session/new", "params": "<any>"}}),
                json!({"type": "emit_inbound", "frame": {"kind": "response", "method": "session/new",
                    "result": {"sessionId": "s1"}}}),
            ],
            "/tmp",
        );
        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let started_tx = std::sync::Mutex::new(Some(started_tx));
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = std::sync::Mutex::new(release_rx);
        let stopped = Arc::new(AtomicBool::new(false));
        let stop_flag = stopped.clone();
        let starts = std::sync::atomic::AtomicUsize::new(0);
        let spawner: Spawner = Arc::new(move || {
            if starts.fetch_add(1, SeqCst) == 0 {
                // The first start: the agent that opens the session.
                let (writer, events) = crate::replay_agent::spawn(script.clone());
                return Ok(Spawned {
                    profile_mcp_log: None,
                    writer: writer.into(),
                    events,
                    stop: Box::new(|_| Box::pin(async {})),
                });
            }
            if let Some(started) = crate::lock(&started_tx).take() {
                let _ = started.send(());
            }
            let _ = crate::lock(&release_rx).recv_timeout(Duration::from_secs(5));
            let (writer, _) = mpsc::channel::<String>(1);
            let (_, events) = mpsc::channel(1);
            let stop_flag = stop_flag.clone();
            Ok(Spawned {
                profile_mcp_log: None,
                writer: writer.into(),
                events,
                stop: Box::new(move |_| {
                    Box::pin(async move {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        stop_flag.store(true, SeqCst);
                    })
                }),
            })
        });
        let (tx, _events) = mpsc::channel(64);
        let (session, _) =
            AcpSession::open_with(config(), spawner, system_env(), tx, OpenControl::default())
                .await
                .unwrap();
        let inner = session.inner.clone();
        inner.state.lock().await.restart_required = true;
        let restart = tokio::spawn(async move { inner.start_runtime().await.map(drop) });
        started_rx.await.unwrap();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let _ = release_tx.send(());
        });
        session.close().await;
        assert!(
            stopped.load(SeqCst),
            "close returned before the restarted agent stopped"
        );
        assert!(matches!(
            restart.await.unwrap(),
            Err(ProviderError::SessionStopped)
        ));
    }

    /// A stand-in for agy's language server: answers `GetMcpServerStates` with `slow` pending
    /// until `ready` is set, and reports each request.
    async fn mcp_states_server(ready: Arc<AtomicBool>) -> (u16, mpsc::UnboundedReceiver<String>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (seen, requests) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = Vec::new();
                let mut buf = [0u8; 1024];
                while !request.ends_with(b"\r\n\r\n{}") {
                    let n = stream.read(&mut buf).await.unwrap();
                    assert!(n > 0, "the request ended early");
                    request.extend_from_slice(&buf[..n]);
                }
                let status = if ready.load(SeqCst) {
                    "MCP_SERVER_STATUS_READY"
                } else {
                    "MCP_SERVER_STATUS_PENDING"
                };
                let body = format!(
                    r#"{{"states":[{{"spec":{{"serverName":"slow"}},"status":"{status}"}}]}}"#
                );
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(reply.as_bytes()).await.unwrap();
                let _ = seen.send(String::from_utf8(request).unwrap());
            }
        });
        (port, requests)
    }

    /// Switching a running agy to a conversation that is still in the legacy shared folder
    /// copies it into the thread's slot and restarts agy once, so the conversation is on disk
    /// when the process boots; the resume goes to the new process. A conversation already in
    /// the slot switches on the running agent.
    #[tokio::test(flavor = "current_thread")]
    async fn a_legacy_copy_on_a_running_agent_restarts_it_once() {
        let profile =
            std::env::temp_dir().join(format!("acp-legacy-restart-{}", conn_support::uuid_v4()));
        let legacy = profile.join("antigravity-acp/conversations");
        std::fs::create_dir_all(&legacy).unwrap();
        std::fs::write(legacy.join("legacy-1.db"), "db").unwrap();
        let slot = profile.join("threads/0123456789abcdef01234567");
        std::fs::create_dir_all(slot.join("conversations")).unwrap();
        std::fs::write(slot.join("conversations/own-1.db"), "db").unwrap();
        let init = |caps: Value| {
            [
                json!({"type": "expect_outbound", "frame": {"kind": "request", "method": "initialize", "params": "<any>"}}),
                json!({"type": "emit_inbound", "frame": {"kind": "response", "method": "initialize",
                    "result": {"protocolVersion": 1, "agentCapabilities": caps}}}),
                json!({"type": "expect_outbound", "frame": {"kind": "request", "method": "authenticate", "params": "<any>"}}),
                json!({"type": "emit_inbound", "frame": {"kind": "response", "method": "authenticate", "result": {}}}),
            ]
        };
        let resume = |id: &str| {
            [
                json!({"type": "expect_outbound", "frame": {"kind": "request", "method": "session/resume", "params": "<any>"}}),
                json!({"type": "emit_inbound", "frame": {"kind": "response", "method": "session/resume",
                    "result": {"sessionId": id}}}),
            ]
        };
        let caps = json!({"sessionCapabilities": {"resume": {}}});
        let mut entries: Vec<Value> = init(caps.clone()).to_vec();
        entries.extend([
            json!({"type": "expect_outbound", "frame": {"kind": "request", "method": "session/new", "params": "<any>"}}),
            json!({"type": "emit_inbound", "frame": {"kind": "response", "method": "session/new",
                "result": {"sessionId": "s1"}}}),
        ]);
        // The conversation already in the slot: resumed on the running agent.
        entries.extend(resume("own-1"));
        // The legacy one: copied, then a second agent boots and resumes it.
        entries.extend(init(caps));
        entries.extend(resume("legacy-1"));
        let script = crate::replay_agent::Script::new(entries, "/tmp");
        let spawned = script.clone();
        let spawner: Spawner = Arc::new(move || {
            let (writer, events) = crate::replay_agent::spawn(spawned.clone());
            Ok(Spawned {
                writer: writer.into(),
                events,
                profile_mcp_log: None,
                stop: Box::new(|_| Box::pin(async {})),
            })
        });
        let mut config = config();
        config.flavor = &crate::antigravity::ANTIGRAVITY;
        config.instance_id = "antigravity".into();
        config.profile = Some(profile.clone());
        config.app_data = Some(slot.clone());
        let (tx, _events) = mpsc::channel(64);
        let (session, _) =
            AcpSession::open_with(config, spawner, system_env(), tx, OpenControl::default())
                .await
                .unwrap();
        let thread = |native: &str| -> ProviderThread {
            from_json(json!({"id": format!("provider-thread:{native}"), "driver": "antigravity",
                "providerInstanceId": "antigravity", "providerSessionId": "s",
                "appThreadId": "thread-1", "ownerNodeId": null,
                "nativeThreadRef": {"driver": "antigravity", "nativeId": native, "strength": "strong"},
                "nativeConversationHeadRef": null, "status": "active", "firstRunOrdinal": 1,
                "lastRunOrdinal": 1, "handoffIds": [], "forkedFrom": null, "contextUsage": null,
                "nativeMetadata": {}, "createdAt": "1970-01-01T00:00:00.001Z",
                "updatedAt": "1970-01-01T00:00:00.002Z"}))
            .unwrap()
        };
        session
            .inner
            .ensure_active_thread(&thread("own-1"))
            .await
            .unwrap();
        assert_eq!(
            crate::lock(&script).processes,
            1,
            "no restart for the slot's own"
        );
        session
            .inner
            .ensure_active_thread(&thread("legacy-1"))
            .await
            .unwrap();
        {
            let script = crate::lock(&script);
            assert!(script.complete(), "{:?}", script.failure);
            assert_eq!(script.processes, 2, "one restart after the copy");
        }
        assert!(slot.join("conversations/legacy-1.db").is_file());
        assert!(legacy.join("legacy-1.db").is_file());
        assert_eq!(
            session.inner.state.lock().await.session_id.as_deref(),
            Some("legacy-1")
        );
        session.close().await;
        std::fs::remove_dir_all(&profile).unwrap();
    }

    /// An open Antigravity session whose agy wrote `log` with the language server's `port`.
    /// The profile lists `slow` and a disabled server, and `antigravity-acp/mcp/slow/` was just
    /// rewritten, as another agy process of the instance does.
    async fn session_with_profile_mcp(name: &str, port: u16) -> (AcpSession, std::path::PathBuf) {
        let profile =
            std::env::temp_dir().join(format!("acp-profile-mcp-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&profile);
        std::fs::create_dir_all(profile.join("config")).unwrap();
        std::fs::write(
            profile.join("config/mcp_config.json"),
            r#"{"mcpServers":{"slow":{"command":"x"},"disabled":{"disabled":true}}}"#,
        )
        .unwrap();
        std::fs::create_dir_all(profile.join("antigravity-acp/mcp/slow")).unwrap();
        let log = crate::antigravity::profile_mcp_log_file(&profile);
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        std::fs::write(
            &log,
            format!(
                "I1207 12:00:00.000000      50 server.go:1427] Language server listening on random port at {port} for HTTP\n"
            ),
        )
        .unwrap();
        let script = crate::replay_agent::Script::new(
            vec![
                json!({"type": "expect_outbound", "frame": {"kind": "request", "method": "initialize", "params": "<any>"}}),
                json!({"type": "emit_inbound", "frame": {"kind": "response", "method": "initialize",
                    "result": {"protocolVersion": 1, "agentCapabilities": {}}}}),
                json!({"type": "expect_outbound", "frame": {"kind": "request", "method": "authenticate", "params": "<any>"}}),
                json!({"type": "emit_inbound", "frame": {"kind": "response", "method": "authenticate", "result": {}}}),
                json!({"type": "expect_outbound", "frame": {"kind": "request", "method": "session/new", "params": "<any>"}}),
                json!({"type": "emit_inbound", "frame": {"kind": "response", "method": "session/new",
                    "result": {"sessionId": "s1"}}}),
            ],
            "/tmp",
        );
        let spawned_log = log.clone();
        let spawner: Spawner = Arc::new(move || {
            let (writer, events) = crate::replay_agent::spawn(script.clone());
            Ok(Spawned {
                writer: writer.into(),
                events,
                profile_mcp_log: Some(spawned_log.clone()),
                stop: Box::new(|_| Box::pin(async {})),
            })
        });
        let mut config = config();
        config.flavor = &crate::antigravity::ANTIGRAVITY;
        config.instance_id = "antigravity".into();
        config.profile = Some(profile.clone());
        config.app_data = Some(profile.join("antigravity-acp"));
        let (tx, _events) = mpsc::channel(64);
        let (session, _) =
            AcpSession::open_with(config, spawner, system_env(), tx, OpenControl::default())
                .await
                .unwrap();
        (session, profile)
    }

    /// T3 05d9838: another process's fresh `antigravity-acp/mcp/<name>/` does not release the
    /// first prompt; this process's language server does, once every enabled server settled.
    #[tokio::test(flavor = "current_thread")]
    async fn the_profile_mcp_wait_asks_this_agy_process() {
        let ready = Arc::new(AtomicBool::new(false));
        let (port, mut requests) = mcp_states_server(ready.clone()).await;
        let (session, profile) = session_with_profile_mcp("ready", port).await;
        let inner = session.inner.clone();
        let wait = tokio::spawn(async move { inner.await_profile_mcp_servers("run").await });
        let first = requests.recv().await.unwrap();
        assert!(
            first.starts_with(
                "POST /exa.language_server_pb.LanguageServerService/GetMcpServerStates HTTP/1.1\r\n"
            ),
            "{first}"
        );
        assert!(
            first.contains("\r\nConnect-Protocol-Version: 1\r\n"),
            "{first}"
        );
        assert!(
            first.contains("\r\nContent-Type: application/json\r\n"),
            "{first}"
        );
        assert!(!wait.is_finished(), "a pending server released the prompt");
        ready.store(true, SeqCst);
        wait.await.unwrap().unwrap();
        assert_eq!(requests.try_recv().map(drop), Ok(()), "one more request");
        assert!(session.inner.state.lock().await.profile_mcp_log.is_none());
        // Checked: the next prompt on this process does not ask again.
        session
            .inner
            .await_profile_mcp_servers("next")
            .await
            .unwrap();
        assert!(requests.try_recv().is_err());
        session.close().await;
        std::fs::remove_dir_all(&profile).unwrap();
    }

    /// Stop during the wait ends it, and the check stays pending: the next turn on the same
    /// agy process waits again (T3 leaves `profileMcpChecked` false).
    #[tokio::test(flavor = "current_thread")]
    async fn stop_during_the_profile_mcp_wait_keeps_the_check_pending() {
        let ready = Arc::new(AtomicBool::new(false));
        let (port, mut requests) = mcp_states_server(ready.clone()).await;
        let (session, profile) = session_with_profile_mcp("stopped", port).await;
        let inner = session.inner.clone();
        let wait = tokio::spawn(async move { inner.await_profile_mcp_servers("run").await });
        requests.recv().await.unwrap();
        *session
            .inner
            .abandoned_run
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some("run".into());
        let stopped = tokio::time::timeout(Duration::from_secs(1), wait)
            .await
            .expect("Stop did not end the wait")
            .unwrap();
        assert!(
            matches!(
                stopped,
                Err(ProviderError::Failed {
                    operation: "start_turn",
                    ..
                })
            ),
            "{stopped:?}"
        );
        assert!(session.inner.state.lock().await.profile_mcp_log.is_some());

        // The next turn waits for the same process again.
        let inner = session.inner.clone();
        let wait = tokio::spawn(async move { inner.await_profile_mcp_servers("next").await });
        requests.recv().await.unwrap();
        assert!(!wait.is_finished());
        ready.store(true, SeqCst);
        wait.await.unwrap().unwrap();
        assert!(session.inner.state.lock().await.profile_mcp_log.is_none());
        session.close().await;
        std::fs::remove_dir_all(&profile).unwrap();
    }

    /// A broken server does not hold the prompt longer than T3's 10 seconds.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn the_profile_mcp_wait_gives_up_after_ten_seconds() {
        let (port, mut requests) = mcp_states_server(Arc::new(AtomicBool::new(false))).await;
        let (session, profile) = session_with_profile_mcp("cap", port).await;
        let started = tokio::time::Instant::now();
        session
            .inner
            .await_profile_mcp_servers("run")
            .await
            .unwrap();
        let waited = started.elapsed();
        assert!(
            waited >= PROFILE_MCP_WAIT && waited < PROFILE_MCP_WAIT + Duration::from_secs(1),
            "{waited:?}"
        );
        let mut asked = 0;
        while requests.try_recv().is_ok() {
            asked += 1;
        }
        assert!(asked >= 1, "{asked}");
        assert!(session.inner.state.lock().await.profile_mcp_log.is_none());
        session.close().await;
        std::fs::remove_dir_all(&profile).unwrap();
    }

    /// T3 #51392: a plugin's MCP server (`config/plugins/<name>/mcp_config.json`) holds the first
    /// prompt until `agy` reports `<plugin>_<server>` settled, even with no `config/mcp_config.json`.
    #[tokio::test(flavor = "current_thread")]
    async fn the_profile_mcp_wait_waits_for_plugin_mcp_servers() {
        let ready = Arc::new(AtomicBool::new(false));
        let ready_flag = ready.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, mut requests) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let _ = tx.send(());
                let status = if ready_flag.load(SeqCst) {
                    "MCP_SERVER_STATUS_READY"
                } else {
                    "MCP_SERVER_STATUS_PENDING"
                };
                let body = format!(
                    r#"{{"states":[{{"spec":{{"serverName":"slowprobe_srv"}},"status":"{status}"}}]}}"#
                );
                let mut buf = [0u8; 512];
                let _ = tokio::io::AsyncReadExt::read(&mut stream, &mut buf).await;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = tokio::io::AsyncWriteExt::write_all(&mut stream, response.as_bytes()).await;
            }
        });

        let profile = std::env::temp_dir().join(format!(
            "agy-plugin-wait-{}-{}",
            std::process::id(),
            conn_support::uuid_v4()
        ));
        let plugin = profile.join("config/plugins/slowprobe");
        std::fs::create_dir_all(&plugin).unwrap();
        std::fs::write(plugin.join("plugin.json"), r#"{"name":"slowprobe"}"#).unwrap();
        std::fs::write(
            plugin.join("mcp_config.json"),
            r#"{"mcpServers":{"srv":{"command":"x"}}}"#,
        )
        .unwrap();
        let log = crate::antigravity::profile_mcp_log_file(&profile);
        std::fs::create_dir_all(log.parent().unwrap()).unwrap();
        std::fs::write(
            &log,
            format!(
                "I1207 12:00:00.000000 50 server.go:1427] Language server listening on random port at {port} for HTTP\n"
            ),
        )
        .unwrap();
        let script = crate::replay_agent::Script::new(
            vec![
                json!({"type": "expect_outbound", "frame": {"kind": "request", "method": "initialize", "params": "<any>"}}),
                json!({"type": "emit_inbound", "frame": {"kind": "response", "method": "initialize",
                    "result": {"protocolVersion": 1, "agentCapabilities": {}}}}),
                json!({"type": "expect_outbound", "frame": {"kind": "request", "method": "authenticate", "params": "<any>"}}),
                json!({"type": "emit_inbound", "frame": {"kind": "response", "method": "authenticate", "result": {}}}),
                json!({"type": "expect_outbound", "frame": {"kind": "request", "method": "session/new", "params": "<any>"}}),
                json!({"type": "emit_inbound", "frame": {"kind": "response", "method": "session/new",
                    "result": {"sessionId": "s1"}}}),
            ],
            "/tmp",
        );
        let spawned_log = log.clone();
        let spawner: Spawner = Arc::new(move || {
            let (writer, events) = crate::replay_agent::spawn(script.clone());
            Ok(Spawned {
                writer: writer.into(),
                events,
                profile_mcp_log: Some(spawned_log.clone()),
                stop: Box::new(|_| Box::pin(async {})),
            })
        });
        let mut cfg = config();
        cfg.flavor = &crate::antigravity::ANTIGRAVITY;
        cfg.instance_id = "antigravity".into();
        cfg.profile = Some(profile.clone());
        cfg.app_data = Some(profile.join("antigravity-acp"));
        let (tx, _events) = mpsc::channel(64);
        let (session, _) =
            AcpSession::open_with(cfg, spawner, system_env(), tx, OpenControl::default())
                .await
                .unwrap();

        let inner = session.inner.clone();
        let wait = tokio::spawn(async move { inner.await_profile_mcp_servers("run").await });
        requests.recv().await.unwrap();
        assert!(!wait.is_finished());
        ready.store(true, SeqCst);
        wait.await.unwrap().unwrap();
        assert!(session.inner.state.lock().await.profile_mcp_log.is_none());
        session.close().await;
        std::fs::remove_dir_all(&profile).unwrap();
    }

    /// T3 #51858: Antigravity's `session/new` and `session/load` drop MCP servers that the
    /// profile's own `mcp_config.json` already loads so `agy` does not keep a duplicate copy.
    #[tokio::test(flavor = "current_thread")]
    async fn session_setup_params_omits_antigravity_profile_mcp_servers() {
        let profile = std::env::temp_dir().join(format!(
            "agy-mcp-dedupe-{}-{}",
            std::process::id(),
            conn_support::uuid_v4()
        ));
        std::fs::create_dir_all(profile.join("config")).unwrap();
        std::fs::write(
            profile.join("config/mcp_config.json"),
            r#"{"mcpServers":{"echoes":{"command":"x"}}}"#,
        )
        .unwrap();
        let script = crate::replay_agent::Script::new(
            vec![
                json!({"type": "expect_outbound", "frame": {"kind": "request", "method": "initialize", "params": "<any>"}}),
                json!({"type": "emit_inbound", "frame": {"kind": "response", "method": "initialize",
                    "result": {"protocolVersion": 1, "agentCapabilities": {}}}}),
                json!({"type": "expect_outbound", "frame": {"kind": "request", "method": "authenticate", "params": "<any>"}}),
                json!({"type": "emit_inbound", "frame": {"kind": "response", "method": "authenticate", "result": {}}}),
                json!({"type": "expect_outbound", "frame": {"kind": "request", "method": "session/new", "params": "<any>"}}),
                json!({"type": "emit_inbound", "frame": {"kind": "response", "method": "session/new",
                    "result": {"sessionId": "s1"}}}),
            ],
            "/tmp",
        );
        let spawner: Spawner = Arc::new(move || {
            let (writer, events) = crate::replay_agent::spawn(script.clone());
            Ok(Spawned {
                writer: writer.into(),
                events,
                profile_mcp_log: None,
                stop: Box::new(|_| Box::pin(async {})),
            })
        });
        let server = |name: &str| McpServer {
            name: name.into(),
            url: format!("http://127.0.0.1:9999/{name}"),
            headers: Vec::new(),
            device_tools: false,
        };
        let mut cfg = config();
        cfg.flavor = &crate::antigravity::ANTIGRAVITY;
        cfg.instance_id = "antigravity".into();
        cfg.profile = Some(profile.clone());
        cfg.app_data = Some(profile.join("antigravity-acp"));
        cfg.mcp_servers = vec![server("t3-code"), server("echoes"), server("other")];
        let (tx, _events) = mpsc::channel(64);
        let (session, _) =
            AcpSession::open_with(cfg, spawner, system_env(), tx, OpenControl::default())
                .await
                .unwrap();
        let init = serde_json::json!({});
        for load in [None, Some("sess-1")] {
            let params: Value =
                serde_json::to_value(session.inner.session_setup_params(&init, load)).unwrap();
            let names: Vec<&str> = params["mcpServers"]
                .as_array()
                .unwrap()
                .iter()
                .map(|s| s["name"].as_str().unwrap())
                .collect();
            assert_eq!(names, vec!["t3-code", "other"]);
        }
        session.close().await;
        std::fs::remove_dir_all(&profile).unwrap();
    }
}

#[cfg(test)]
mod mcp_tests {
    use serde_json::json;

    /// The `conn` entry as `acpMcpContext` builds it for a flavor without `mcpOverHttp`:
    /// the stdio bridge, also for an agent that offers neither `http` nor `acp`.
    #[test]
    fn grok_gets_t3s_stdio_bridge() {
        let server = conn_provider::McpServer {
            device_tools: false,
            name: "conn".into(),
            url: "http://127.0.0.1:1/mcp".into(),
            headers: vec![("Authorization".into(), "Bearer t".into())],
        };
        for initialize in [
            json!({"agentCapabilities": {"mcpCapabilities": {"http": true, "sse": true}}}),
            json!({"agentCapabilities": {}}),
        ] {
            let entries = super::mcp_entries(
                &crate::flavor::GROK,
                std::slice::from_ref(&server),
                "/bin/conn-server",
                &initialize,
            );
            let entry: serde_json::Value = serde_json::from_str(&entries[0].to_line()).unwrap();
            assert_eq!(
                entry,
                json!({"name": "conn", "command": "/bin/conn-server", "args": ["acp-mcp-bridge"], "env": [
                    {"name": "ELECTRON_RUN_AS_NODE", "value": "1"},
                    {"name": "T3_ACP_MCP_ENDPOINT", "value": "http://127.0.0.1:1/mcp"},
                    {"name": "T3_ACP_MCP_AUTHORIZATION", "value": "Bearer t"}
                ]})
            );
        }
    }

    /// Conn diverges from T3 here: T3 sends agy 1.5.26+ Conn's server as HTTP with the bearer
    /// in `headers`. Conn keeps agy on the stdio bridge on every version, and the entry carries
    /// no bearer, because agy persists entries per conversation and resumes other threads'
    /// conversations in the same process.
    #[test]
    fn antigravity_gets_the_stdio_bridge_without_a_bearer() {
        let server = conn_provider::McpServer {
            device_tools: false,
            name: "conn".into(),
            url: "http://127.0.0.1:1/mcp".into(),
            headers: vec![("Authorization".into(), "Bearer t".into())],
        };
        for initialize in [
            json!({"agentInfo": {"version": "1.5.25"},
                "agentCapabilities": {"loadSession": true}}),
            json!({"agentInfo": {"version": "1.5.26"},
                "agentCapabilities": {"mcpCapabilities": {"http": true}}}),
        ] {
            let entries = super::mcp_entries(
                &crate::antigravity::ANTIGRAVITY,
                std::slice::from_ref(&server),
                "/bin/conn-server",
                &initialize,
            );
            let line = entries[0].to_line();
            assert!(!line.contains("Bearer"), "{line}");
            let entry: serde_json::Value = serde_json::from_str(&line).unwrap();
            assert_eq!(
                entry,
                json!({"name": "conn", "command": "/bin/conn-server", "args": ["acp-mcp-bridge"],
                "env": [
                    {"name": "ELECTRON_RUN_AS_NODE", "value": "1"},
                    {"name": "T3_ACP_MCP_ENDPOINT", "value": "http://127.0.0.1:1/mcp"}
                ]})
            );
        }
    }

    /// The agent's process carries the thread's bearer under both names: `acp-mcp-call`
    /// reads T3's, the stdio bridge prefers Conn's.
    #[test]
    fn thread_environment_carries_both_credential_names() {
        let server = conn_provider::McpServer {
            device_tools: false,
            name: "conn".into(),
            url: "http://127.0.0.1:1/mcp".into(),
            headers: vec![("Authorization".into(), "Bearer own".into())],
        };
        let mut env = vec![
            (
                "CONN_ACP_MCP_AUTHORIZATION".to_owned(),
                "Bearer stale".to_owned(),
            ),
            ("PATH".to_owned(), "/bin".to_owned()),
        ];
        super::apply_thread_environment(
            &mut env,
            "thread-1",
            std::slice::from_ref(&server),
            "/bin/conn-server",
        );
        let get = |name: &str| -> Vec<&str> {
            env.iter()
                .filter(|(k, _)| k == name)
                .map(|(_, v)| v.as_str())
                .collect()
        };
        assert_eq!(get("CONN_ACP_MCP_AUTHORIZATION"), ["Bearer own"]);
        assert_eq!(get("T3_ACP_MCP_AUTHORIZATION"), ["Bearer own"]);
        assert_eq!(get("T3_ACP_MCP_ENDPOINT"), ["http://127.0.0.1:1/mcp"]);
        assert_eq!(get("T3CODE_THREAD_ID"), ["thread-1"]);
        assert_eq!(get("PATH"), ["/bin"]);
    }
}

#[cfg(test)]
mod echo_tests {
    use super::{
        EchoAccumulator, MAX_ECHO_BUFFER_BYTES, build_echo_candidates, is_echo_sideband_update,
    };

    #[test]
    fn echo_candidates_cover_per_block_concatenated_and_chunked_matches() {
        let blocks = vec![
            "<external_ctx>A</external_ctx>".to_owned(),
            "<user_request>hello world</user_request>".to_owned(),
            "<runtime_info>notes</runtime_info>".to_owned(),
        ];
        let candidates = build_echo_candidates(
            &blocks,
            Some(1),
            &["hello world", "<user_request>hello world</user_request>"],
        );

        // Per-block echo: context block alone does not match; main block matches.
        let mut acc = EchoAccumulator::Fresh;
        assert!(!acc.advance(&candidates, &blocks[0]));
        assert!(acc.advance(&candidates, &blocks[1]));

        // Concatenated across separators.
        for sep in ["", "\n", "\n\n"] {
            let joined = blocks.join(sep);
            let mut acc = EchoAccumulator::Fresh;
            assert!(
                acc.advance(&candidates, &joined),
                "expected match for sep {sep:?}"
            );
        }

        // Chunked multi-block split mid-tag and mid-word.
        let mut acc = EchoAccumulator::Fresh;
        for chunk in [
            "<external_ctx>A</ext",
            "ernal_ctx>\n\n<user_req",
            "uest>hello ",
        ] {
            assert!(!acc.advance(&candidates, chunk));
        }
        assert!(acc.advance(&candidates, "world</user_request>"));
    }

    #[test]
    fn echo_accumulator_rejects_mid_message_fragments_and_oversized_echoes() {
        let candidates = build_echo_candidates(&["hello".to_owned()], Some(0), &["hello"]);

        // Delayed split fragment `"say "` + `"hello"` must NOT falsely match `"hello"`.
        let mut acc = EchoAccumulator::Fresh;
        assert!(!acc.advance(&candidates, "say "));
        assert_eq!(acc, EchoAccumulator::Rejected);
        assert!(!acc.advance(&candidates, "hello"));

        // After a real message boundary reset, `"hello"` matches cleanly.
        acc.reset();
        assert!(acc.advance(&candidates, "hello"));

        // Oversized prompts omit candidates > MAX_ECHO_BUFFER_BYTES and transition to Rejected.
        let huge = "x".repeat(MAX_ECHO_BUFFER_BYTES + 16);
        let huge_candidates = build_echo_candidates(std::slice::from_ref(&huge), Some(0), &[&huge]);
        assert!(huge_candidates.is_empty());
        let mut acc = EchoAccumulator::Fresh;
        assert!(!acc.advance(&candidates, &huge));
        assert_eq!(acc, EchoAccumulator::Rejected);
    }

    #[test]
    fn sideband_metadata_updates_preserve_rejected_echo_state() {
        for kind in [
            "usage_update",
            "session_info_update",
            "config_option_update",
            "available_commands_update",
            "current_mode_update",
        ] {
            assert!(is_echo_sideband_update(kind), "expected sideband: {kind}");
        }
        for kind in [
            "agent_thought_chunk",
            "agent_message_chunk",
            "tool_call",
            "tool_call_update",
            "plan",
        ] {
            assert!(
                !is_echo_sideband_update(kind),
                "expected turn boundary: {kind}"
            );
        }

        // Simulate `"say "` -> `usage_update` -> `"hello"` staying rejected.
        let candidates = build_echo_candidates(&["hello".to_owned()], Some(0), &["hello"]);
        let mut acc = EchoAccumulator::Fresh;
        assert!(!acc.advance(&candidates, "say "));
        assert_eq!(acc, EchoAccumulator::Rejected);
        if !is_echo_sideband_update("usage_update") {
            acc.reset();
        }
        assert_eq!(acc, EchoAccumulator::Rejected);
        assert!(!acc.advance(&candidates, "hello"));
    }
}

#[cfg(test)]
mod drain_tests {
    use super::*;
    use conn_provider_support::ids::FixedEnv;

    fn terminal_event(turn_id: &str) -> ProviderEvent {
        from_json(json!({
            "type": "turn.terminal",
            "providerThreadId": "pt-1",
            "providerTurnId": turn_id,
            "runOrdinal": 1,
            "status": "interrupted",
            "failure": null,
            "threadDisposition": "reusable"
        }))
        .unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn drain_events_is_cancel_safe_when_task_aborted_on_full_channel() {
        let (tx, mut rx) = mpsc::channel::<ProviderEvent>(1);
        let config = Config {
            flush_interval: None,
            finalize_debounce: FINALIZE_DEBOUNCE,
            #[cfg(feature = "fixture-replay")]
            deferred_finalize_gate: None,
            flavor: &crate::antigravity::ANTIGRAVITY,
            instance_id: "antigravity".into(),
            provider_session_id: "s-drain".into(),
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
        let spawner: Spawner = Arc::new(|| unreachable!("spawner not called"));
        let mapper = Mapper::new(
            DynEnv(Box::new(FixedEnv::default())),
            config.flavor,
            &config.instance_id,
            &config.provider_session_id,
        );
        // Fill the 1-slot channel before draining so `tx.reserve().await` blocks immediately.
        tx.send(terminal_event("filler")).await.unwrap();
        let inner = Arc::new(Inner {
            spawner,
            activation: Mutex::new(()),
            steer_serial: Mutex::new(()),
            event_drain_lock: Mutex::new(()),
            interrupt_sending: std::sync::atomic::AtomicUsize::new(0),
            command_updates: tokio::sync::Notify::new(),
            #[cfg(test)]
            settlement_gate: std::sync::Mutex::new(None),
            pending_background: std::sync::atomic::AtomicBool::new(false),
            state: Mutex::new(State {
                mapper,
                events: Some(tx),
                pending_events: std::collections::VecDeque::from(vec![
                    terminal_event("turn-1"),
                    terminal_event("turn-2"),
                ]),
                runtime: None,
                stopper: None,
                generation: 0,
                session_id: None,
                initialize: Value::Null,
                setup: Value::Null,
                prompt_seq: 0,
                active_prompt: None,
                detached_requests: Vec::new(),
                step_boundary: -1,
                resumed_outcome: false,
                last_progress: tokio::time::Instant::now(),
                prompt_watchdog: None,
                resumed_session_awaiting_first_prompt: None,
                unsettled_reply_verify_generation: 0,
                unsettled_reply_verify: None,
                commands: None,
                previous_mode: None,
                prompt_request: None,
                prompt_settling: None,
                retry_prompt: None,
                profile_mcp_log: None,
                initial_prompt: InitialPrompt::default(),
                pending_steer: None,
                queued_steers: std::collections::VecDeque::new(),
                superseded_requests: Vec::new(),
                incomplete_turn_usage: false,
                pending_superseded_settle: None,
                pending_interrupt_outs: Vec::new(),
                queue_steers: false,
                prompt_texts: Default::default(),
                echo_state: EchoAccumulator::Fresh,
                echo_message_id: None,
                trailing_echo_blocks: Vec::new(),
                instruction_state: None,
                delivered_notes: None,
                delivered_context: Default::default(),
                delivery_seq: 0,
                cleared_compaction_epoch: 0,
                snapshot: Default::default(),
                loading_snapshot: None,
                snapshot_enabled: false,
                snapshot_needs_load: false,
                app_thread: None,
                activation_epoch: 0,
                replay_activity: None,
                deliveries: Vec::new(),
                flush_timer: None,
                subagent_flush_timer: None,
                restart_required: false,
                closed: false,
                runtime_mode: "full-access".into(),
                policy: config.policy.clone(),
                active_model: None,
                ordered_calls: Vec::new(),
                config_updates: 0,
                startup_updates: Vec::new(),
                update_steps: std::collections::HashSet::new(),
                held_updates: None,
            }),
            config,
            abandoned_run: std::sync::Mutex::new(None),
            spawning: Mutex::new(None),
        });

        // Spawn a drain task that blocks on `tx.reserve().await`, then abort it mid-drain.
        let drain_task = {
            let inner = inner.clone();
            tokio::spawn(async move {
                inner.drain_events(false).await;
            })
        };
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;
        assert!(!drain_task.is_finished());
        drain_task.abort();
        let _ = drain_task.await;

        // Neither event may be lost when the draining task was aborted before reserving a permit.
        assert_eq!(inner.state.lock().await.pending_events.len(), 2);

        // Drain again with `clear_sender_when_empty = true` while reading `rx`.
        let drain_final = {
            let inner = inner.clone();
            tokio::spawn(async move {
                inner.drain_events(true).await;
            })
        };
        let mut received = Vec::new();
        while let Some(ev) = rx.recv().await {
            let v = serde_json::to_value(&ev).unwrap();
            received.push(v["providerTurnId"].as_str().unwrap().to_owned());
        }
        drain_final.await.unwrap();

        assert_eq!(received, vec!["filler", "turn-1", "turn-2"]);
        assert!(
            inner.state.lock().await.events.is_none(),
            "drain_events(true) must clear state.events atomically when empty"
        );
    }
}
