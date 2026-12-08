//! Background tasks a restart stopped (`ProviderRuntimeRecoveryService.ts`'s roster pass and
//! `restartContinuationRun`'s settled case): a thread whose turn ended waiting on one is told
//! which ones stopped, so it can run them again.

use super::*;

/// Runs the fake's `background-task` turn: it completes with `bg-1` (`sleep 600`) on the
/// provider thread's roster. `awaited` marks it as work the agent waits on, as Claude's
/// `awaitBackgroundTasks` does.
async fn end_turn_with_background_task(
    db: &TempDb,
    awaited: bool,
) -> (SqliteEngine, Arc<FakeProvider>) {
    let (engine, provider) = open(db);
    dispatch(&engine, create("t1", "c1")).await;
    dispatch(&engine, message("t1", "c2", "background-task")).await;
    let p = until_projected(&engine, "t1", |p| {
        run_of(p, "run:t1:1")["status"] == "completed"
            && p["providerThreads"][0]["pendingBackgroundTasks"][0]["taskId"] == "bg-1"
    })
    .await;
    if awaited {
        let mut provider_thread = p["providerThreads"][0].clone();
        provider_thread["pendingBackgroundTasks"][0]["awaited"] = json!(true);
        engine
            .inner()
            .clone()
            .write(move |tx| {
                tx.append(
                    crate::store::Draft::new("t1", "provider-thread.updated", provider_thread)
                        .payload_instance(),
                )
                .map(|_| ())
            })
            .await
            .unwrap();
    }
    (engine, provider)
}

fn continuations(p: &Value) -> Vec<&Value> {
    p["runs"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["restartContinuationOfRunId"].is_string())
        .collect()
}

#[tokio::test(flavor = "current_thread")]
async fn a_restart_tells_a_thread_waiting_on_a_background_task_that_it_stopped() {
    let db = TempDb::new("restart-awaited-background");
    drop(end_turn_with_background_task(&db, true).await);

    let (engine, _) = open(&db);
    let p = run_to_end(&engine, "t1", "run:t1:2").await;
    assert_eq!(run_of(&p, "run:t1:1")["status"], "completed");
    assert_eq!(run_of(&p, "run:t1:2")["status"], "completed");
    assert_eq!(continuations(&p).len(), 1);
    assert_eq!(
        run_of(&p, "run:t1:2")["restartContinuationOfRunId"],
        "run:t1:1"
    );
    // The roster is gone with the process.
    assert_eq!(p["providerThreads"][0]["pendingBackgroundTasks"], json!([]));
    assert_eq!(
        p["runs"][1]["providerThreadId"],
        p["runs"][0]["providerThreadId"]
    );
    let message = p["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == "message:restart-continuation:run:t1:1")
        .expect("the continuation message");
    let text = message["text"].as_str().unwrap();
    assert!(
        text.starts_with("Note: the Conn server restarted"),
        "{text}"
    );
    assert!(text.contains("- shell: sleep 600 (id bg-1)"), "{text}");
    assert_eq!(message["createdBy"], "agent");
    assert_eq!(message["creationSource"], "server");
    assert_eq!(message["notification"]["source"]["kind"], "system");
    assert_eq!(
        message["notification"]["summary"],
        "Conn Server restarted and stopped background work"
    );
    drop(engine);

    // The next restart finds no roster: nothing more.
    let (engine, _) = open(&db);
    tokio::time::sleep(Duration::from_millis(50)).await;
    let p = projection(&engine, "t1").await;
    assert_eq!(p["runs"].as_array().unwrap().len(), 2);
}

#[tokio::test(flavor = "current_thread")]
async fn a_restart_after_a_turn_without_background_tasks_continues_nothing() {
    let db = TempDb::new("restart-no-background");
    {
        let (engine, _) = open(&db);
        dispatch(&engine, create("t1", "c1")).await;
        dispatch(&engine, message("t1", "c2", "hello")).await;
        run_to_end(&engine, "t1", "run:t1:1").await;
    }
    let (engine, _) = open(&db);
    tokio::time::sleep(Duration::from_millis(50)).await;
    let p = projection(&engine, "t1").await;
    assert_eq!(p["runs"].as_array().unwrap().len(), 1);
    assert!(continuations(&p).is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn a_background_task_that_finished_before_the_restart_continues_nothing() {
    let db = TempDb::new("restart-finished-background");
    {
        let (engine, provider) = end_turn_with_background_task(&db, true).await;
        provider.finish_background.notify_one();
        until_projected(&engine, "t1", |p| {
            p["providerThreads"][0]["pendingBackgroundTasks"] == json!([])
        })
        .await;
    }
    let (engine, _) = open(&db);
    tokio::time::sleep(Duration::from_millis(50)).await;
    let p = projection(&engine, "t1").await;
    assert_eq!(p["runs"].as_array().unwrap().len(), 1);
    assert!(continuations(&p).is_empty());
}

/// Work nobody waits on (a dev server, `awaited` unset) is cleared without a continuation.
#[tokio::test(flavor = "current_thread")]
async fn a_restart_clears_unawaited_background_work_without_a_continuation() {
    let db = TempDb::new("restart-unawaited-background");
    drop(end_turn_with_background_task(&db, false).await);
    let (engine, _) = open(&db);
    tokio::time::sleep(Duration::from_millis(50)).await;
    let p = projection(&engine, "t1").await;
    assert_eq!(p["runs"].as_array().unwrap().len(), 1);
    assert_eq!(p["providerThreads"][0]["pendingBackgroundTasks"], json!([]));
}

/// A turn the restart cut while its background task ran: the continuation names the task
/// ahead of the usual prompt (`continueRestartedRun`).
#[tokio::test(flavor = "current_thread")]
async fn a_cut_turns_continuation_names_its_stopped_background_task() {
    let db = TempDb::new("restart-cut-background");
    {
        let (engine, _) = open(&db);
        dispatch(&engine, create("t1", "c1")).await;
        let mut thread = engine
            .subscribe_thread(from_json(json!({"threadId": "t1"})).unwrap())
            .await
            .unwrap();
        next(&mut thread).await;
        dispatch(&engine, message("t1", "c2", "background-task-hang")).await;
        until_provider_turn(&mut thread).await;
        settled_statuses(&db, "provider-turn.start").await;
        until_projected(&engine, "t1", |p| {
            p["providerThreads"][0]["pendingBackgroundTasks"][0]["taskId"] == "bg-1"
        })
        .await;
    }
    let (engine, _) = open(&db);
    let p = run_to_end(&engine, "t1", "run:t1:2").await;
    assert_eq!(run_of(&p, "run:t1:1")["status"], "cancelled");
    assert_eq!(continuations(&p).len(), 1);
    let text = p["messages"][1]["text"].as_str().unwrap();
    assert!(
        text.starts_with("Note: the Conn server restarted"),
        "{text}"
    );
    assert!(text.contains("- shell: sleep 600 (id bg-1)"), "{text}");
    assert!(text.ends_with(crate::restart::CONTINUE_PROMPT), "{text}");
    assert_eq!(p["providerThreads"][0]["pendingBackgroundTasks"], json!([]));
}
