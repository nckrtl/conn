//! Thread and turn events for a sidecar on the same host (Orbit's agent), derived from the
//! shell stream (`orchestration.subscribeShell`). `GET /api/orbit/events` (`routes/orbit.rs`)
//! sends them as server-sent events; the contract is in `docs/orbit-sidecar.md`.
//!
//! - The rules for "waiting for input", "finished" and "failed" are the attention rules
//!   (`conn_engine::shell_need`), so a sidecar sees the same moments iOS push does. Snooze and
//!   "the user opened the thread" do not apply: they are about a person, not a task.
//! - A tracker lives for one connection and holds one small entry per live thread. A
//!   reconnecting reader gets each thread's current state again, marked `initial`; event IDs
//!   are stable (`<thread>:<type>:<run or request>`), so the reader drops repeats by ID.
//! - Events carry IDs, kinds, times and error classes, never message text, titles, error
//!   messages or paths.

use std::collections::HashMap;

use conn_contract::attention::ConnAttentionKind;
use serde_json::{Map, Value, json};

/// The versions of this event contract. A change to an event's shape raises it.
pub const EVENTS_VERSION: u32 = 1;

/// What the tracker last said about one thread.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Seen {
    /// The run the last `turn_started` was sent for.
    started: Option<String>,
    /// A run with a `turn_started` and no end event yet.
    open: Option<String>,
    /// The request a `waiting_for_input` is open for.
    waiting: Option<String>,
    /// The ID of the last end event (`turn_finished`, `turn_failed`, `turn_interrupted`).
    ended: Option<String>,
}

/// Derives events from shell rows. One per connection.
#[derive(Debug, Default)]
pub struct Tracker {
    threads: HashMap<String, Seen>,
}

fn text<'a>(row: &'a Value, field: &str) -> Option<&'a str> {
    row.get(field).and_then(Value::as_str)
}

/// A thread a task's agent runs in: not a provider subagent or a side chat, not archived or
/// deleted. Delegated threads count; they carry `delegated: true`.
fn followed(row: &Value) -> bool {
    let lineage = &row["lineage"];
    lineage["relationshipToParent"] != "subagent"
        && lineage["sideChat"] != true
        && row["archivedAt"].is_null()
        && row["deletedAt"].is_null()
}

/// The run the row shows at work now, with its start time. `latestRunId` names the newest
/// run, a queued follow-up included, so the active run comes first.
fn running_run(row: &Value) -> Option<(&str, Option<&str>)> {
    if let Some(active) = text(row, "activeRunId") {
        let at = text(row, "activityRunStartedAt").or_else(|| {
            (text(row, "latestRunId") == Some(active))
                .then(|| text(row, "latestRunStartedAt"))
                .flatten()
        });
        return Some((active, at));
    }
    let latest = text(row, "latestRunId")?;
    matches!(
        text(row, "status"),
        Some("starting" | "running" | "waiting")
    )
    .then(|| (latest, text(row, "latestRunStartedAt")))
}

/// Whether the row itself tells how `run` ended: it is the latest run and is over.
fn row_ends(row: &Value, run: &str) -> bool {
    text(row, "latestRunId") == Some(run)
        && matches!(
            text(row, "status"),
            Some("completed" | "failed" | "interrupted" | "cancelled" | "rolled_back")
        )
}

/// The end event a run's final status calls for, if it is final.
fn end_kind(status: &str) -> Option<&'static str> {
    match status {
        "completed" => Some("turn_finished"),
        "failed" => Some("turn_failed"),
        "interrupted" | "cancelled" | "rolled_back" => Some("turn_interrupted"),
        _ => None,
    }
}

