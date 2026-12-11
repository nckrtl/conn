//! Annotation runs queued by a server from before annotations became claims are cancelled,
//! never started: their saved prompts may name pins that are gone or claimed since.

use super::*;
use crate::store::Draft;

/// A thread whose first run hangs, with two queued messages behind it. The first is rewritten
/// as a legacy annotation run.
async fn queued_legacy_run(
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
    for (command, text) in [("c3", "stale annotation prompt"), ("c4", "a message")] {
        dispatch(
            engine,
            message_with(
                "t1",
                command,
                text,
                json!({"type": "queue_after_active"}),
                None,
            ),
        )
        .await;
    }
    engine
        .inner()
        .write(|tx| {
            let mut run = tx.entity("t1", "runs", "run:t1:2")?.unwrap();
            run["kind"] = json!("annotation");
            run["annotationProjectId"] = json!("p");
            run["annotationIds"] = json!(["a1"]);
            tx.append(Draft::new("t1", "run.updated", run))?;
            Ok(())
        })
        .await
        .unwrap();
    thread
}

#[tokio::test(flavor = "current_thread")]
async fn a_legacy_annotation_run_is_cancelled_when_the_queue_reaches_it() {
    let db = TempDb::new("legacy-annotation-run");
    let (engine, provider) = open(&db);
    let mut thread = queued_legacy_run(&engine).await;
    dispatch(
        &engine,
        json!({"type": "run.interrupt", "commandId": "stop-1", "threadId": "t1", "runId": "run:t1:1"}),
    )
    .await;
    until_run_ends(&mut thread).await;
    let p = run_to_end(&engine, "t1", "run:t1:3").await;
    assert_eq!(
        run_statuses(&p),
        [
            ("run:t1:1".into(), "interrupted".into()),
            ("run:t1:2".into(), "cancelled".into()),
            ("run:t1:3".into(), "completed".into()),
        ]
    );
    let prompts = crate::lock(&provider.prompts).clone();
    assert!(
        !prompts
            .iter()
            .any(|p| p.contains("stale annotation prompt")),
        "{prompts:?}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_legacy_annotation_run_is_cancelled_instead_of_steering() {
    let db = TempDb::new("legacy-annotation-steer");
    let (engine, provider) = open(&db);
    let _thread = queued_legacy_run(&engine).await;
    dispatch(
        &engine,
        json!({"type": "queued-message.promote-to-steer", "commandId": "c5", "threadId": "t1",
               "queuedRunId": "run:t1:2", "targetRunId": "run:t1:1"}),
    )
    .await;
    let p = projection(&engine, "t1").await;
    assert_eq!(item_texts(&p), ["turn_start hang"], "nothing steered");
    let status = |id: &str| {
        p["runs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == id)
            .unwrap()["status"]
            .clone()
    };
    assert_eq!(status("run:t1:2"), "cancelled");
    assert_eq!(status("run:t1:3"), "queued");
    let prompts = crate::lock(&provider.prompts).clone();
    assert!(
        !prompts
            .iter()
            .any(|p| p.contains("stale annotation prompt")),
        "{prompts:?}"
    );
}
