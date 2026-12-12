use conn_contract::from_json;
use serde_json::{Value, json};

use super::*;

const THREAD: &str = "thread-q";

fn run(id: &str, ordinal: i64, status: &str, position: Option<i64>) -> Value {
    json!({
        "id": id,
        "threadId": THREAD,
        "ordinal": ordinal,
        "providerInstanceId": "claudeAgent",
        "modelSelection": { "instanceId": "claudeAgent", "model": "claude-haiku-5-5" },
        "providerThreadId": null,
        "userMessageId": format!("msg-{id}"),
        "rootNodeId": null,
        "activeAttemptId": null,
        "status": status,
        "queuePosition": position,
        "requestedAt": "2026-12-06T12:00:00.000Z",
        "startedAt": null,
        "completedAt": null,
        "checkpointId": null,
        "contextHandoffId": null
    })
}

fn annotation_run(id: &str, ordinal: i64, position: i64, annotation: (&str, i64, &str)) -> Value {
    let mut value = run(id, ordinal, "queued", Some(position));
    value["kind"] = json!("annotation");
    value["annotationProjectId"] = json!("proj-1");
    value["annotationIds"] = json!([annotation.0]);
    value["annotations"] = json!([{
        "id": annotation.0,
        "number": annotation.1,
        "comment": annotation.2,
        "status": "todo"
    }]);
    value
}

fn message(run_id: &str, text: &str) -> Value {
    json!({
        "id": format!("msg-{run_id}"),
        "threadId": THREAD,
        "runId": run_id,
        "nodeId": null,
        "role": "user",
        "text": text,
        "attachments": [],
        "streaming": false,
        "createdBy": "user",
        "creationSource": "web",
        "createdAt": "2026-12-06T12:00:00.000Z",
        "updatedAt": "2026-12-06T12:00:00.000Z"
    })
}

fn thread_json() -> Value {
    crate::test_threads::thread_json(THREAD, "proj-1", |value| {
        value["status"] = json!("running");
    })
}

/// A running thread with four queued runs, two of them legacy `annotation` runs from an older
/// server. The server's order is: annotation #4, message `First`, annotation #7, message `Last`,
/// which differs from the runs' ordinals.
fn mixed_queue() -> ThreadState {
    let mut state = ThreadState::new(THREAD);
    let snapshot: conn_contract::OrchestrationV2ThreadStreamItem = from_json(json!({
        "kind": "snapshot",
        "snapshotSequence": 1,
        "projection": {
            "thread": thread_json(),
            "runs": [
                run("run-active", 1, "running", None),
                run("run-m1", 2, "queued", Some(2)),
                annotation_run("run-a7", 3, 3, ("ann-7", 7, "Tighten the padding")),
                annotation_run("run-a4", 4, 1, ("ann-4", 4, "Rename the button")),
                run("run-m2", 5, "queued", Some(4)),
            ],
            "attempts": [], "nodes": [], "subagents": [], "providerSessions": [],
            "providerThreads": [], "providerTurns": [], "runtimeRequests": [],
            "messages": [
                message("run-m1", "First"),
                message("run-a7", "1 annotation is waiting (#7). …prompt…"),
                message("run-a4", "1 annotation is waiting (#4). …prompt…"),
                message("run-m2", "Last"),
            ],
            "plans": [], "turnItems": [], "checkpointScopes": [], "checkpoints": [],
            "contextHandoffs": [], "contextTransfers": [], "visibleTurnItems": [],
            "updatedAt": "2026-12-06T12:00:00.000Z"
        }
    }))
    .expect("valid snapshot");
    assert!(state.apply(snapshot));
    state
}

fn run_ids(rows: &[QueueRow]) -> Vec<&str> {
    rows.iter().map(|row| row.run_id.as_str()).collect()
}

#[test]
fn every_queued_run_is_a_message_row_in_the_server_queue_order() {
    let rows = mixed_queue().queue_rows();
    assert_eq!(run_ids(&rows), ["run-a4", "run-m1", "run-a7", "run-m2"]);
    // A legacy annotation run shows its message, the older server's prompt.
    let texts: Vec<&str> = rows.iter().map(|row| row.text.as_str()).collect();
    assert_eq!(
        texts,
        [
            "1 annotation is waiting (#4). …prompt…",
            "First",
            "1 annotation is waiting (#7). …prompt…",
            "Last",
        ]
    );
}

