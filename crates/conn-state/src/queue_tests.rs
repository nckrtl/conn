use conn_contract::support::JsNumber;
use conn_contract::{AnnotationRecordSource, from_json};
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

/// A running thread with three queued runs. The server's order is: annotation #4, message
/// `First`, annotation #7, message `Last`, which differs from the runs' ordinals.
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

fn record(id: &str, url: Option<&str>, pathname: Option<&str>, element: &str) -> AnnotationRecord {
    AnnotationRecord {
        id: id.to_owned(),
        comment: "c".to_owned(),
        source: Some(AnnotationRecordSource::Browser),
        url: url.map(str::to_owned),
        pathname: pathname.map(str::to_owned),
        element: Some(element.to_owned()),
        element_path: None,
        x: None,
        y: None,
        width: None,
        height: None,
        bounding_box: None,
        is_fixed: None,
        timestamp: None,
        component: None,
        components: None,
        controller: None,
        route: None,
        react: None,
        screen_size: None,
        scroll_position: None,
        breakpoint: None,
        appearance: None,
        change: None,
        metadata: None,
        screenshot: None,
        project_id: "proj-1".to_owned(),
        number: JsNumber(4.0),
        revision: JsNumber(1.0),
        status: AnnotationStatus::Todo,
        summary: None,
        question: None,
        has_screenshot: false,
        created_at: "2026-12-06T12:00:00Z".to_owned(),
        claimed_at: None,
        completed_at: None,
        queued_thread_id: Some(THREAD.to_owned()),
        claimed_by_thread_id: None,
    }
}

fn run_ids(rows: &[QueueRow]) -> Vec<&str> {
    rows.iter().map(|row| row.run_id.as_str()).collect()
}

#[test]
fn messages_and_annotations_share_the_server_queue_order() {
    let rows = mixed_queue().queue_rows(&[]);
    assert_eq!(run_ids(&rows), ["run-a4", "run-m1", "run-a7", "run-m2"]);
    let kinds: Vec<QueueRowKind> = rows.iter().map(|row| row.kind).collect();
    assert_eq!(
        kinds,
        [
            QueueRowKind::Annotation,
            QueueRowKind::Message,
            QueueRowKind::Annotation,
            QueueRowKind::Message,
        ]
    );
    assert_eq!(rows[1].text, "First");
    assert!(rows[1].annotation.is_none());
}

#[test]
fn annotation_rows_carry_number_comment_id_and_page_label() {
    let records = [record(
        "ann-4",
        Some("http://localhost:3000/settings/?tab=1#top"),
        Some("/settings/"),
        "button",
    )];
    let rows = mixed_queue().queue_rows(&records);
    let row = &rows[0];
    // The row shows the comment, not the prompt the run's message holds.
    assert_eq!(row.text, "Rename the button");
    let annotation = row.annotation.as_ref().expect("annotation row");
    assert_eq!(annotation.id, "ann-4");
    assert_eq!(annotation.number, 4);
    assert_eq!(annotation.comment, "Rename the button");
    assert_eq!(annotation.project_id, "proj-1");
    assert_eq!(annotation.status, AnnotationStatus::Todo);
    assert!(!annotation.question);
    assert_eq!(annotation.ids, ["ann-4"]);
    assert_eq!(
        annotation.page_label.as_deref(),
        Some("localhost:3000/settings")
    );
    // Without the annotation in the project's list, the row still draws, without a page.
    assert_eq!(
        rows[2]
            .annotation
            .as_ref()
            .and_then(|a| a.page_label.clone()),
        None
    );
}

#[test]
fn page_label_falls_back_to_path_then_device() {
    assert_eq!(
        annotation_page_label(&record("a", None, Some("/devices/sim"), "iPhone 18")).as_deref(),
        Some("/devices/sim")
    );
    assert_eq!(
        annotation_page_label(&record("a", Some(" "), None, "iPhone 18")).as_deref(),
        Some("iPhone 18")
    );
}

#[test]
fn page_label_of_a_pin_on_a_project_file_is_its_path() {
    let url = crate::file_annotation_url("/docs/flows/sync #2.mmd");
    assert_eq!(url, "conn-file:docs/flows/sync #2.mmd");
    assert_eq!(
        crate::file_annotation_path(&url),
        Some("docs/flows/sync #2.mmd")
    );
    assert_eq!(crate::file_annotation_path("conn-file:"), None);
    assert_eq!(crate::file_annotation_path("https://conn-file:x"), None);
    assert_eq!(
        annotation_page_label(&record(
            "a",
            Some(&url),
            Some("docs/flows/sync #2.mmd"),
            "Step 3"
        ))
        .as_deref(),
        Some("docs/flows/sync #2.mmd")
    );
}

#[test]
fn bin_removes_an_annotation_or_cancels_a_message() {
    let rows = mixed_queue().queue_rows(&[]);
    let bin = rows[0].bin(THREAD);
    let (method, payload) = bin.rpc().expect("annotation bin is an RPC");
    assert_eq!(method, "annotations.remove");
    assert_eq!(payload, json!({ "projectId": "proj-1", "ids": ["ann-4"] }));

    assert_eq!(
        rows[1].bin(THREAD),
        QueueRequest::CancelRun {
            thread_id: THREAD.to_owned(),
            run_id: "run-m1".to_owned(),
        }
    );
    assert!(rows[1].bin(THREAD).rpc().is_none());
}

