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
    background_turn(&engine, "t1", awaited).await;
    (engine, provider)
}

async fn background_turn(engine: &SqliteEngine, thread: &str, awaited: bool) {
    dispatch(engine, create(thread, &format!("{thread}:c1"))).await;
    dispatch(
        engine,
        message(thread, &format!("{thread}:c2"), "background-task"),
    )
    .await;
    let run = format!("run:{thread}:1");
    let p = until_projected(engine, thread, |p| {
        run_of(p, &run)["status"] == "completed"
            && p["providerThreads"][0]["pendingBackgroundTasks"][0]["taskId"] == "bg-1"
    })
    .await;
    if awaited {
        let mut provider_thread = p["providerThreads"][0].clone();
        provider_thread["pendingBackgroundTasks"][0]["awaited"] = json!(true);
        put_provider_thread(engine, thread, provider_thread).await;
    }
}

async fn put_provider_thread(engine: &SqliteEngine, thread: &str, provider_thread: Value) {
    let thread = thread.to_owned();
    engine
        .inner()
        .clone()
        .write(move |tx| {
            tx.append(
                crate::store::Draft::new(&thread, "provider-thread.updated", provider_thread)
                    .payload_instance(),
            )
            .map(|_| ())
        })
        .await
        .unwrap();
}

/// Sets or removes the stopped process's start mark, as an older server would have left it.
fn set_server_start(db: &TempDb, at: Option<i64>) {
    let conn = rusqlite::Connection::open(db.path()).unwrap();
    match at {
        Some(at) => conn.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES ('server_started_at_ms', ?1)",
            [at],
        ),
        None => conn.execute("DELETE FROM meta WHERE key = 'server_started_at_ms'", []),
    }
    .unwrap();
}

/// After a start, waits briefly and returns t-thread projections' run counts and rosters.
async fn after_restart(db: &TempDb, thread: &str) -> Value {
    let (engine, _) = open(db);
    tokio::time::sleep(Duration::from_millis(50)).await;
    projection(&engine, thread).await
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

/// A roster an older process left (before this process's predecessor started, or before any
/// start was recorded: the backlog of servers that never cleared rosters) is cleared without a
/// wake: its tasks died long ago.
#[tokio::test(flavor = "current_thread")]
async fn a_roster_older_than_the_stopped_process_is_cleared_without_a_wake() {
    for (name, mark) in [("later", Some(i64::MAX / 2)), ("unrecorded", None)] {
        let db = TempDb::new(&format!("restart-old-roster-{name}"));
        drop(end_turn_with_background_task(&db, true).await);
        set_server_start(&db, mark);
        let p = after_restart(&db, "t1").await;
        assert_eq!(p["runs"].as_array().unwrap().len(), 1, "{name}");
        assert_eq!(
            p["providerThreads"][0]["pendingBackgroundTasks"],
            json!([]),
            "{name}"
        );
    }
}

/// Only the roster of the latest run's provider thread decides the wake
/// (`hasOpenAwaitedWork`): awaited work left on another provider thread of the thread (here
/// one of another instance, as a provider switch leaves) is cleared and wakes nothing.
#[tokio::test(flavor = "current_thread")]
async fn another_provider_threads_roster_wakes_nothing() {
    let db = TempDb::new("restart-other-provider-thread");
    {
        let (engine, _) = open(&db);
        dispatch(&engine, create("t1", "c1")).await;
        dispatch(&engine, message("t1", "c2", "hello")).await;
        let p = run_to_end(&engine, "t1", "run:t1:1").await;
        let mut other = p["providerThreads"][0].clone();
        other["id"] = json!("provider-thread:t1:older");
        other["nativeThreadRef"]["nativeId"] = json!("older-native");
        // Another instance's provider thread, as one a provider switch left behind.
        other["providerInstanceId"] = json!("codex");
        other["pendingBackgroundTasks"] = json!([{"taskId": "bg-old", "kind": "command",
            "description": "sleep 600", "awaited": true, "providerInstanceId": "codex"}]);
        put_provider_thread(&engine, "t1", other).await;
    }
    let p = after_restart(&db, "t1").await;
    assert_eq!(p["runs"].as_array().unwrap().len(), 1);
    let threads = p["providerThreads"].as_array().unwrap();
    assert_eq!(threads.len(), 2);
    for provider_thread in threads {
        let roster = provider_thread["pendingBackgroundTasks"].as_array();
        assert!(roster.is_none_or(Vec::is_empty), "{provider_thread}");
    }
}

/// Claude's scheduled wakeup (a `/loop` timer) died with the CLI: as in T3
/// (`cancelledRosterTaskWork`, `isAwaitedWork`), it is awaited work, so the thread wakes, and
/// the note names it. It wakes as any other task does, so the start-wide cap covers it.
#[tokio::test(flavor = "current_thread")]
async fn a_scheduled_wakeup_wakes_its_thread_as_t3_does() {
    let db = TempDb::new("restart-scheduled-wakeup");
    {
        let (engine, _) = end_turn_with_background_task(&db, false).await;
        let mut provider_thread = projection(&engine, "t1").await["providerThreads"][0].clone();
        provider_thread["pendingBackgroundTasks"] = json!([{"taskId": "claude-scheduled-wakeup",
            "kind": "background_task", "description": "Scheduled wakeup"}]);
        put_provider_thread(&engine, "t1", provider_thread).await;
    }
    let (engine, _) = open(&db);
    let p = run_to_end(&engine, "t1", "run:t1:2").await;
    assert_eq!(continuations(&p).len(), 1);
    assert_eq!(
        run_of(&p, "run:t1:2")["restartContinuationOfRunId"],
        "run:t1:1"
    );
    let text = p["messages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == "message:restart-continuation:run:t1:1")
        .expect("the continuation message")["text"]
        .as_str()
        .unwrap();
    assert!(
        text.contains("- task: Scheduled wakeup (id claude-scheduled-wakeup)"),
        "{text}"
    );
    assert_eq!(p["providerThreads"][0]["pendingBackgroundTasks"], json!([]));
}

/// One start wakes at most `MAX_SETTLED_WAKES` threads; every roster is still cleared.
#[tokio::test(flavor = "current_thread")]
async fn one_start_wakes_only_a_few_threads() {
    let db = TempDb::new("restart-wake-cap");
    let threads: Vec<String> = (1..=crate::restart::MAX_SETTLED_WAKES + 2)
        .map(|n| format!("t{n}"))
        .collect();
    {
        let (engine, _) = open(&db);
        for thread in &threads {
            background_turn(&engine, thread, true).await;
        }
    }
    let (engine, _) = open(&db);
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut woken = 0;
    for thread in &threads {
        let p = projection(&engine, thread).await;
        woken += continuations(&p).len();
        assert_eq!(p["providerThreads"][0]["pendingBackgroundTasks"], json!([]));
    }
    assert_eq!(woken, crate::restart::MAX_SETTLED_WAKES);
}