#[test]
fn an_unknown_run_kind_still_decodes_as_a_message_row() {
    let mut state = mixed_queue();
    let mut future = run("run-x", 6, "queued", Some(5));
    future["kind"] = json!("something-new");
    // The thread cache serializes runs again: the unknown kind goes back out unchanged.
    let decoded: conn_contract::OrchestrationV2Run =
        from_json(future.clone()).expect("an unknown run kind decodes");
    assert_eq!(
        conn_contract::to_json(&decoded)["kind"],
        json!("something-new")
    );
    let event: conn_contract::OrchestrationV2ThreadStreamItem = from_json(json!({
        "kind": "event",
        "sequence": 2,
        "event": {
            "id": "ev-2",
            "threadId": THREAD,
            "occurredAt": "2026-12-06T12:00:01.000Z",
            "type": "run.created",
            "payload": future
        }
    }))
    .expect("an unknown run kind decodes");
    assert!(state.apply(event));
    state.apply(
        from_json(json!({
            "kind": "event",
            "sequence": 3,
            "event": {
                "id": "ev-3",
                "threadId": THREAD,
                "occurredAt": "2026-12-06T12:00:01.000Z",
                "type": "message.updated",
                "payload": message("run-x", "Later")
            }
        }))
        .expect("valid event"),
    );
    let rows = state.queue_rows();
    assert_eq!(rows.last().map(|row| row.text.as_str()), Some("Later"));
}

#[test]
fn file_annotation_urls_round_trip_their_path() {
    let url = crate::file_annotation_url("/docs/flows/sync #2.mmd");
    assert_eq!(url, "conn-file:docs/flows/sync #2.mmd");
    assert_eq!(
        crate::file_annotation_path(&url),
        Some("docs/flows/sync #2.mmd")
    );
    assert_eq!(crate::file_annotation_path("conn-file:"), None);
    assert_eq!(crate::file_annotation_path("https://conn-file:x"), None);
}

#[test]
fn bin_cancels_the_run_of_any_row() {
    let rows = mixed_queue().queue_rows();
    for (row, run_id) in rows.iter().zip(["run-a4", "run-m1"]) {
        assert_eq!(
            row.bin(THREAD),
            QueueRequest::CancelRun {
                thread_id: THREAD.to_owned(),
                run_id: run_id.to_owned(),
            }
        );
        assert!(row.bin(THREAD).rpc().is_none());
    }
}

#[test]
fn send_now_steers_the_active_run_or_starts_the_row() {
    let rows = mixed_queue().queue_rows();
    assert_eq!(
        rows[0].send_now(THREAD, Some("run-active")),
        QueueRequest::PromoteToSteer {
            thread_id: THREAD.to_owned(),
            run_id: "run-a4".to_owned(),
            target_run_id: "run-active".to_owned(),
        }
    );
    assert_eq!(
        rows[0].send_now(THREAD, None),
        QueueRequest::StartRun {
            thread_id: THREAD.to_owned(),
            run_id: "run-a4".to_owned(),
        }
    );
}

fn before(request: Option<QueueRequest>) -> Option<Option<String>> {
    match request? {
        QueueRequest::Reorder { before_run_id, .. } => Some(before_run_id),
        other => panic!("expected a reorder, got {other:?}"),
    }
}