#[test]
fn edit_updates_the_annotation_comment() {
    let rows = mixed_queue().queue_rows(&[]);
    let edit = rows[2].edit_annotation("  Tighten it more ").expect("edit");
    let (method, payload) = edit.rpc().expect("RPC");
    assert_eq!(method, "annotations.update");
    assert_eq!(
        payload,
        json!({ "projectId": "proj-1", "id": "ann-7", "comment": "Tighten it more" })
    );
    assert!(rows[2].edit_annotation("   ").is_none(), "blank comment");
    assert!(
        rows[1].edit_annotation("x").is_none(),
        "messages use queued-run.edit"
    );
}

#[test]
fn send_now_steers_the_active_run_or_starts_the_row() {
    let rows = mixed_queue().queue_rows(&[]);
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
fn reorder_moves_rows_across_kinds() {
    let rows = mixed_queue().queue_rows(&[]);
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
fn create_sends_no_thread_and_enqueue_keeps_its_shape() {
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

    // iOS still sends the retired enqueue; its payload keeps the contract's shape.
    let (method, payload) = enqueue_annotations("proj-1", THREAD, vec!["a".into(), "b".into()])
        .rpc()
        .expect("RPC");
    assert_eq!(method, "annotations.enqueue");
    assert_eq!(
        payload,
        json!({ "projectId": "proj-1", "threadId": THREAD, "annotationIds": ["a", "b"] })
    );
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
fn a_run_update_refreshes_the_annotation_row() {
    let mut state = mixed_queue();
    let revision = state.revision;
    let event: conn_contract::OrchestrationV2ThreadStreamItem = from_json(json!({
        "kind": "event",
        "sequence": 2,
        "event": {
            "id": "ev-2",
            "threadId": THREAD,
            "occurredAt": "2026-12-06T12:00:01.000Z",
            "type": "run.updated",
            "payload": annotation_run("run-a4", 4, 1, ("ann-4", 4, "Rename it to Save"))
        }
    }))
    .expect("valid event");
    assert!(state.apply(event));
    assert_ne!(state.revision, revision);
    assert_eq!(state.queue_rows(&[])[0].text, "Rename it to Save");
}

/// A steered annotation row that the provider declines comes back first in the queue as a new
/// run. Its message carries `annotationRun` (`{projectId, annotations}`) and the run carries the
/// annotation fields again (Conn Server `a_declined_annotation_steer_stays_an_annotation_run`).
#[test]
fn a_declined_annotation_steer_comes_back_as_an_annotation_row() {
    let mut state = mixed_queue();
    let event = |sequence: i64, kind: &str, payload: Value| {
        from_json::<conn_contract::OrchestrationV2ThreadStreamItem>(json!({
            "kind": "event",
            "sequence": sequence,
            "event": {
                "id": format!("ev-{sequence}"),
                "threadId": THREAD,
                "occurredAt": "2026-12-06T12:00:02.000Z",
                "type": kind,
                "payload": payload
            }
        }))
        .expect("valid event")
    };
    // The steer took run-a4 out of the queue.
    let mut steered = annotation_run("run-a4", 4, 1, ("ann-4", 4, "Rename the button"));
    steered["status"] = json!("cancelled");
    steered["queuePosition"] = Value::Null;
    assert!(state.apply(event(2, "run.updated", steered)));
    // The declined steer re-dispatches its message as a new run, first in the queue.
    let mut message = message("run-a4b", "1 annotation is waiting (#4). …prompt…");
    message["annotationRun"] = json!({
        "projectId": "proj-1",
        "annotations": [{ "id": "ann-4", "number": 4, "comment": "Rename the button", "status": "todo" }]
    });
    // The message decodes with its extra field; it shows once its run arrives.
    state.apply(event(3, "message.updated", message));
    assert!(state.apply(event(
        4,
        "run.created",
        annotation_run("run-a4b", 6, 1, ("ann-4", 4, "Rename the button")),
    )));

    let rows = state.queue_rows(&[]);
    assert_eq!(run_ids(&rows), ["run-a4b", "run-m1", "run-a7", "run-m2"]);
    let row = &rows[0];
    assert_eq!(row.kind, QueueRowKind::Annotation);
    assert_eq!(row.text, "Rename the button");
    let annotation = row.annotation.as_ref().expect("annotation row");
    assert_eq!(
        (
            annotation.id.as_str(),
            annotation.number,
            annotation.project_id.as_str()
        ),
        ("ann-4", 4, "proj-1")
    );
    assert_eq!(annotation.ids, ["ann-4"]);
    // The same commands as any annotation row.
    assert_eq!(
        row.bin(THREAD).rpc(),
        Some((
            ANNOTATIONS_REMOVE,
            json!({ "projectId": "proj-1", "ids": ["ann-4"] })
        ))
    );
    assert!(row.edit_annotation("Rename it").is_some());
    assert_eq!(
        row.send_now(THREAD, Some("run-active")),
        QueueRequest::PromoteToSteer {
            thread_id: THREAD.to_owned(),
            run_id: "run-a4b".to_owned(),
            target_run_id: "run-active".to_owned(),
        }
    );
    assert_eq!(
        before(move_down(THREAD, &rows, "run-a4b")),
        Some(Some("run-a7".to_owned()))
    );
}
