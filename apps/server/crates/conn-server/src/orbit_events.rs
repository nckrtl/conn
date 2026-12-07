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
    /// The run a `turn_started` was sent for.
    started: Option<String>,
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

    /// The events one shell row causes. `initial` marks the state a new connection starts
    /// from.
    pub fn observe(&mut self, row: &Value, initial: bool, now: &str) -> Vec<Value> {
        let Some(thread_id) = text(row, "id") else {
            return Vec::new();
        };
        if !followed(row) {
            self.threads.remove(thread_id);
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

        let run = text(row, "latestRunId");
        let status = text(row, "status").unwrap_or("idle");
        if let Some(run) = run
            && matches!(status, "starting" | "running" | "waiting")
            && seen.started.as_deref() != Some(run)
        {
            let mut event = base("turn_started", run, text(row, "latestRunStartedAt"));
            event.insert("runId".into(), json!(run));
            events.push(Value::Object(event));
            seen.started = Some(run.to_owned());
        }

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
                event.insert("runId".into(), json!(run));
                events.push(Value::Object(event));
                seen.waiting = Some(id);
            }
            Some((
                kind @ (ConnAttentionKind::TurnFinished | ConnAttentionKind::TurnFailed),
                _,
                run,
            )) => {
                let name = kind.as_str();
                let id = format!("{thread_id}:{name}:{run}");
                if seen.ended.as_deref() != Some(id.as_str()) {
                    let mut event = base(name, &run, text(row, "latestRunCompletedAt"));
                    event.insert("runId".into(), json!(run));
                    if kind == ConnAttentionKind::TurnFailed {
                        event.insert("errorClass".into(), row["lastErrorClass"].clone());
                        event.insert("errorCode".into(), row["lastErrorCode"].clone());
                    }
                    events.push(Value::Object(event));
                    seen.ended = Some(id);
                }
            }
            _ => {}
        }

        // A stopped run that had started: the attention rules raise nothing for it, but a
        // task must know its turn ended.
        if let Some(run) = run
            && matches!(status, "interrupted" | "cancelled")
            && !row["latestRunStartedAt"].is_null()
        {
            let id = format!("{thread_id}:turn_interrupted:{run}");
            if seen.ended.as_deref() != Some(id.as_str()) {
                let mut event = base("turn_interrupted", run, text(row, "latestRunCompletedAt"));
                event.insert("runId".into(), json!(run));
                events.push(Value::Object(event));
                seen.ended = Some(id);
            }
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
        let events = tracker.observe(&running, false, NOW);
        assert_eq!(types(&events), ["turn_started"]);
        assert_eq!(events[0]["eventId"], "t1:turn_started:r1");
        assert_eq!(events[0]["occurredAt"], "2026-12-07T09:00:00.000Z");
        assert!(
            tracker.observe(&running, false, NOW).is_empty(),
            "no repeat"
        );

        let mut asking = running.clone();
        asking["pendingRuntimeRequest"] =
            json!({"id": "q1", "kind": "user_input", "createdAt": "2026-12-07T09:01:00.000Z"});
        let events = tracker.observe(&asking, false, NOW);
        assert_eq!(types(&events), ["waiting_for_input"]);
        assert_eq!(events[0]["kind"], "input");
        assert_eq!(events[0]["requestId"], "q1");
        assert_eq!(events[0]["runId"], "r1");

        let mut approval = running.clone();
        approval["pendingRuntimeRequest"] = json!({"id": "a1", "kind": "command_approval"});
        let events = tracker.observe(&approval, false, NOW);
        assert_eq!(types(&events), ["input_resolved", "waiting_for_input"]);
        assert_eq!(events[0]["requestId"], "q1");
        assert_eq!(events[1]["kind"], "approval");

        let events = tracker.observe(&running, false, NOW);
        assert_eq!(types(&events), ["input_resolved"]);

        let mut done = row("completed", Some("r1"));
        done["latestRunCompletedAt"] = json!("2026-12-07T09:05:00.000Z");
        let events = tracker.observe(&done, false, NOW);
        assert_eq!(types(&events), ["turn_finished"]);
        assert_eq!(events[0]["occurredAt"], "2026-12-07T09:05:00.000Z");
        assert!(tracker.observe(&done, false, NOW).is_empty());

        // The next turn starts and fails.
        tracker.observe(&row("running", Some("r2")), false, NOW);
        let mut failed = row("failed", Some("r2"));
        failed["lastErrorClass"] = json!("provider_error");
        failed["lastErrorCode"] = json!("overloaded");
        let events = tracker.observe(&failed, false, NOW);
        assert_eq!(types(&events), ["turn_failed"]);
        assert_eq!(events[0]["errorClass"], "provider_error");
        assert_eq!(events[0]["errorCode"], "overloaded");
    }

    #[test]
    fn events_carry_no_text_from_the_thread() {
        let mut tracker = Tracker::new();
        let mut failed = row("failed", Some("r1"));
        failed["lastErrorClass"] = json!("provider_error");
        let events = tracker.observe(&failed, false, NOW);
        let wire = serde_json::to_string(&events).unwrap();
        assert!(!wire.contains("Secret plan"), "{wire}");
        assert!(!wire.contains("sk-live"), "{wire}");
    }

    #[test]
    fn an_interrupted_turn_ends_once_and_a_queued_cancel_says_nothing() {
        let mut tracker = Tracker::new();
        tracker.observe(&row("running", Some("r1")), false, NOW);
        let events = tracker.observe(&row("interrupted", Some("r1")), false, NOW);
        assert_eq!(types(&events), ["turn_interrupted"]);
        assert!(
            tracker
                .observe(&row("interrupted", Some("r1")), false, NOW)
                .is_empty()
        );

        let mut never_started = row("cancelled", Some("r2"));
        never_started["latestRunStartedAt"] = Value::Null;
        assert!(tracker.observe(&never_started, false, NOW).is_empty());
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
            assert!(tracker.observe(&skipped, false, NOW).is_empty(), "{field}");
        }
        assert!(tracker.is_empty());
        let mut delegated = row("running", Some("r1"));
        delegated["delegatedFrom"] = json!({"threadId": "parent"});
        let events = tracker.observe(&delegated, true, NOW);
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
