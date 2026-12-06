//! Annotation runs: an annotation is a queued message of kind `annotation`.

use super::*;

const PROJECT: &str = "annotations-project";

fn note(id: &str, number: i64, comment: &str, status: &str) -> Value {
    json!({
        "id": id, "number": number, "comment": comment, "status": status,
        "projectId": PROJECT, "revision": 1, "hasScreenshot": false,
        "createdAt": "2026-12-06T10:00:00.000Z",
    })
}

async fn enqueue(engine: &SqliteEngine, thread: &str, notes: Vec<Value>) -> Vec<String> {
    let runs = engine
        .enqueue_annotations(thread.into(), PROJECT.into(), notes.clone())
        .await
        .unwrap_or_else(|e| panic!("enqueue refused: {e:?}"));
    // Each run names the annotation it was queued for.
    for run in &runs {
        assert!(notes.iter().any(|n| n["id"] == run.annotation_id.as_str()));
    }
    runs.into_iter().map(|run| run.run_id).collect()
}

async fn refresh(engine: &SqliteEngine, notes: Vec<Value>) {
    engine
        .refresh_annotation_runs(PROJECT.into(), notes)
        .await
        .unwrap();
}

fn run<'a>(p: &'a Value, id: &str) -> &'a Value {
    p["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == id)
        .unwrap_or_else(|| panic!("no run {id}: {}", p["runs"]))
}