impl Tracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// How many threads the tracker holds; for the tests.
    pub fn len(&self) -> usize {
        self.threads.len()
    }

    pub fn is_empty(&self) -> bool {
        self.threads.is_empty()
    }

    /// A thread left the shell: forget it.
    pub fn removed(&mut self, thread_id: &str) {
        self.threads.remove(thread_id);
    }

    /// A started run with no end event that `row` no longer describes: the row moved on to a
    /// newer run. The caller reads its final state (`Engine::run_outcome`) and passes it to
    /// [`Tracker::observe`], so the end event is not lost.
    pub fn stale_run(&self, row: &Value) -> Option<(String, String)> {
        let thread_id = text(row, "id")?;
        let open = self.threads.get(thread_id)?.open.as_deref()?;
        let still_running = running_run(row).is_some_and(|(run, _)| run == open);
        (!still_running && !row_ends(row, open)).then(|| (thread_id.to_owned(), open.to_owned()))
    }

    /// The events one shell row causes. `initial` marks the state a new connection starts
    /// from. `outcome` is the final state of [`Tracker::stale_run`]'s run, when there is one.
    pub fn observe(
        &mut self,
        row: &Value,
        initial: bool,
        now: &str,
        outcome: Option<&Value>,
    ) -> Vec<Value> {
        let Some(thread_id) = text(row, "id") else {
            return Vec::new();
        };
        let follow = followed(row);
        if !follow && !self.threads.contains_key(thread_id) {
            return Vec::new();
        }
        let seen = self.threads.entry(thread_id.to_owned()).or_default();
        let mut events = Vec::new();
        let base = |kind: &str, subject: &str, at: Option<&str>| {
            let mut event = Map::new();
            event.insert("version".into(), json!(EVENTS_VERSION));
            event.insert(
                "eventId".into(),
                json!(format!("{thread_id}:{kind}:{subject}")),
            );
            event.insert("type".into(), json!(kind));
            event.insert("threadId".into(), json!(thread_id));
            event.insert("projectId".into(), row["projectId"].clone());
            event.insert(
                "delegated".into(),
                json!(row.get("delegatedFrom").is_some_and(|d| !d.is_null())),
            );
            event.insert("occurredAt".into(), json!(at.unwrap_or(now)));
            event.insert("initial".into(), json!(initial));
            event
        };
        // Sends one end event once, and closes the run it ends.
        let end = |seen: &mut Seen,
                   events: &mut Vec<Value>,
                   kind: &str,
                   run: &str,
                   at: Option<&str>,
                   error: Option<(Value, Value)>| {
            let id = format!("{thread_id}:{kind}:{run}");
            if seen.ended.as_deref() == Some(id.as_str()) {
                return;
            }
            let mut event = base(kind, run, at);
            event.insert("runId".into(), json!(run));
            if let Some((class, code)) = error {
                event.insert("errorClass".into(), class);
                event.insert("errorCode".into(), code);
            }
            events.push(Value::Object(event));
            seen.ended = Some(id);
            if seen.open.as_deref() == Some(run) {
                seen.open = None;
            }
        };

        // An earlier run the row moved past: its end comes first, from its stored state.
        if let Some(outcome) = outcome
            && let Some(open) = seen.open.clone()
            && outcome["runId"] == open.as_str()
            && let Some(kind) = outcome["status"].as_str().and_then(end_kind)
        {
            // A `turn_started` was sent for it, so it ends even if it was stopped before the
            // provider started (`startedAt` null).
            let error = (kind == "turn_failed")
                .then(|| (outcome["errorClass"].clone(), outcome["errorCode"].clone()));
            let at = outcome["completedAt"].as_str();
            end(seen, &mut events, kind, &open, at, error);
            seen.open = None;
        }

        // A thread that is no longer followed (archived, say) still ends the run it opened,
        // then is forgotten. Archiving cancels a run that was still preparing.
        if !follow {
            if let Some(open) = seen.open.clone()
                && row_ends(row, &open)
                && let Some(kind) = text(row, "status").and_then(end_kind)
            {
                let error = (kind == "turn_failed")
                    .then(|| (row["lastErrorClass"].clone(), row["lastErrorCode"].clone()));
                let at = text(row, "latestRunCompletedAt");
                end(seen, &mut events, kind, &open, at, error);
            }
            self.threads.remove(thread_id);
            return events;
        }

        if let Some((run, at)) = running_run(row)
            && seen.started.as_deref() != Some(run)
        {
            let mut event = base("turn_started", run, at);
            event.insert("runId".into(), json!(run));
            events.push(Value::Object(event));
            seen.started = Some(run.to_owned());
            seen.open = Some(run.to_owned());
        }

        let latest = text(row, "latestRunId");
        let need = conn_engine::shell_need(row);
        let open_request = match &need {
            Some((ConnAttentionKind::Approval | ConnAttentionKind::Input, Some(id), _)) => {
                Some(id.as_str())
            }
            _ => None,
        };
        if let Some(previous) = seen.waiting.clone()
            && open_request != Some(previous.as_str())
        {
            let mut event = base("input_resolved", &previous, None);
            event.insert("requestId".into(), json!(previous));
            events.push(Value::Object(event));
            seen.waiting = None;
        }

        match need {
            Some((
                kind @ (ConnAttentionKind::Approval | ConnAttentionKind::Input),
                Some(id),
                _,
            )) if seen.waiting.as_deref() != Some(id.as_str()) => {
                let at = row["pendingRuntimeRequest"]["createdAt"].as_str();
                let mut event = base("waiting_for_input", &id, at);
                event.insert("kind".into(), json!(kind.as_str()));
                event.insert("requestId".into(), json!(id));
                event.insert(
                    "runId".into(),
                    json!(running_run(row).map(|(run, _)| run).or(latest)),
                );
                events.push(Value::Object(event));
                seen.waiting = Some(id);
            }
            Some((
                kind @ (ConnAttentionKind::TurnFinished | ConnAttentionKind::TurnFailed),
                _,
                run,
            )) => {
                let error = (kind == ConnAttentionKind::TurnFailed)
                    .then(|| (row["lastErrorClass"].clone(), row["lastErrorCode"].clone()));
                let at = text(row, "latestRunCompletedAt");
                end(seen, &mut events, kind.as_str(), &run, at, error);
            }
            _ => {}
        }

        // A stopped run: the attention rules raise nothing for it, but a task must know its
        // turn ended. That holds for a run that had started, and for any run a `turn_started`
        // was sent for, even one stopped while it prepared (`startedAt` null).
        if let Some(run) = latest
            && matches!(
                text(row, "status"),
                Some("interrupted" | "cancelled" | "rolled_back")
            )
            && (!row["latestRunStartedAt"].is_null() || seen.open.as_deref() == Some(run))
        {
            let at = text(row, "latestRunCompletedAt");
            end(seen, &mut events, "turn_interrupted", run, at, None);
        }
        events
    }
}