#[test]
fn reorder_moves_rows() {
    let rows = mixed_queue().queue_rows();
    // [a4, m1, a7, m2]
    assert_eq!(before(move_up(THREAD, &rows, "run-a4")), None, "first row");
    assert_eq!(
        before(move_up(THREAD, &rows, "run-a7")),
        Some(Some("run-m1".to_owned()))
    );
    assert_eq!(
        before(move_down(THREAD, &rows, "run-a4")),
        Some(Some("run-a7".to_owned()))
    );
    assert_eq!(
        before(move_down(THREAD, &rows, "run-a7")),
        Some(None),
        "to the end"
    );
    assert_eq!(before(move_down(THREAD, &rows, "run-m2")), None, "last row");
    // Drag.
    assert_eq!(
        before(reorder_to(THREAD, &rows, "run-m2", 0)),
        Some(Some("run-a4".to_owned()))
    );
    assert_eq!(
        before(reorder_to(THREAD, &rows, "run-m1", 9)),
        Some(None),
        "past the end clamps to last"
    );
    assert_eq!(
        before(reorder_to(THREAD, &rows, "run-m1", 1)),
        None,
        "no move"
    );
    assert_eq!(before(reorder_to(THREAD, &rows, "run-gone", 0)), None);
    assert!(matches!(
        move_up(THREAD, &rows, "run-a7"),
        Some(QueueRequest::Reorder { thread_id, run_id, .. })
            if thread_id == THREAD && run_id == "run-a7"
    ));
}

#[test]
fn create_sends_no_thread() {
    let capture = crate::build_device_annotation_capture(
        "ann-9".to_owned(),
        "Fix it".to_owned(),
        "iPhone".to_owned(),
        "/sim".to_owned(),
        crate::AnnotationPinPoint {
            x_pct: 10.0,
            y_pct: 10.0,
            viewport_w: 100.0,
            viewport_h: 100.0,
        },
    );
    let (method, payload) = create_annotation("proj-1", capture).rpc().expect("RPC");
    assert_eq!(method, "annotations.create");
    assert_eq!(payload["projectId"], json!("proj-1"));
    assert_eq!(payload["annotation"]["id"], json!("ann-9"));
    // Annotations queue nowhere: a create names no thread.
    assert!(payload.get("threadId").is_none(), "{payload}");
}

#[test]
fn claim_changes_build_their_requests() {
    let rpc = |change, thread| {
        claim_change_request("proj-1", "ann-9", change, thread)
            .map(|request| request.rpc().expect("an annotation RPC"))
    };
    assert_eq!(
        rpc(ClaimChange::Claim, Some(THREAD)),
        Some((
            "annotations.claim",
            json!({ "projectId": "proj-1", "id": "ann-9", "threadId": THREAD })
        ))
    );
    // A claim needs a thread to hold it: a new-thread draft cannot claim.
    assert_eq!(rpc(ClaimChange::Claim, None), None);
    // Release and Complete act on any claim, so they send no thread.
    for thread in [Some(THREAD), None] {
        assert_eq!(
            rpc(ClaimChange::Release, thread),
            Some((
                "annotations.release",
                json!({ "projectId": "proj-1", "id": "ann-9" })
            ))
        );
        assert_eq!(
            rpc(ClaimChange::Complete, thread),
            Some((
                "annotations.complete",
                json!({ "projectId": "proj-1", "id": "ann-9" })
            ))
        );
    }
}

#[test]
fn the_client_builds_no_annotation_prompt_and_keeps_no_watch_state() {
    let source = include_str!("annotations.rs");
    for gone in [
        "fn build_annotation_prompt",
        "fn waiting_ids_to_send",
        "Act as the orchestrator",
    ] {
        assert!(!source.contains(gone), "{gone} is still in annotations.rs");
    }
}

#[test]
fn a_cancelled_legacy_annotation_run_leaves_the_queue() {
    let mut state = mixed_queue();
    let mut cancelled = annotation_run("run-a4", 4, 1, ("ann-4", 4, "Rename the button"));
    cancelled["status"] = json!("cancelled");
    cancelled["queuePosition"] = Value::Null;
    let event: conn_contract::OrchestrationV2ThreadStreamItem = from_json(json!({
        "kind": "event",
        "sequence": 2,
        "event": {
            "id": "ev-2",
            "threadId": THREAD,
            "occurredAt": "2026-12-06T12:00:01.000Z",
            "type": "run.updated",
            "payload": cancelled
        }
    }))
    .expect("valid event");
    assert!(state.apply(event));
    assert_eq!(run_ids(&state.queue_rows()), ["run-m1", "run-a7", "run-m2"]);
}