fn message_text(p: &Value, run_id: &str) -> String {
    let id = run(p, run_id)["userMessageId"].as_str().unwrap().to_owned();
    p["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == id.as_str())
        .unwrap_or_else(|| panic!("no message {id}"))["text"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or_default()
}

/// The `queued_turn` items' first lines: what each started annotation run sent.
fn started_prompts(p: &Value) -> Vec<String> {
    item_texts(p)
        .into_iter()
        .filter_map(|t| {
            t.strip_prefix("queued_turn ")
                .map(|t| first_line(t).to_owned())
        })
        .collect()
}

/// A thread whose first run hangs, so whatever follows queues behind it.
async fn busy_thread(
    engine: &SqliteEngine,
) -> Subscription<conn_contract::ThreadStreamItem, conn_contract::GetThreadProjectionError> {
    dispatch(engine, create("t1", "c1")).await;
    let mut thread = engine
        .subscribe_thread(from_json(json!({"threadId": "t1"})).unwrap())
        .await
        .unwrap();
    next(&mut thread).await;
    dispatch(engine, message("t1", "c2", "hang")).await;
    until_provider_turn(&mut thread).await;
    thread
}

fn queue_message(command: &str, text: &str) -> Value {
    message_with(
        "t1",
        command,
        text,
        json!({"type": "queue_after_active"}),
        None,
    )
}

async fn interrupt_first(engine: &SqliteEngine) {
    dispatch(
        engine,
        json!({"type": "run.interrupt", "commandId": "stop-1", "threadId": "t1", "runId": "run:t1:1"}),
    )
    .await;
}

/// Annotations queue in order among messages, reorder like messages, and adjacent annotation
/// runs go out as one prompt; a message between them keeps them apart.
#[tokio::test(flavor = "current_thread")]
async fn annotation_runs_queue_reorder_and_merge_only_when_adjacent() {
    let db = TempDb::new("annotation-queue");
    let (engine, provider) = open(&db);
    let mut thread = busy_thread(&engine).await;

    assert_eq!(
        enqueue(
            &engine,
            "t1",
            vec![note("a1", 1, "Tighten padding", "todo")]
        )
        .await,
        ["run:t1:2"]
    );
    dispatch(&engine, queue_message("c3", "a message")).await;
    assert_eq!(
        enqueue(
            &engine,
            "t1",
            vec![
                note("a2", 2, "Bigger title", "todo"),
                note("a3", 3, "Fix the icon", "todo"),
            ]
        )
        .await,
        ["run:t1:4", "run:t1:5"]
    );
    // Already queued: no second run.
    assert!(
        enqueue(
            &engine,
            "t1",
            vec![note("a1", 1, "Tighten padding", "todo")]
        )
        .await
        .is_empty()
    );

    let p = projection(&engine, "t1").await;
    let queued = run(&p, "run:t1:2");
    assert_eq!(queued["status"], "queued");
    assert_eq!(queued["kind"], "annotation");
    assert_eq!(queued["annotationProjectId"], PROJECT);
    assert_eq!(queued["annotationIds"], json!(["a1"]));
    assert_eq!(queued["annotations"][0]["comment"], "Tighten padding");
    assert_eq!(queued["annotations"][0]["number"], 1);
    assert!(run(&p, "run:t1:3")["kind"].is_null());
    let positions: Vec<i64> = ["run:t1:2", "run:t1:3", "run:t1:4", "run:t1:5"]
        .iter()
        .map(|id| run(&p, id)["queuePosition"].as_i64().unwrap())
        .collect();
    assert_eq!(positions, [1, 2, 3, 4]);
    let text = message_text(&p, "run:t1:2");
    assert_eq!(first_line(&text), "1 annotation is waiting (#1).");
    assert!(text.contains("- #1 (id a1): Tighten padding"), "{text}");
    assert!(text.contains("Keep up to 5 worker sub-agents"), "{text}");

    // Move #3 right behind #1: they join. #2 stays behind the message.
    dispatch(
        &engine,
        json!({"type": "queued-run.reorder", "commandId": "c4", "threadId": "t1",
               "runId": "run:t1:5", "beforeRunId": "run:t1:3"}),
    )
    .await;
    interrupt_first(&engine).await;
    until_run_ends(&mut thread).await;
    let p = run_to_end(&engine, "t1", "run:t1:4").await;
    assert_eq!(
        run_statuses(&p),
        [
            ("run:t1:1".into(), "interrupted".into()),
            ("run:t1:2".into(), "completed".into()),
            ("run:t1:3".into(), "completed".into()),
            ("run:t1:4".into(), "completed".into()),
            ("run:t1:5".into(), "cancelled".into()),
        ]
    );
    assert!(run(&p, "run:t1:5")["startedAt"].is_null());
    assert_eq!(run(&p, "run:t1:2")["annotationIds"], json!(["a1", "a3"]));
    assert_eq!(
        started_prompts(&p),
        [
            "2 annotations are waiting (#1, #3).",
            "a message",
            "1 annotation is waiting (#2).",
        ]
    );
    let prompts = crate::lock(&provider.prompts).clone();
    assert!(
        prompts
            .iter()
            .any(|p| p.contains("- #1 (id a1): Tighten padding")
                && p.contains("- #3 (id a3): Fix the icon")
                && !p.contains("#2"))
    );
}

/// Annotations sent together to an idle thread start at once, as one prompt.
#[tokio::test(flavor = "current_thread")]
async fn annotations_enqueued_on_an_idle_thread_start_together() {
    let db = TempDb::new("annotation-idle");
    let (engine, _) = open(&db);
    dispatch(&engine, create("t1", "c1")).await;
    let runs = enqueue(
        &engine,
        "t1",
        vec![
            note("a1", 1, "One", "todo"),
            note("a2", 2, "Two", "done"),
            note("a3", 3, "Three", "todo"),
        ],
    )
    .await;
    // A done annotation gets no run.
    assert_eq!(runs, ["run:t1:1", "run:t1:2"]);
    let p = run_to_end(&engine, "t1", "run:t1:1").await;
    assert_eq!(run(&p, "run:t1:1")["annotationIds"], json!(["a1", "a3"]));
    assert_eq!(run(&p, "run:t1:2")["status"], "cancelled");
    assert_eq!(started_prompts(&p), ["2 annotations are waiting (#1, #3)."]);
}

/// The texts of the turn items, first lines only.
fn first_lines(p: &Value) -> Vec<String> {
    local_item_texts(p)
        .iter()
        .map(|t| first_line(t).to_owned())
        .collect()
}

/// Waits until `done` holds for the thread's projection.
async fn until(engine: &SqliteEngine, done: impl Fn(&Value) -> bool) -> Value {
    for _ in 0..500 {
        let p = projection(engine, "t1").await;
        if done(&p) {
            return p;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!(
        "the thread never reached the state: {}",
        projection(engine, "t1").await
    );
}

/// ↑ on one row steers only that row's annotation into the running turn; the rows behind it
/// stay queued and still merge with each other.
#[tokio::test(flavor = "current_thread")]
async fn steering_one_annotation_row_sends_only_its_annotation() {
    let db = TempDb::new("annotation-steer-one");
    let (engine, provider) = open(&db);
    let _thread = busy_thread(&engine).await;
    enqueue(
        &engine,
        "t1",
        vec![
            note("a1", 1, "One", "todo"),
            note("a2", 2, "Two", "todo"),
            note("a3", 3, "Three", "todo"),
        ],
    )
    .await;
    dispatch(
        &engine,
        json!({"type": "queued-message.promote-to-steer", "commandId": "c3", "threadId": "t1",
               "queuedRunId": "run:t1:4", "targetRunId": "run:t1:1"}),
    )
    .await;
    let p = projection(&engine, "t1").await;
    assert_eq!(run(&p, "run:t1:4")["status"], "cancelled");
    assert_eq!(
        first_line(&message_text(&p, "run:t1:4")),
        "1 annotation is waiting (#3)."
    );
    assert_eq!(run(&p, "run:t1:2")["status"], "queued");
    assert_eq!(run(&p, "run:t1:3")["status"], "queued");

    // The fake provider ends the hanging turn when a steer lands; the queue then goes on.
    run_to_end(&engine, "t1", "run:t1:1").await;
    let p = run_to_end(&engine, "t1", "run:t1:2").await;
    assert_eq!(
        provider
            .steer_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    let lines = first_lines(&p);
    assert!(
        lines.contains(&"assistant_message steered: 1 annotation is waiting (#3).".to_owned()),
        "{lines:?}"
    );
    assert_eq!(run(&p, "run:t1:2")["annotationIds"], json!(["a1", "a2"]));
    assert_eq!(run(&p, "run:t1:3")["status"], "cancelled");
    assert_eq!(
        p["runs"].as_array().unwrap().len(),
        4,
        "no run comes back for #3"
    );
    assert_eq!(started_prompts(&p), ["2 annotations are waiting (#1, #2)."]);
}

/// Starting one row while the thread is stopped sends only that row's annotation, though the
/// next row is an annotation run right behind it.
#[tokio::test(flavor = "current_thread")]
async fn starting_one_annotation_row_sends_only_its_annotation() {
    let db = TempDb::new("annotation-start-one");
    let (engine, _) = open(&db);
    let _thread = busy_thread(&engine).await;
    enqueue(
        &engine,
        "t1",
        vec![note("a1", 1, "One", "todo"), note("a2", 2, "Two", "todo")],
    )
    .await;
    // Stop holds the queue.
    dispatch(
        &engine,
        json!({"type": "thread.stop", "commandId": "c3", "threadId": "t1"}),
    )
    .await;
    run_to_end(&engine, "t1", "run:t1:1").await;
    let p = projection(&engine, "t1").await;
    assert_eq!(run(&p, "run:t1:2")["queueHeld"], true);
    dispatch(
        &engine,
        json!({"type": "queued-run.start", "commandId": "c4", "threadId": "t1", "runId": "run:t1:2"}),
    )
    .await;
    // Send now releases the held queue, as for a message; #2 then runs on its own.
    let p = run_to_end(&engine, "t1", "run:t1:3").await;
    assert_eq!(run(&p, "run:t1:2")["status"], "completed");
    assert_eq!(run(&p, "run:t1:2")["annotationIds"], json!(["a1"]));
    assert_eq!(run(&p, "run:t1:3")["status"], "completed");
    assert_eq!(run(&p, "run:t1:3")["annotationIds"], json!(["a2"]));
    assert_eq!(
        started_prompts(&p),
        [
            "1 annotation is waiting (#1).",
            "1 annotation is waiting (#2)."
        ]
    );
}

/// A steer the provider declines comes back first in the queue (`steerFollowUpOfRunId`) as
/// an annotation run, so its row, a bin and the stale check still apply to it.
#[tokio::test(flavor = "current_thread")]
async fn a_declined_annotation_steer_stays_an_annotation_run() {
    let db = TempDb::new("annotation-steer-declined");
    let (engine, _) = open_with(&db, FakeProvider::new("claudeAgent").without_steering());
    let mut thread = busy_thread(&engine).await;
    enqueue(
        &engine,
        "t1",
        vec![note("a1", 1, "One", "todo"), note("a2", 2, "Two", "todo")],
    )
    .await;
    // Edit #2 before ↑: the run that comes back carries the new comment.
    refresh(
        &engine,
        vec![
            note("a1", 1, "One", "todo"),
            note("a2", 2, "Two, edited", "todo"),
        ],
    )
    .await;
    dispatch(
        &engine,
        json!({"type": "queued-message.promote-to-steer", "commandId": "c3", "threadId": "t1",
               "queuedRunId": "run:t1:3", "targetRunId": "run:t1:1"}),
    )
    .await;
    let p = until(&engine, |p| {
        p["runs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["steerFollowUpOfRunId"] == "run:t1:1")
    })
    .await;
    let back = p["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["steerFollowUpOfRunId"] == "run:t1:1")
        .unwrap()
        .clone();
    assert_eq!(back["status"], "queued");
    assert_eq!(back["queuePosition"], 1, "a declined steer waits first");
    assert_eq!(back["kind"], "annotation");
    assert_eq!(back["annotationProjectId"], PROJECT);
    assert_eq!(back["annotationIds"], json!(["a2"]));
    assert_eq!(back["annotations"][0]["comment"], "Two, edited");
    let back_id = back["id"].as_str().unwrap().to_owned();

    // Bin #2: the run that came back is cancelled, as any annotation run.
    refresh(&engine, vec![note("a1", 1, "One", "todo")]).await;
    assert_eq!(
        run(&projection(&engine, "t1").await, &back_id)["status"],
        "cancelled"
    );
    interrupt_first(&engine).await;
    until_run_ends(&mut thread).await;
    let p = run_to_end(&engine, "t1", "run:t1:2").await;
    assert_eq!(started_prompts(&p), ["1 annotation is waiting (#1)."]);
}

/// A run whose annotations are all done when it starts is skipped; one with some done sends
/// only the others.
#[tokio::test(flavor = "current_thread")]
async fn stale_annotation_runs_are_skipped_whole_or_in_part() {
    let db = TempDb::new("annotation-stale");
    let (engine, _) = open(&db);
    let mut thread = busy_thread(&engine).await;
    enqueue(
        &engine,
        "t1",
        vec![note("a1", 1, "One", "todo"), note("a2", 2, "Two", "todo")],
    )
    .await;
    dispatch(&engine, queue_message("c3", "between")).await;
    enqueue(&engine, "t1", vec![note("a3", 3, "Three", "todo")]).await;
    refresh(
        &engine,
        vec![
            note("a1", 1, "One", "done"),
            note("a2", 2, "Two", "in_progress"),
            note("a3", 3, "Three", "done"),
        ],
    )
    .await;
    let p = projection(&engine, "t1").await;
    // Done is not removed: the runs stay until they start.
    assert_eq!(run(&p, "run:t1:2")["status"], "queued");
    assert_eq!(run(&p, "run:t1:2")["annotations"][0]["status"], "done");
    assert_eq!(run(&p, "run:t1:5")["status"], "queued");

    interrupt_first(&engine).await;
    for _ in 0..3 {
        until_run_ends(&mut thread).await;
    }
    let p = run_to_end(&engine, "t1", "run:t1:4").await;
    assert_eq!(
        run_statuses(&p),
        [
            ("run:t1:1".into(), "interrupted".into()),
            ("run:t1:2".into(), "completed".into()),
            ("run:t1:3".into(), "cancelled".into()),
            ("run:t1:4".into(), "completed".into()),
            ("run:t1:5".into(), "cancelled".into()),
        ]
    );
    assert_eq!(run(&p, "run:t1:2")["annotationIds"], json!(["a2"]));
    assert!(run(&p, "run:t1:5")["startedAt"].is_null());
    assert_eq!(
        started_prompts(&p),
        ["1 annotation is waiting (#2).", "between"]
    );
}

/// Removing an annotation drops its run; a new comment reaches the queued run's prompt.
#[tokio::test(flavor = "current_thread")]
async fn a_removed_annotation_cancels_its_run_and_an_edit_reaches_the_prompt() {
    let db = TempDb::new("annotation-refresh");
    let (engine, provider) = open(&db);
    let mut thread = busy_thread(&engine).await;
    enqueue(
        &engine,
        "t1",
        vec![
            note("a1", 1, "Old text", "todo"),
            note("a2", 2, "Bin me", "todo"),
        ],
    )
    .await;
    refresh(&engine, vec![note("a1", 1, "New text", "todo")]).await;
    let p = projection(&engine, "t1").await;
    assert_eq!(run(&p, "run:t1:3")["status"], "cancelled");
    assert!(run(&p, "run:t1:3")["startedAt"].is_null());
    assert_eq!(run(&p, "run:t1:2")["annotations"][0]["comment"], "New text");
    let text = message_text(&p, "run:t1:2");
    assert!(
        text.contains("- #1 (id a1): New text") && !text.contains("Old text"),
        "{text}"
    );

    interrupt_first(&engine).await;
    until_run_ends(&mut thread).await;
    let p = run_to_end(&engine, "t1", "run:t1:2").await;
    assert_eq!(run(&p, "run:t1:2")["status"], "completed");
    let prompts = crate::lock(&provider.prompts).clone();
    let sent = prompts.last().unwrap();
    assert!(
        sent.contains("- #1 (id a1): New text") && !sent.contains("Bin me"),
        "{sent}"
    );
}

/// A queued annotation run is a stored run: it survives a restart and starts afterwards.
#[tokio::test(flavor = "current_thread")]
async fn a_queued_annotation_run_survives_a_restart() {
    let db = TempDb::new("annotation-restart");
    {
        let (engine, _) = open(&db);
        let _thread = busy_thread(&engine).await;
        enqueue(&engine, "t1", vec![note("a1", 1, "Persist me", "todo")]).await;
        dispatch(
            &engine,
            json!({"type": "thread.stop", "commandId": "c3", "threadId": "t1"}),
        )
        .await;
        run_to_end(&engine, "t1", "run:t1:1").await;
        engine.shutdown().await;
    }
    let (engine, _) = open(&db);
    let p = projection(&engine, "t1").await;
    let queued = run(&p, "run:t1:2");
    assert_eq!(queued["status"], "queued");
    assert_eq!(queued["kind"], "annotation");
    assert_eq!(queued["annotationIds"], json!(["a1"]));
    assert_eq!(engine.annotation_run_projects().await.unwrap(), [PROJECT]);
    dispatch(
        &engine,
        json!({"type": "queue.resume", "commandId": "c4", "threadId": "t1"}),
    )
    .await;
    let p = run_to_end(&engine, "t1", "run:t1:2").await;
    assert_eq!(run(&p, "run:t1:2")["status"], "completed");
    assert_eq!(started_prompts(&p), ["1 annotation is waiting (#1)."]);
    engine.shutdown().await;
}

/// A refresh of one project leaves another project's annotation runs alone, and an unknown
/// thread refuses annotations.
#[tokio::test(flavor = "current_thread")]
async fn annotation_runs_stay_within_their_project_and_thread() {
    let db = TempDb::new("annotation-isolation");
    let (engine, _) = open(&db);
    let _thread = busy_thread(&engine).await;
    enqueue(&engine, "t1", vec![note("a1", 1, "Mine", "todo")]).await;
    let other = engine
        .enqueue_annotations(
            "t1".into(),
            "other-project".into(),
            vec![note("a1", 1, "Same id, other project", "todo")],
        )
        .await
        .unwrap();
    assert_eq!(
        other,
        [crate::QueuedAnnotation {
            run_id: "run:t1:3".into(),
            annotation_id: "a1".into()
        }]
    );
    // Refreshing PROJECT without a1 drops only PROJECT's run.
    refresh(&engine, vec![]).await;
    let p = projection(&engine, "t1").await;
    assert_eq!(run(&p, "run:t1:2")["status"], "cancelled");
    assert_eq!(run(&p, "run:t1:3")["status"], "queued");
    assert_eq!(run(&p, "run:t1:3")["annotationProjectId"], "other-project");

    let refused = engine
        .enqueue_annotations(
            "nope".into(),
            PROJECT.into(),
            vec![note("a9", 9, "x", "todo")],
        )
        .await;
    assert!(
        matches!(&refused, Err(EngineError::Rejected(m)) if m.contains("does not exist")),
        "{refused:?}"
    );
    // A queued annotation run's text is the annotations' to set, not an edit's.
    let edit = engine
        .dispatch(
            from_json(
                json!({"type": "queued-run.edit", "commandId": "c9", "threadId": "t1",
                             "runId": "run:t1:3", "text": "changed"}),
            )
            .unwrap(),
        )
        .await;
    assert!(matches!(edit, Err(EngineError::Rejected(_))));
}

/// The prompt names each annotation's id and has workers claim by id only: a claim without an
/// id could take an annotation another thread queued.
#[test]
fn the_prompt_names_ids_and_claims_by_id_only() {
    let text = crate::commands::annotation_prompt(&[
        note("a1", 1, "Tighten padding", "todo"),
        note("b-2", 2, "Two\nlines", "todo"),
    ]);
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines[0], "2 annotations are waiting (#1, #2).");
    assert_eq!(lines[1], "- #1 (id a1): Tighten padding");
    assert_eq!(lines[2], "- #2 (id b-2): Two");
    assert_eq!(lines[3], "  lines");
    assert!(text.contains(
        "Claim by id only: never call annotations_claim without an id, because other threads own other annotations."
    ));
    assert!(text.contains("claim those ids with annotations_claim, by id only"));
    assert!(text.contains("Keep up to 5 worker sub-agents"));
    assert!(!text.contains("list and claim unclaimed"), "{text}");
    assert!(!text.contains("never by id"), "{text}");
}

/// Deleting a thread cancels its queued annotation runs as it cancels queued messages.
#[tokio::test(flavor = "current_thread")]
async fn deleting_a_thread_cancels_its_annotation_runs() {
    let db = TempDb::new("annotation-delete");
    let (engine, _) = open(&db);
    let _thread = busy_thread(&engine).await;
    enqueue(&engine, "t1", vec![note("a1", 1, "One", "todo")]).await;
    dispatch(&engine, queue_message("c3", "a message")).await;
    assert_eq!(engine.annotation_run_projects().await.unwrap(), [PROJECT]);
    dispatch(
        &engine,
        json!({"type": "thread.delete", "commandId": "c4", "threadId": "t1"}),
    )
    .await;
    assert!(engine.annotation_run_projects().await.unwrap().is_empty());
    // The id can queue again elsewhere.
    dispatch(&engine, create("t2", "c5")).await;
    let runs = engine
        .enqueue_annotations(
            "t2".into(),
            PROJECT.into(),
            vec![note("a1", 1, "One", "todo")],
        )
        .await
        .unwrap();
    assert_eq!(runs.len(), 1);
}

/// An archived thread takes annotation runs as it takes queued messages.
#[tokio::test(flavor = "current_thread")]
async fn an_archived_thread_queues_annotations_like_messages() {
    let db = TempDb::new("annotation-archived");
    let (engine, _) = open(&db);
    let _thread = busy_thread(&engine).await;
    dispatch(
        &engine,
        json!({"type": "thread.archive", "commandId": "c3", "threadId": "t1"}),
    )
    .await;
    let message = engine
        .dispatch(from_json(queue_message("c4", "late")).unwrap())
        .await;
    let annotation = engine
        .enqueue_annotations(
            "t1".into(),
            PROJECT.into(),
            vec![note("a1", 1, "One", "todo")],
        )
        .await;
    assert_eq!(message.is_ok(), annotation.is_ok(), "{annotation:?}");
}