/// One server-sent event: `id`, `event` and a one-line JSON `data`.
pub fn sse_frame(event: &Value) -> String {
    let id = event["eventId"].as_str().unwrap_or_default();
    let kind = event["type"].as_str().unwrap_or("message");
    // `serde_json` never writes a raw newline into compact JSON.
    let data = serde_json::to_string(event).unwrap_or_else(|_| "{}".to_owned());
    format!("id: {id}\nevent: {kind}\ndata: {data}\n\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: &str = "2026-12-07T10:00:00.000Z";

    fn row(status: &str, run: Option<&str>) -> Value {
        json!({
            "id": "t1", "projectId": "p1", "title": "Secret plan", "status": status,
            "latestRunId": run, "latestRunStartedAt": run.map(|_| "2026-12-07T09:00:00.000Z"),
            "latestRunCompletedAt": null, "pendingRuntimeRequest": null,
            "lineage": {}, "archivedAt": null, "deletedAt": null, "delegatedFrom": null,
            "lastError": "token sk-live-123 rejected", "lastErrorClass": null,
            "lastErrorCode": null, "pendingBackgroundTasks": [],
        })
    }

    fn types(events: &[Value]) -> Vec<&str> {
        events.iter().filter_map(|e| e["type"].as_str()).collect()
    }

    #[test]
    fn a_turn_starts_asks_resumes_and_finishes() {
        let mut tracker = Tracker::new();
        let running = row("running", Some("r1"));
        let events = tracker.observe(&running, false, NOW, None);
        assert_eq!(types(&events), ["turn_started"]);
        assert_eq!(events[0]["eventId"], "t1:turn_started:r1");
        assert_eq!(events[0]["occurredAt"], "2026-12-07T09:00:00.000Z");
        assert!(
            tracker.observe(&running, false, NOW, None).is_empty(),
            "no repeat"
        );

        let mut asking = running.clone();
        asking["pendingRuntimeRequest"] =
            json!({"id": "q1", "kind": "user_input", "createdAt": "2026-12-07T09:01:00.000Z"});
        let events = tracker.observe(&asking, false, NOW, None);
        assert_eq!(types(&events), ["waiting_for_input"]);
        assert_eq!(events[0]["kind"], "input");
        assert_eq!(events[0]["requestId"], "q1");
        assert_eq!(events[0]["runId"], "r1");

        let mut approval = running.clone();
        approval["pendingRuntimeRequest"] = json!({"id": "a1", "kind": "command_approval"});
        let events = tracker.observe(&approval, false, NOW, None);
        assert_eq!(types(&events), ["input_resolved", "waiting_for_input"]);
        assert_eq!(events[0]["requestId"], "q1");
        assert_eq!(events[1]["kind"], "approval");

        let events = tracker.observe(&running, false, NOW, None);
        assert_eq!(types(&events), ["input_resolved"]);

        let mut done = row("completed", Some("r1"));
        done["latestRunCompletedAt"] = json!("2026-12-07T09:05:00.000Z");
        let events = tracker.observe(&done, false, NOW, None);
        assert_eq!(types(&events), ["turn_finished"]);
        assert_eq!(events[0]["occurredAt"], "2026-12-07T09:05:00.000Z");
        assert!(tracker.observe(&done, false, NOW, None).is_empty());

        // The next turn starts and fails.
        tracker.observe(&row("running", Some("r2")), false, NOW, None);
        let mut failed = row("failed", Some("r2"));
        failed["lastErrorClass"] = json!("provider_error");
        failed["lastErrorCode"] = json!("overloaded");
        let events = tracker.observe(&failed, false, NOW, None);
        assert_eq!(types(&events), ["turn_failed"]);
        assert_eq!(events[0]["errorClass"], "provider_error");
        assert_eq!(events[0]["errorCode"], "overloaded");
    }

    #[test]
    fn a_run_that_ends_behind_a_queued_follow_up_still_ends() {
        let mut tracker = Tracker::new();
        let mut running = row("running", Some("r1"));
        running["activeRunId"] = json!("r1");
        assert_eq!(
            types(&tracker.observe(&running, false, NOW, None)),
            ["turn_started"]
        );

        // A follow-up is queued: `latestRunId` names it while r1 still runs.
        let mut queued = row("queued", Some("r2"));
        queued["activeRunId"] = json!("r1");
        queued["latestRunStartedAt"] = Value::Null;
        assert_eq!(tracker.stale_run(&queued), None, "r1 still runs");
        assert!(tracker.observe(&queued, false, NOW, None).is_empty());

        // r1 captures its result; the row shows only the queued run.
        queued["activeRunId"] = Value::Null;
        let stale = tracker.stale_run(&queued).unwrap();
        assert_eq!(stale, ("t1".to_owned(), "r1".to_owned()));
        let capturing = json!({"runId": "r1", "status": "waiting",
            "startedAt": "2026-12-07T09:00:00.000Z", "completedAt": null,
            "errorClass": null, "errorCode": null});
        assert!(
            tracker
                .observe(&queued, false, NOW, Some(&capturing))
                .is_empty()
        );

        // r1 failed and r2 started: r1's end comes first, with its error class.
        let mut next = row("running", Some("r2"));
        next["activeRunId"] = json!("r2");
        assert_eq!(tracker.stale_run(&next).unwrap().1, "r1");
        let failed = json!({"runId": "r1", "status": "failed",
            "startedAt": "2026-12-07T09:00:00.000Z", "completedAt": "2026-12-07T09:03:00.000Z",
            "errorClass": "provider_error", "errorCode": "overloaded"});
        let events = tracker.observe(&next, false, NOW, Some(&failed));
        assert_eq!(types(&events), ["turn_failed", "turn_started"]);
        assert_eq!(events[0]["runId"], "r1");
        assert_eq!(events[0]["errorClass"], "provider_error");
        assert_eq!(events[0]["errorCode"], "overloaded");
        assert_eq!(events[0]["occurredAt"], "2026-12-07T09:03:00.000Z");
        assert_eq!(events[1]["runId"], "r2");
        assert_eq!(tracker.stale_run(&next), None);

        // r2 is interrupted behind r3; then r3 completes on its own row.
        let mut third = row("running", Some("r3"));
        third["activeRunId"] = json!("r3");
        let interrupted = json!({"runId": "r2", "status": "interrupted",
            "startedAt": NOW, "completedAt": NOW, "errorClass": null, "errorCode": null});
        let events = tracker.observe(&third, false, NOW, Some(&interrupted));
        assert_eq!(types(&events), ["turn_interrupted", "turn_started"]);
        let done = row("completed", Some("r3"));
        assert_eq!(tracker.stale_run(&done), None, "the row itself ends r3");
        assert_eq!(
            types(&tracker.observe(&done, false, NOW, None)),
            ["turn_finished"]
        );
    }

    /// A run that is preparing: active, with no start time yet.
    fn preparing(run: &str) -> Value {
        let mut row = row("preparing", Some(run));
        row["activeRunId"] = json!(run);
        row["latestRunStartedAt"] = Value::Null;
        row
    }

    #[test]
    fn a_run_stopped_while_it_prepared_still_ends() {
        let mut tracker = Tracker::new();
        let events = tracker.observe(&preparing("r1"), false, NOW, None);
        assert_eq!(types(&events), ["turn_started"]);
        assert_eq!(events[0]["occurredAt"], NOW, "no start time yet");

        // Stopped before the provider started: interrupted, `startedAt` still null.
        let mut stopped = row("interrupted", Some("r1"));
        stopped["latestRunStartedAt"] = Value::Null;
        stopped["latestRunCompletedAt"] = json!("2026-12-07T09:01:00.000Z");
        let events = tracker.observe(&stopped, false, NOW, None);
        assert_eq!(types(&events), ["turn_interrupted"]);
        assert_eq!(events[0]["runId"], "r1");
        assert!(tracker.observe(&stopped, false, NOW, None).is_empty());

        // A run cancelled before it was ever announced stays silent.
        let mut queued_cancel = row("cancelled", Some("r9"));
        queued_cancel["latestRunStartedAt"] = Value::Null;
        assert!(tracker.observe(&queued_cancel, false, NOW, None).is_empty());
    }

    #[test]
    fn a_preparing_run_the_row_moved_past_still_ends() {
        let mut tracker = Tracker::new();
        tracker.observe(&preparing("r1"), false, NOW, None);
        let mut next = row("running", Some("r2"));
        next["activeRunId"] = json!("r2");
        assert_eq!(tracker.stale_run(&next).unwrap().1, "r1");
        let stopped = json!({"runId": "r1", "status": "interrupted", "startedAt": null,
            "completedAt": NOW, "errorClass": null, "errorCode": null});
        let events = tracker.observe(&next, false, NOW, Some(&stopped));
        assert_eq!(types(&events), ["turn_interrupted", "turn_started"]);
        assert_eq!(events[0]["runId"], "r1");
    }

    #[test]
    fn archiving_a_thread_ends_its_preparing_run() {
        let mut tracker = Tracker::new();
        tracker.observe(&preparing("r1"), false, NOW, None);
        let mut archived = row("cancelled", Some("r1"));
        archived["latestRunStartedAt"] = Value::Null;
        archived["archivedAt"] = json!(NOW);
        let events = tracker.observe(&archived, false, NOW, None);
        assert_eq!(types(&events), ["turn_interrupted"]);
        assert_eq!(events[0]["runId"], "r1");
        assert!(tracker.is_empty(), "the archived thread is forgotten");
        assert!(tracker.observe(&archived, false, NOW, None).is_empty());
    }

    #[test]
    fn events_carry_no_text_from_the_thread() {
        let mut tracker = Tracker::new();
        let mut failed = row("failed", Some("r1"));
        failed["lastErrorClass"] = json!("provider_error");
        let events = tracker.observe(&failed, false, NOW, None);
        let wire = serde_json::to_string(&events).unwrap();
        assert!(!wire.contains("Secret plan"), "{wire}");
        assert!(!wire.contains("sk-live"), "{wire}");
    }

    #[test]
    fn an_interrupted_turn_ends_once_and_a_queued_cancel_says_nothing() {
        let mut tracker = Tracker::new();
        tracker.observe(&row("running", Some("r1")), false, NOW, None);
        let events = tracker.observe(&row("interrupted", Some("r1")), false, NOW, None);
        assert_eq!(types(&events), ["turn_interrupted"]);
        assert!(
            tracker
                .observe(&row("interrupted", Some("r1")), false, NOW, None)
                .is_empty()
        );

        let mut never_started = row("cancelled", Some("r2"));
        never_started["latestRunStartedAt"] = Value::Null;
        assert!(tracker.observe(&never_started, false, NOW, None).is_empty());
    }

    #[test]
    fn subagents_side_chats_and_archived_threads_are_not_followed() {
        let mut tracker = Tracker::new();
        for (field, value) in [
            ("lineage", json!({"relationshipToParent": "subagent"})),
            ("lineage", json!({"sideChat": true})),
            ("archivedAt", json!(NOW)),
        ] {
            let mut skipped = row("running", Some("r1"));
            skipped[field] = value;
            assert!(
                tracker.observe(&skipped, false, NOW, None).is_empty(),
                "{field}"
            );
        }
        assert!(tracker.is_empty());
        let mut delegated = row("running", Some("r1"));
        delegated["delegatedFrom"] = json!({"threadId": "parent"});
        let events = tracker.observe(&delegated, true, NOW, None);
        assert_eq!(events[0]["delegated"], true);
        assert_eq!(events[0]["initial"], true);
        tracker.removed("t1");
        assert!(tracker.is_empty());
    }

    #[test]
    fn a_frame_is_one_server_sent_event() {
        let event = json!({"eventId": "t1:turn_started:r1", "type": "turn_started",
            "threadId": "t1", "note": "a\nb"});
        let frame = sse_frame(&event);
        assert!(frame.starts_with("id: t1:turn_started:r1\nevent: turn_started\ndata: {"));
        assert!(frame.ends_with("}\n\n"));
        assert_eq!(frame.matches('\n').count(), 4, "{frame}");
    }
}
