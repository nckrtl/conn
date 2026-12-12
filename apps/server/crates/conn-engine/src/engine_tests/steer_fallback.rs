use super::*;

use crate::commands::Effect;
use crate::engine::EffectSettlement;

async fn wait_for_requeued_run<T: serde::Serialize, E: serde::Serialize>(
    thread: &mut Subscription<T, E>,
    message_id: &str,
    previous_run_ids: &[&str],
) -> String {
    loop {
        let item = next(thread).await;
        let payload = &item["event"]["payload"];
        if item["event"]["type"] == "run.created"
            && payload["userMessageId"] == message_id
            && let Some(id) = payload["id"].as_str()
            && !previous_run_ids.contains(&id)
        {
            return id.to_owned();
        }
    }
}

fn outbox_rows(db: &TempDb, effect_type: &str) -> Vec<(i64, String, Option<String>, String)> {
    let conn = rusqlite::Connection::open(db.path()).unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT id, status, last_error, payload FROM effect_outbox
             WHERE effect_type = ?1 ORDER BY id",
        )
        .unwrap();
    stmt.query_map([effect_type], |row| {
        Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
    })
    .unwrap()
    .map(Result::unwrap)
    .collect()
}

/// Direct steer declined -> re-queued -> promoted via Send now -> declined again -> still
/// re-queued (never silently dropped by receipt deduplication) -> queue drain delivers once.
#[tokio::test(flavor = "current_thread")]
async fn direct_steer_declined_then_promoted_and_declined_again_delivers_once() {
    let db = TempDb::new("steer-direct-then-promote-declined");
    let (engine, _) = open_with(&db, FakeProvider::new("claudeAgent").without_steering());
    dispatch(&engine, create("t1", "c1")).await;
    let mut thread = engine
        .subscribe_thread(from_json(json!({"threadId": "t1"})).unwrap())
        .await
        .unwrap();
    next(&mut thread).await;
    dispatch(&engine, message("t1", "c2", "hang")).await;
    until_provider_turn(&mut thread).await;

    dispatch(
        &engine,
        message_with(
            "t1",
            "c3",
            "steer twice",
            json!({"type": "steer_active", "targetRunId": "run:t1:1"}),
            None,
        ),
    )
    .await;
    let requeued_1 = wait_for_requeued_run(&mut thread, "message:c3", &[]).await;
    assert_eq!(requeued_1, "run:t1:2");

    let p = projection(&engine, "t1").await;
    let run_1 = run_for(&p, "message:c3");
    assert_eq!(run_1["id"], requeued_1);
    assert_eq!(run_1["status"], "queued");
    assert_eq!(run_1["steerFollowUpOfRunId"], "run:t1:1");
    assert_eq!(
        local_item_texts(&p),
        ["turn_start hang", "queued_turn steer twice"]
    );

    // Send now on the replacement queued run: provider declines again, so a fresh fallback
    // attemptId must re-queue it rather than hitting the first decline's receipt.
    dispatch(
        &engine,
        json!({
            "type": "queued-message.promote-to-steer",
            "commandId": "promote-1",
            "threadId": "t1",
            "queuedRunId": requeued_1,
            "targetRunId": "run:t1:1",
        }),
    )
    .await;
    let requeued_2 = wait_for_requeued_run(&mut thread, "message:c3", &[&requeued_1]).await;
    assert_eq!(requeued_2, "run:t1:3");

    let p = projection(&engine, "t1").await;
    let runs: Vec<_> = p["runs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| {
            (
                r["id"].clone(),
                r["status"].clone(),
                r["steerFollowUpOfRunId"].clone(),
            )
        })
        .collect();
    assert_eq!(
        runs,
        [
            (json!("run:t1:1"), json!("running"), Value::Null),
            (json!("run:t1:2"), json!("cancelled"), json!("run:t1:1")),
            (json!("run:t1:3"), json!("queued"), json!("run:t1:1")),
        ]
    );
    let item = p["turnItems"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == "turn-item:message:c3")
        .unwrap();
    assert_eq!(item["runId"], requeued_2);
    assert_eq!(item["inputIntent"], "queued_turn");

    // End the active run and verify the queued follow-up drains and delivers exactly once.
    dispatch(
        &engine,
        json!({"type": "run.interrupt", "commandId": "stop", "threadId": "t1", "runId": "run:t1:1"}),
    )
    .await;
    for _ in 0..2 {
        until_run_ends(&mut thread).await;
    }
    let p = projection(&engine, "t1").await;
    let echoes: Vec<_> = item_texts(&p)
        .into_iter()
        .filter(|t| t == "assistant_message echo: steer twice")
        .collect();
    assert_eq!(echoes, ["assistant_message echo: steer twice"]);
    assert_eq!(
        p["runs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == requeued_2)
            .unwrap()["status"],
        "completed"
    );
}

/// Two consecutive Send-now promotions of a queued message both declined -> still re-queued ->
/// queue drain delivers exactly once.
#[tokio::test(flavor = "current_thread")]
async fn two_consecutive_declined_send_now_promotions_requeue_and_deliver_once() {
    let db = TempDb::new("steer-promote-twice-declined");
    let (engine, _) = open_with(&db, FakeProvider::new("claudeAgent").without_steering());
    dispatch(&engine, create("t1", "c1")).await;
    let mut thread = engine
        .subscribe_thread(from_json(json!({"threadId": "t1"})).unwrap())
        .await
        .unwrap();
    next(&mut thread).await;
    dispatch(&engine, message("t1", "c2", "hang")).await;
    until_provider_turn(&mut thread).await;

    dispatch(
        &engine,
        message_with(
            "t1",
            "c3",
            "promote twice",
            json!({"type": "queue_after_active"}),
            None,
        ),
    )
    .await;
    let original_queued = wait_for_requeued_run(&mut thread, "message:c3", &[]).await;
    assert_eq!(original_queued, "run:t1:2");

    // First Send-now promotion declines and re-queues as run:t1:3.
    dispatch(
        &engine,
        json!({
            "type": "queued-message.promote-to-steer",
            "commandId": "promote-1",
            "threadId": "t1",
            "queuedRunId": original_queued,
            "targetRunId": "run:t1:1",
        }),
    )
    .await;
    let requeued_1 = wait_for_requeued_run(&mut thread, "message:c3", &[&original_queued]).await;
    assert_eq!(requeued_1, "run:t1:3");

    // Second Send-now promotion declines and must re-queue as run:t1:4.
    dispatch(
        &engine,
        json!({
            "type": "queued-message.promote-to-steer",
            "commandId": "promote-2",
            "threadId": "t1",
            "queuedRunId": requeued_1,
            "targetRunId": "run:t1:1",
        }),
    )
    .await;
    let requeued_2 =
        wait_for_requeued_run(&mut thread, "message:c3", &[&original_queued, &requeued_1]).await;
    assert_eq!(requeued_2, "run:t1:4");

    let p = projection(&engine, "t1").await;
    let statuses: Vec<_> = p["runs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| (r["id"].clone(), r["status"].clone()))
        .collect();
    assert_eq!(
        statuses,
        [
            (json!("run:t1:1"), json!("running")),
            (json!("run:t1:2"), json!("cancelled")),
            (json!("run:t1:3"), json!("cancelled")),
            (json!("run:t1:4"), json!("queued")),
        ]
    );
    let item = p["turnItems"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == "turn-item:message:c3")
        .unwrap();
    assert_eq!(item["runId"], requeued_2);
    assert_eq!(item["inputIntent"], "queued_turn");

    // Both promotions recorded their own commandId and distinct collision-free attemptIds.
    let steer_rows = outbox_rows(&db, "provider-turn.steer");
    assert_eq!(steer_rows.len(), 2);
    let payloads: Vec<Value> = steer_rows
        .iter()
        .map(|(_, _, _, payload)| serde_json::from_str::<Value>(payload).unwrap())
        .collect();
    assert_eq!(
        [
            payloads[0]["commandId"].clone(),
            payloads[1]["commandId"].clone()
        ],
        [json!("promote-1"), json!("promote-2")]
    );
    assert!(payloads[0]["attemptId"].is_string());
    assert!(payloads[1]["attemptId"].is_string());
    assert_ne!(payloads[0]["attemptId"], payloads[1]["attemptId"]);

    dispatch(
        &engine,
        json!({"type": "run.interrupt", "commandId": "stop", "threadId": "t1", "runId": "run:t1:1"}),
    )
    .await;
    for _ in 0..2 {
        until_run_ends(&mut thread).await;
    }
    let p = projection(&engine, "t1").await;
    let echoes: Vec<_> = item_texts(&p)
        .into_iter()
        .filter(|t| t == "assistant_message echo: promote twice")
        .collect();
    assert_eq!(echoes, ["assistant_message echo: promote twice"]);
}

/// Distinct `(messageId, commandId)` pairs that would have collided under delimiter-concatenated
/// keys (`("m", "a:cmd:b")` vs `("m:cmd:a", "b")`) stay independent because fallback receipts key
/// on a generated per-attempt ULID.
#[tokio::test(flavor = "current_thread")]
async fn ambiguous_message_and_command_id_pairs_do_not_collide_on_steer_fallback() {
    let db = TempDb::new("steer-no-delimiter-collision");
    let (engine, _) = open_with(&db, FakeProvider::new("claudeAgent").without_steering());
    dispatch(&engine, create("t1", "c1")).await;
    let mut thread = engine
        .subscribe_thread(from_json(json!({"threadId": "t1"})).unwrap())
        .await
        .unwrap();
    next(&mut thread).await;
    dispatch(&engine, message("t1", "c2", "hang")).await;
    until_provider_turn(&mut thread).await;

    for (msg_id, cmd_id, text) in [("m", "a:cmd:b", "first"), ("m:cmd:a", "b", "second")] {
        let mut cmd = message_with(
            "t1",
            cmd_id,
            text,
            json!({"type": "steer_active", "targetRunId": "run:t1:1"}),
            None,
        );
        cmd["messageId"] = json!(msg_id);
        dispatch(&engine, cmd).await;
    }
    wait_for_requeued_run(&mut thread, "m:cmd:a", &[]).await;

    let p = projection(&engine, "t1").await;
    let queued: Vec<_> = p["runs"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["status"] == "queued")
        .map(|r| (r["userMessageId"].clone(), r["queuePosition"].clone()))
        .collect();
    assert_eq!(
        queued,
        [(json!("m"), json!(1)), (json!("m:cmd:a"), json!(2))]
    );
}

/// Consecutive declined steers stay in FIFO send order ahead of ordinary queued messages,
/// preserving compatibility with both persisted `steerFollowUpOfRunId` provenance and legacy
/// `command:steer-follow-up:{message}` receipts.
#[tokio::test(flavor = "current_thread")]
async fn declined_steers_keep_fifo_order_with_legacy_receipt_and_persisted_provenance() {
    let db = TempDb::new("steer-fifo-legacy-and-persisted");
    let (engine, _) = open_with(&db, FakeProvider::new("claudeAgent").without_steering());
    dispatch(&engine, create("t1", "c1")).await;
    let mut thread = engine
        .subscribe_thread(from_json(json!({"threadId": "t1"})).unwrap())
        .await
        .unwrap();
    next(&mut thread).await;
    dispatch(&engine, message("t1", "c2", "hang")).await;
    until_provider_turn(&mut thread).await;

    // Ordinary queued message lands first, before any declined steer.
    dispatch(
        &engine,
        message_with(
            "t1",
            "c3",
            "ordinary",
            json!({"type": "queue_after_active"}),
            None,
        ),
    )
    .await;

    // Seed a pre-existing declined steer as an older server build would have stored it:
    // committed under the legacy `command:steer-follow-up:{message}` receipt and WITHOUT
    // `steerFollowUpOfRunId` on the queued run JSON.
    let mut legacy = message_with(
        "t1",
        "legacy",
        "legacy steer",
        json!({"type": "queue_after_active"}),
        None,
    );
    legacy["commandId"] = json!("command:steer-follow-up:message:legacy");
    legacy["messageId"] = json!("message:legacy");
    legacy["steerFollowUpOfRunId"] = json!("run:t1:1");
    dispatch(&engine, legacy).await;
    engine
        .inner()
        .db(|store| {
            let mut tx = store.tx()?;
            let mut run = tx
                .entity("t1", "runs", "run:t1:3")?
                .expect("legacy declined steer run");
            run.as_object_mut().unwrap().remove("steerFollowUpOfRunId");
            tx.append(crate::store::Draft::new("t1", "run.updated", run).run(Some("run:t1:3")))?;
            tx.commit(None)
        })
        .await
        .unwrap();

    // Two new declined steers arrive using the new per-attempt fallback commandId and
    // persisted `steerFollowUpOfRunId`.
    for (id, text) in [("c4", "second steer"), ("c5", "third steer")] {
        dispatch(
            &engine,
            message_with(
                "t1",
                id,
                text,
                json!({"type": "steer_active", "targetRunId": "run:t1:1"}),
                None,
            ),
        )
        .await;
    }
    wait_for_requeued_run(&mut thread, "message:c5", &[]).await;

    let p = projection(&engine, "t1").await;
    let mut queued: Vec<_> = p["runs"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["status"] == "queued")
        .map(|r| {
            (
                r["queuePosition"].as_u64().unwrap(),
                r["userMessageId"].as_str().unwrap().to_owned(),
                r["steerFollowUpOfRunId"].clone(),
            )
        })
        .collect();
    queued.sort_by_key(|(pos, _, _)| *pos);
    assert_eq!(
        queued,
        [
            (1, "message:legacy".into(), Value::Null),
            (2, "message:c4".into(), json!("run:t1:1")),
            (3, "message:c5".into(), json!("run:t1:1")),
            (4, "message:c3".into(), Value::Null),
        ]
    );

    dispatch(
        &engine,
        json!({"type": "run.interrupt", "commandId": "stop", "threadId": "t1", "runId": "run:t1:1"}),
    )
    .await;
    for _ in 0..5 {
        until_run_ends(&mut thread).await;
    }
    let p = projection(&engine, "t1").await;
    let echoes: Vec<_> = item_texts(&p)
        .into_iter()
        .filter(|t| t.starts_with("assistant_message echo:"))
        .collect();
    assert_eq!(
        echoes,
        [
            "assistant_message echo: legacy steer",
            "assistant_message echo: second steer",
            "assistant_message echo: third steer",
            "assistant_message echo: ordinary",
        ]
    );
}

/// Finding 3: a legacy declined steer at a higher ordinal whose `queuePosition` is absent must
/// not be overtaken by a newer declined steer; positions normalize cleanly to `1..=N`.
#[tokio::test(flavor = "current_thread")]
async fn legacy_declined_steer_without_queue_position_preserves_fifo_order() {
    let db = TempDb::new("steer-fifo-absent-queue-position");
    let (engine, _) = open_with(&db, FakeProvider::new("claudeAgent").without_steering());
    dispatch(&engine, create("t1", "c1")).await;
    let mut thread = engine
        .subscribe_thread(from_json(json!({"threadId": "t1"})).unwrap())
        .await
        .unwrap();
    next(&mut thread).await;
    dispatch(&engine, message("t1", "c2", "hang")).await;
    until_provider_turn(&mut thread).await;

    // Advance run ordinals so the legacy queued run sits at a higher ordinal (ordinal 7).
    for i in 2..=6 {
        let cid = format!("filler-{i}");
        dispatch(
            &engine,
            message_with(
                "t1",
                &cid,
                "filler",
                json!({"type": "queue_after_active"}),
                None,
            ),
        )
        .await;
        dispatch(
            &engine,
            json!({
                "type": "queued-run.cancel",
                "commandId": format!("cancel-{i}"),
                "threadId": "t1",
                "runId": format!("run:t1:{i}"),
            }),
        )
        .await;
    }

    // Create a legacy declined steer at ordinal 7 and strip both `steerFollowUpOfRunId` and
    // `queuePosition`, plus an ordinary queued run at ordinal 8 with absent `queuePosition`.
    let mut legacy = message_with(
        "t1",
        "legacy-high",
        "legacy high ordinal",
        json!({"type": "queue_after_active"}),
        None,
    );
    legacy["commandId"] = json!("command:steer-follow-up:message:legacy-high");
    legacy["messageId"] = json!("message:legacy-high");
    legacy["steerFollowUpOfRunId"] = json!("run:t1:1");
    dispatch(&engine, legacy).await;
    dispatch(
        &engine,
        message_with(
            "t1",
            "ord-8",
            "ordinary after legacy",
            json!({"type": "queue_after_active"}),
            None,
        ),
    )
    .await;
    engine
        .inner()
        .db(|store| {
            let mut tx = store.tx()?;
            for id in ["run:t1:7", "run:t1:8"] {
                let mut run = tx.entity("t1", "runs", id)?.expect("queued run");
                let obj = run.as_object_mut().unwrap();
                obj.remove("steerFollowUpOfRunId");
                obj.remove("queuePosition");
                tx.append(crate::store::Draft::new("t1", "run.updated", run).run(Some(id)))?;
            }
            tx.commit(None)
        })
        .await
        .unwrap();

    // A new declined steer arrives: it must land at position 2 behind ordinal-7 legacy steer
    // (normalized to position 1), ahead of ordinal-8 ordinary (normalized to position 3).
    dispatch(
        &engine,
        message_with(
            "t1",
            "new-steer",
            "new declined steer",
            json!({"type": "steer_active", "targetRunId": "run:t1:1"}),
            None,
        ),
    )
    .await;
    wait_for_requeued_run(&mut thread, "message:new-steer", &[]).await;

    let p = projection(&engine, "t1").await;
    let mut queued: Vec<_> = p["runs"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["status"] == "queued")
        .map(|r| {
            (
                r["queuePosition"].as_u64(),
                r["id"].as_str().unwrap().to_owned(),
                r["userMessageId"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    queued.sort_by_key(|(pos, _, _)| pos.unwrap_or(u64::MAX));
    assert_eq!(
        queued,
        [
            (Some(1), "run:t1:7".into(), "message:legacy-high".into()),
            (Some(2), "run:t1:9".into(), "message:new-steer".into()),
            (Some(3), "run:t1:8".into(), "message:ord-8".into()),
        ]
    );

    dispatch(
        &engine,
        json!({"type": "run.interrupt", "commandId": "stop", "threadId": "t1", "runId": "run:t1:1"}),
    )
    .await;
    for _ in 0..4 {
        until_run_ends(&mut thread).await;
    }
    let p = projection(&engine, "t1").await;
    let echoes: Vec<_> = item_texts(&p)
        .into_iter()
        .filter(|t| t.starts_with("assistant_message echo:"))
        .collect();
    assert_eq!(
        echoes,
        [
            "assistant_message echo: legacy high ordinal",
            "assistant_message echo: new declined steer",
            "assistant_message echo: ordinary after legacy",
        ]
    );
}

/// Finding 4: legacy `command:steer-follow-up:{message}` classification is scoped to the exact
/// thread and `run.created` event, so an ordinary queued run sharing a message ID with an
/// other-thread or older-run legacy fallback does NOT inherit leading priority.
#[tokio::test(flavor = "current_thread")]
async fn legacy_receipt_classifier_does_not_leak_across_threads_or_reused_message_ids() {
    let db = TempDb::new("steer-legacy-receipt-scoping");
    let (engine, _) = open_with(&db, FakeProvider::new("claudeAgent").without_steering());
    dispatch(&engine, create("t1", "c1")).await;
    dispatch(&engine, create("t2", "c2")).await;
    let mut thread1 = engine
        .subscribe_thread(from_json(json!({"threadId": "t1"})).unwrap())
        .await
        .unwrap();
    next(&mut thread1).await;
    let mut thread2 = engine
        .subscribe_thread(from_json(json!({"threadId": "t2"})).unwrap())
        .await
        .unwrap();
    next(&mut thread2).await;

    dispatch(&engine, message("t1", "t1-start", "hang")).await;
    until_provider_turn(&mut thread1).await;
    dispatch(&engine, message("t2", "t2-start", "hang")).await;
    until_provider_turn(&mut thread2).await;

    // Thread t1 has a legacy declined steer committed under `command:steer-follow-up:shared-msg`.
    let mut legacy = message_with(
        "t1",
        "legacy-t1",
        "t1 legacy steer",
        json!({"type": "queue_after_active"}),
        None,
    );
    legacy["commandId"] = json!("command:steer-follow-up:shared-msg");
    legacy["messageId"] = json!("shared-msg");
    legacy["steerFollowUpOfRunId"] = json!("run:t1:1");
    dispatch(&engine, legacy).await;

    // 1. Cross-thread isolation: thread t2 queues an ORDINARY run with the exact same messageId
    // `shared-msg`. A new declined steer on t2 must jump AHEAD of it to position 1.
    let mut t2_ordinary = message_with(
        "t2",
        "t2-ord",
        "t2 ordinary shared",
        json!({"type": "queue_after_active"}),
        None,
    );
    t2_ordinary["messageId"] = json!("shared-msg");
    dispatch(&engine, t2_ordinary).await;
    dispatch(
        &engine,
        message_with(
            "t2",
            "t2-steer",
            "t2 declined steer",
            json!({"type": "steer_active", "targetRunId": "run:t2:1"}),
            None,
        ),
    )
    .await;
    wait_for_requeued_run(&mut thread2, "message:t2-steer", &[]).await;

    let p2 = projection(&engine, "t2").await;
    let mut q2: Vec<_> = p2["runs"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["status"] == "queued")
        .map(|r| {
            (
                r["queuePosition"].as_u64().unwrap(),
                r["userMessageId"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    q2.sort_by_key(|(pos, _)| *pos);
    assert_eq!(
        q2,
        [(1, "message:t2-steer".into()), (2, "shared-msg".into()),],
        "t1's legacy receipt must not leak onto t2's ordinary queued run"
    );

    // 2. Same-thread reused messageId isolation: cancel t1's legacy run `run:t1:2`, queue a NEW
    // ordinary run `run:t1:3` reusing `shared-msg`, then send a declined steer on t1. The
    // declined steer must jump AHEAD of `run:t1:3` to position 1.
    dispatch(
        &engine,
        json!({
            "type": "queued-run.cancel",
            "commandId": "cancel-t1-legacy",
            "threadId": "t1",
            "runId": "run:t1:2",
        }),
    )
    .await;
    let mut t1_ordinary = message_with(
        "t1",
        "t1-ord",
        "t1 ordinary reused",
        json!({"type": "queue_after_active"}),
        None,
    );
    t1_ordinary["messageId"] = json!("shared-msg");
    dispatch(&engine, t1_ordinary).await;
    dispatch(
        &engine,
        message_with(
            "t1",
            "t1-steer",
            "t1 declined steer",
            json!({"type": "steer_active", "targetRunId": "run:t1:1"}),
            None,
        ),
    )
    .await;
    wait_for_requeued_run(&mut thread1, "message:t1-steer", &[]).await;

    let p1 = projection(&engine, "t1").await;
    let mut q1: Vec<_> = p1["runs"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["status"] == "queued")
        .map(|r| {
            (
                r["queuePosition"].as_u64().unwrap(),
                r["id"].as_str().unwrap().to_owned(),
                r["userMessageId"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    q1.sort_by_key(|(pos, _, _)| *pos);
    assert_eq!(
        q1,
        [
            (1, "run:t1:4".into(), "message:t1-steer".into()),
            (2, "run:t1:3".into(), "shared-msg".into()),
        ],
        "an older legacy run's receipt must not grant priority to a newer ordinary run reusing the messageId"
    );
}

/// Finding 2: replaying the exact same steer-fallback attempt is idempotent AND checks the
/// committed fallback receipt before calling `steer_turn`, so even if the provider now accepts
/// steers on replay, the message is neither double-delivered nor duplicated in the queue.
#[tokio::test(flavor = "current_thread")]
async fn replaying_same_steer_fallback_attempt_skips_steer_turn_and_delivers_once() {
    let db = TempDb::new("steer-fallback-idempotent-replay");
    let (engine, provider) = open_with(&db, FakeProvider::new("claudeAgent").without_steering());
    let settled = crate::lock(&engine.inner().worker_hooks).settled.clone();
    dispatch(&engine, create("t1", "c1")).await;
    let mut thread = engine
        .subscribe_thread(from_json(json!({"threadId": "t1"})).unwrap())
        .await
        .unwrap();
    next(&mut thread).await;
    dispatch(&engine, message("t1", "c2", "hang")).await;
    until_provider_turn(&mut thread).await;

    dispatch(
        &engine,
        message_with(
            "t1",
            "c3",
            "once only",
            json!({"type": "steer_active", "targetRunId": "run:t1:1"}),
            None,
        ),
    )
    .await;
    wait_for_requeued_run(&mut thread, "message:c3", &[]).await;
    timeout(Duration::from_secs(5), async {
        loop {
            let notified = settled.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if outbox_statuses(&db, "provider-turn.steer") == ["succeeded"] {
                break;
            }
            notified.await;
        }
    })
    .await
    .expect("steer outbox row settled");

    let rows = outbox_rows(&db, "provider-turn.steer");
    assert_eq!(rows.len(), 1);
    let (_, status, last_error, payload) = &rows[0];
    assert_eq!(status, "succeeded");
    assert!(last_error.is_none());
    let effect: Effect = serde_json::from_str(payload).unwrap();
    let attempt_id = match &effect {
        Effect::Steer {
            attempt_id: Some(aid),
            command_id: Some(cid),
            ..
        } => {
            assert_eq!(cid, "c3");
            assert_eq!(aid.len(), 26, "attempt_id should be a 26-char ULID");
            aid.clone()
        }
        other => panic!("expected Effect::Steer with attempt_id and command_id, got {other:?}"),
    };

    // Confirm the fallback receipt lives in the reserved collision-free attempt namespace.
    let fallback_receipt = engine
        .inner()
        .db(move |store| store.outcome(&format!("command:steer-follow-up-attempt:{attempt_id}")))
        .await
        .unwrap();
    assert!(fallback_receipt.is_some_and(|r| r.refusal.is_none()));

    // Flip the provider so `steer_turn` WOULD NOW ACCEPT and complete `run:t1:1` with
    // `steered: once only`. Replaying the exact same effect must observe the committed fallback
    // receipt first, skip `steer_turn`, and leave the active run and single queued run intact.
    provider.set_steering(true);
    let replay = engine.inner().clone().run_effect(effect).await;
    assert!(matches!(replay, EffectSettlement::Settle(Ok(()))));

    let p = projection(&engine, "t1").await;
    assert_eq!(
        run_statuses(&p),
        [
            ("run:t1:1".into(), "running".into()),
            ("run:t1:2".into(), "queued".into()),
        ],
        "replay must neither call steer_turn nor create a duplicate queued run"
    );
    assert!(
        !item_texts(&p)
            .iter()
            .any(|t| t.contains("steered: once only")),
        "replay must not steer a message that already fell back to the queue"
    );

    // Drain the queue and confirm exact single delivery.
    dispatch(
        &engine,
        json!({"type": "run.interrupt", "commandId": "stop", "threadId": "t1", "runId": "run:t1:1"}),
    )
    .await;
    for _ in 0..2 {
        until_run_ends(&mut thread).await;
    }
    let p = projection(&engine, "t1").await;
    let deliveries: Vec<_> = item_texts(&p)
        .into_iter()
        .filter(|t| t.contains("once only") && t.starts_with("assistant_message"))
        .collect();
    assert_eq!(deliveries, ["assistant_message echo: once only"]);
}

/// Finding 1: a transient SQLite `BUSY`/`LOCKED` contention during either the steer message read
/// or the fallback re-queue commit retries with backoff until the lock clears, resulting in
/// exactly one delivery instead of dropping the accepted send.
#[tokio::test(flavor = "current_thread")]
async fn transient_sqlite_lock_during_steer_retries_and_delivers_once() {
    let db = TempDb::new("steer-transient-sqlite-lock");
    let (engine, _) = open_with(&db, FakeProvider::new("claudeAgent").without_steering());
    let settled = crate::lock(&engine.inner().worker_hooks).settled.clone();
    dispatch(&engine, create("t1", "c1")).await;
    let mut thread = engine
        .subscribe_thread(from_json(json!({"threadId": "t1"})).unwrap())
        .await
        .unwrap();
    next(&mut thread).await;
    dispatch(&engine, message("t1", "c2", "hang")).await;
    until_provider_turn(&mut thread).await;

    // Part A: transient SQLite BUSY on the steer message read retries and succeeds via the real
    // effect worker.
    let (read_busy_tx, read_busy_rx) = tokio::sync::oneshot::channel();
    {
        let mut hooks = crate::lock(&engine.inner().worker_hooks);
        hooks.steer_read_busy_faults = 2;
        hooks.steer_busy = Some(read_busy_tx);
    }
    dispatch(
        &engine,
        message_with(
            "t1",
            "c-read-busy",
            "survives read busy",
            json!({"type": "steer_active", "targetRunId": "run:t1:1"}),
            None,
        ),
    )
    .await;
    timeout(Duration::from_secs(5), read_busy_rx)
        .await
        .expect("steer read encountered transient BUSY")
        .unwrap();
    let read_requeued = wait_for_requeued_run(&mut thread, "message:c-read-busy", &[]).await;
    timeout(Duration::from_secs(5), async {
        loop {
            let notified = settled.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if outbox_statuses(&db, "provider-turn.steer") == ["succeeded"] {
                break;
            }
            notified.await;
        }
    })
    .await
    .expect("steer settled as succeeded after transient read BUSY");

    // Part B: genuine SQLite `BEGIN IMMEDIATE` write lock held by a second connection during the
    // fallback `message.dispatch` commit retries with backoff until released.
    dispatch(
        &engine,
        message_with(
            "t1",
            "c-write-busy",
            "survives write busy",
            json!({"type": "queue_after_active"}),
            None,
        ),
    )
    .await;
    let original_write_run = wait_for_requeued_run(&mut thread, "message:c-write-busy", &[]).await;
    dispatch(
        &engine,
        json!({
            "type": "queued-run.cancel",
            "commandId": "cancel-orig-write",
            "threadId": "t1",
            "runId": original_write_run,
        }),
    )
    .await;

    engine
        .inner()
        .db(|store| store.raw().busy_timeout(Duration::from_millis(1)))
        .await
        .unwrap();
    let locker = rusqlite::Connection::open(db.path()).unwrap();
    locker.execute_batch("BEGIN IMMEDIATE").unwrap();
    let (write_busy_tx, write_busy_rx) = tokio::sync::oneshot::channel();
    crate::lock(&engine.inner().worker_hooks).steer_busy = Some(write_busy_tx);

    let inner = engine.inner().clone();
    let steer_task = tokio::spawn(async move {
        inner
            .run_effect(Effect::Steer {
                thread_id: "t1".into(),
                run_id: "run:t1:1".into(),
                message_id: "message:c-write-busy".into(),
                attempt_id: Some("01ARZ3NDEKTSV4RRFFQ69G5FAV".into()),
                command_id: Some("promote-write-busy".into()),
                model_selection: None,
            })
            .await
    });
    timeout(Duration::from_secs(5), write_busy_rx)
        .await
        .expect("fallback dispatch hit genuine SQLite BUSY lock")
        .unwrap();
    locker.execute_batch("COMMIT").unwrap();
    engine
        .inner()
        .db(|store| store.raw().busy_timeout(Duration::from_secs(5)))
        .await
        .unwrap();

    let settlement = timeout(Duration::from_secs(5), steer_task)
        .await
        .expect("steer task finished after lock release")
        .unwrap();
    assert!(matches!(settlement, EffectSettlement::Settle(Ok(()))));
    let write_requeued =
        wait_for_requeued_run(&mut thread, "message:c-write-busy", &[&original_write_run]).await;
    assert_ne!(read_requeued, write_requeued);

    // Drain the queue and verify both messages are delivered exactly once.
    dispatch(
        &engine,
        json!({"type": "run.interrupt", "commandId": "stop", "threadId": "t1", "runId": "run:t1:1"}),
    )
    .await;
    for _ in 0..3 {
        until_run_ends(&mut thread).await;
    }
    let p = projection(&engine, "t1").await;
    let echoes: Vec<_> = item_texts(&p)
        .into_iter()
        .filter(|t| t.starts_with("assistant_message echo:"))
        .collect();
    assert_eq!(
        echoes,
        [
            "assistant_message echo: survives read busy",
            "assistant_message echo: survives write busy",
        ]
    );
}

/// Permanent store-read errors, missing steer messages, and permanent fallback-dispatch refusals
/// remain terminal: they propagate to `EffectSettlement::Settle(Err(..))` and settle the outbox
/// row as `failed` instead of silently succeeding.
#[tokio::test(flavor = "current_thread")]
async fn steer_store_read_and_fallback_dispatch_failures_do_not_silently_succeed() {
    // 1. Permanent store-read error propagates through the effect worker to a failed outbox row.
    let db = TempDb::new("steer-read-failure");
    let (engine, _) = open_with(&db, FakeProvider::new("claudeAgent").without_steering());
    let settled = crate::lock(&engine.inner().worker_hooks).settled.clone();
    dispatch(&engine, create("t1", "c1")).await;
    let mut thread = engine
        .subscribe_thread(from_json(json!({"threadId": "t1"})).unwrap())
        .await
        .unwrap();
    next(&mut thread).await;
    dispatch(&engine, message("t1", "c2", "hang")).await;
    until_provider_turn(&mut thread).await;

    crate::lock(&engine.inner().worker_hooks).steer_read_fault = true;
    dispatch(
        &engine,
        message_with(
            "t1",
            "c3",
            "read fault",
            json!({"type": "steer_active", "targetRunId": "run:t1:1"}),
            None,
        ),
    )
    .await;
    timeout(Duration::from_secs(5), async {
        loop {
            let notified = settled.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if outbox_statuses(&db, "provider-turn.steer") == ["failed"] {
                break;
            }
            notified.await;
        }
    })
    .await
    .expect("steer outbox row settled as failed after store read fault");

    let rows = outbox_rows(&db, "provider-turn.steer");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1, "failed");
    assert!(
        rows[0]
            .2
            .as_deref()
            .is_some_and(|e| e.contains("injected steer message read fault")),
        "expected read-fault error detail, got: {:?}",
        rows[0].2
    );

    // 2. Missing steer message settles as an error rather than succeeding silently.
    let missing = engine
        .inner()
        .clone()
        .run_effect(Effect::Steer {
            thread_id: "t1".into(),
            run_id: "run:t1:1".into(),
            message_id: "message:does-not-exist".into(),
            attempt_id: Some("01ARZ3NDEKTSV4RRFFQ69G5FAW".into()),
            command_id: Some("missing-cmd".into()),
            model_selection: None,
        })
        .await;
    assert!(
        matches!(&missing, EffectSettlement::Settle(Err(err)) if err.contains("does not exist")),
        "expected missing-message settlement error"
    );

    // 3. Permanent fallback dispatch refusal (e.g. thread deleted before fallback runs) settles
    // the outbox row as `failed` with the rejection reason.
    dispatch(
        &engine,
        json!({"type": "thread.delete", "commandId": "del-t1", "threadId": "t1"}),
    )
    .await;
    engine
        .inner()
        .db(|store| {
            let mut tx = store.tx()?;
            tx.enqueue(
                Some("steer-after-delete"),
                &[Effect::Steer {
                    thread_id: "t1".into(),
                    run_id: "run:t1:1".into(),
                    message_id: "message:c3".into(),
                    attempt_id: Some("01ARZ3NDEKTSV4RRFFQ69G5FAX".into()),
                    command_id: Some("steer-after-delete".into()),
                    model_selection: None,
                }],
            )?;
            tx.commit(None)
        })
        .await
        .unwrap();
    engine.inner().effects_wake.notify_one();

    timeout(Duration::from_secs(5), async {
        loop {
            let notified = settled.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if outbox_statuses(&db, "provider-turn.steer") == ["failed", "failed"] {
                break;
            }
            notified.await;
        }
    })
    .await
    .expect("fallback dispatch failure settled as failed");

    let rows = outbox_rows(&db, "provider-turn.steer");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1].1, "failed");
    assert!(
        rows[1]
            .2
            .as_deref()
            .is_some_and(|e| e.contains("could not queue a declined steer")),
        "expected fallback-dispatch error detail, got: {:?}",
        rows[1].2
    );
}

/// Commit-stage SQLite `BUSY` inside `shell::thread_shell` and `attention::record` stays
/// classified as `DispatchError::StoreBusy`, retries the fallback dispatch, and delivers once.
#[tokio::test(flavor = "current_thread")]
async fn commit_stage_sqlite_busy_in_shell_and_attention_retries_and_delivers_once() {
    let db = TempDb::new("steer-commit-stage-busy");
    let mut config = EngineConfig::new(db.path());
    config.projects = vec![ProjectConfig {
        title: "Project".into(),
        workspace_root: ROOT.into(),
    }];
    config.providers = vec![Arc::new(
        FakeProvider::new("claudeAgent").without_steering(),
    )];
    config.attention = true;
    let engine = SqliteEngine::open(config).unwrap();
    let settled = crate::lock(&engine.inner().worker_hooks).settled.clone();

    let thread_id = "t-commit-busy";
    dispatch(&engine, create(thread_id, "c1")).await;
    let mut thread = engine
        .subscribe_thread(from_json(json!({"threadId": thread_id})).unwrap())
        .await
        .unwrap();
    next(&mut thread).await;
    dispatch(&engine, message(thread_id, "c2", "hang")).await;
    until_provider_turn(&mut thread).await;

    // Seed two user messages whose initial queued runs are cancelled, then enqueue real
    // `Effect::Steer` rows with commit-stage BUSY faults armed so the faults fire specifically
    // during each fallback `message.dispatch`'s `tx.commit(...)` (`shell::thread_shell` and
    // `attention::record`).
    for (cmd_id, text) in [
        ("c-shell-busy", "survives shell commit busy"),
        ("c-attn-busy", "survives attention commit busy"),
    ] {
        dispatch(
            &engine,
            message_with(
                thread_id,
                cmd_id,
                text,
                json!({"type": "queue_after_active"}),
                None,
            ),
        )
        .await;
        let orig = wait_for_requeued_run(&mut thread, &format!("message:{cmd_id}"), &[]).await;
        dispatch(
            &engine,
            json!({
                "type": "queued-run.cancel",
                "commandId": format!("cancel-{cmd_id}"),
                "threadId": thread_id,
                "runId": orig,
            }),
        )
        .await;
    }

    // 1. SQLite BUSY inside `shell::thread_shell` during fallback commit.
    let (shell_busy_tx, shell_busy_rx) = tokio::sync::oneshot::channel();
    crate::lock(&engine.inner().worker_hooks).steer_busy = Some(shell_busy_tx);
    crate::shell::inject_busy_once(thread_id);
    engine
        .inner()
        .db(move |store| {
            let mut tx = store.tx()?;
            tx.enqueue(
                Some("steer-shell-busy"),
                &[Effect::Steer {
                    thread_id: thread_id.into(),
                    run_id: format!("run:{thread_id}:1"),
                    message_id: "message:c-shell-busy".into(),
                    attempt_id: Some("01ARZ3NDEKTSV4RRFFQ69G5FB1".into()),
                    command_id: Some("steer-shell-busy".into()),
                    model_selection: None,
                }],
            )?;
            tx.commit(None)
        })
        .await
        .unwrap();
    engine.inner().effects_wake.notify_one();
    timeout(Duration::from_secs(5), shell_busy_rx)
        .await
        .expect("shell::thread_shell BUSY classified as retryable StoreBusy")
        .unwrap();
    wait_for_requeued_run(
        &mut thread,
        "message:c-shell-busy",
        &["run:t-commit-busy:2"],
    )
    .await;
    timeout(Duration::from_secs(5), async {
        loop {
            let notified = settled.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if outbox_statuses(&db, "provider-turn.steer") == ["succeeded"] {
                break;
            }
            notified.await;
        }
    })
    .await
    .expect("steer settled after shell::thread_shell BUSY retry");

    // 2. SQLite BUSY inside `attention::record` during fallback commit.
    let (attn_busy_tx, attn_busy_rx) = tokio::sync::oneshot::channel();
    crate::lock(&engine.inner().worker_hooks).steer_busy = Some(attn_busy_tx);
    crate::attention::inject_busy_once(thread_id);
    engine
        .inner()
        .db(move |store| {
            let mut tx = store.tx()?;
            tx.enqueue(
                Some("steer-attn-busy"),
                &[Effect::Steer {
                    thread_id: thread_id.into(),
                    run_id: format!("run:{thread_id}:1"),
                    message_id: "message:c-attn-busy".into(),
                    attempt_id: Some("01ARZ3NDEKTSV4RRFFQ69G5FB2".into()),
                    command_id: Some("steer-attn-busy".into()),
                    model_selection: None,
                }],
            )?;
            tx.commit(None)
        })
        .await
        .unwrap();
    engine.inner().effects_wake.notify_one();
    timeout(Duration::from_secs(5), attn_busy_rx)
        .await
        .expect("attention::record BUSY classified as retryable StoreBusy")
        .unwrap();
    wait_for_requeued_run(&mut thread, "message:c-attn-busy", &["run:t-commit-busy:3"]).await;
    timeout(Duration::from_secs(5), async {
        loop {
            let notified = settled.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if outbox_statuses(&db, "provider-turn.steer") == ["succeeded", "succeeded"] {
                break;
            }
            notified.await;
        }
    })
    .await
    .expect("steer settled after attention::record BUSY retry");

    // Drain the queue and confirm each message delivers exactly once.
    dispatch(
        &engine,
        json!({
            "type": "run.interrupt",
            "commandId": "stop",
            "threadId": thread_id,
            "runId": format!("run:{thread_id}:1"),
        }),
    )
    .await;
    for _ in 0..3 {
        until_run_ends(&mut thread).await;
    }
    let p = projection(&engine, thread_id).await;
    let echoes: Vec<_> = item_texts(&p)
        .into_iter()
        .filter(|t| t.starts_with("assistant_message echo:"))
        .collect();
    assert_eq!(
        echoes,
        [
            "assistant_message echo: survives shell commit busy",
            "assistant_message echo: survives attention commit busy",
        ]
    );
}

/// Calling `shutdown()` while a steer is in retry backoff terminates it cleanly without calling
/// `steer_turn` or queuing a follow-up run.
#[tokio::test(flavor = "current_thread")]
async fn steer_backoff_stops_on_shutdown_without_calling_steer_turn() {
    let db = TempDb::new("steer-backoff-shutdown");
    let (engine, provider) = open_with(&db, FakeProvider::new("claudeAgent"));
    dispatch(&engine, create("t1", "c1")).await;
    let mut thread = engine
        .subscribe_thread(from_json(json!({"threadId": "t1"})).unwrap())
        .await
        .unwrap();
    next(&mut thread).await;
    dispatch(&engine, message("t1", "c2", "hang")).await;
    until_provider_turn(&mut thread).await;

    dispatch(
        &engine,
        message_with(
            "t1",
            "c3",
            "aborted by shutdown",
            json!({"type": "queue_after_active"}),
            None,
        ),
    )
    .await;
    let orig = wait_for_requeued_run(&mut thread, "message:c3", &[]).await;
    dispatch(
        &engine,
        json!({
            "type": "queued-run.cancel",
            "commandId": "cancel-orig",
            "threadId": "t1",
            "runId": orig,
        }),
    )
    .await;

    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    {
        let mut hooks = crate::lock(&engine.inner().worker_hooks);
        hooks.steer_read_busy_faults = 1;
        hooks.steer_backoff_entered = Some(entered_tx);
    }
    let inner = engine.inner().clone();
    let steer_task = tokio::spawn(async move {
        inner
            .run_effect(Effect::Steer {
                thread_id: "t1".into(),
                run_id: "run:t1:1".into(),
                message_id: "message:c3".into(),
                attempt_id: Some("01ARZ3NDEKTSV4RRFFQ69G5FAY".into()),
                command_id: Some("steer-shutdown".into()),
                model_selection: None,
            })
            .await
    });

    timeout(Duration::from_secs(5), entered_rx)
        .await
        .expect("steer parked inside wait_steer_retry backoff")
        .unwrap();
    engine.shutdown().await;

    let settlement = timeout(Duration::from_secs(5), steer_task)
        .await
        .expect("steer terminated promptly on shutdown")
        .unwrap();
    assert!(matches!(settlement, EffectSettlement::Settle(Err(_))));
    assert_eq!(
        provider
            .steer_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        0,
        "shutdown during backoff must prevent subsequent steer_turn calls"
    );
    let p = projection(&engine, "t1").await;
    assert_eq!(
        p["runs"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["status"] == "queued")
            .count(),
        0
    );
}

/// Losing store ownership (`take_ownership`) while a steer is in retry backoff stops it after
/// wakeup without calling `steer_turn` or queuing a follow-up run, even when the next read would
/// otherwise succeed.
#[tokio::test(flavor = "current_thread")]
async fn steer_backoff_stops_on_ownership_loss_without_calling_steer_turn() {
    let db = TempDb::new("steer-backoff-ownership-loss");
    let (engine, provider) = open_with(&db, FakeProvider::new("claudeAgent"));
    dispatch(&engine, create("t1", "c1")).await;
    let mut thread = engine
        .subscribe_thread(from_json(json!({"threadId": "t1"})).unwrap())
        .await
        .unwrap();
    next(&mut thread).await;
    dispatch(&engine, message("t1", "c2", "hang")).await;
    until_provider_turn(&mut thread).await;

    dispatch(
        &engine,
        message_with(
            "t1",
            "c3",
            "aborted by ownership loss",
            json!({"type": "queue_after_active"}),
            None,
        ),
    )
    .await;
    let orig = wait_for_requeued_run(&mut thread, "message:c3", &[]).await;
    dispatch(
        &engine,
        json!({
            "type": "queued-run.cancel",
            "commandId": "cancel-orig",
            "threadId": "t1",
            "runId": orig,
        }),
    )
    .await;

    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    {
        let mut hooks = crate::lock(&engine.inner().worker_hooks);
        // Only one busy fault: the retry read after sleep would succeed if ownership were not
        // re-checked after waking from backoff.
        hooks.steer_read_busy_faults = 1;
        hooks.steer_backoff_entered = Some(entered_tx);
    }
    let inner = engine.inner().clone();
    let steer_task = tokio::spawn(async move {
        inner
            .run_effect(Effect::Steer {
                thread_id: "t1".into(),
                run_id: "run:t1:1".into(),
                message_id: "message:c3".into(),
                attempt_id: Some("01ARZ3NDEKTSV4RRFFQ69G5FAZ".into()),
                command_id: Some("steer-owner-lost".into()),
                model_selection: None,
            })
            .await
    });

    timeout(Duration::from_secs(5), entered_rx)
        .await
        .expect("steer parked inside wait_steer_retry backoff")
        .unwrap();

    // Another engine takes ownership of the database while the old steer sleeps in backoff.
    let mut replacement = crate::store::Store::open(&db.path()).unwrap();
    let _replacement_flag = replacement.take_ownership(None).unwrap();

    let settlement = timeout(Duration::from_secs(5), steer_task)
        .await
        .expect("steer terminated after ownership loss")
        .unwrap();
    assert!(matches!(settlement, EffectSettlement::Settle(Err(_))));
    assert_eq!(
        provider
            .steer_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        0,
        "ownership loss during backoff must prevent subsequent steer_turn calls"
    );
    let p = projection(&engine, "t1").await;
    assert_eq!(
        p["runs"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["status"] == "queued")
            .count(),
        0
    );
}

/// A declined web/mobile user steer whose thread was archived fails the outbox row cleanly via
/// the transactional archive guard without creating a follow-up queued run.
#[tokio::test(flavor = "current_thread")]
async fn declined_web_steer_on_archived_thread_fails_without_creating_queued_run() {
    let db = TempDb::new("steer-fallback-archived-thread");
    let (engine, _) = open_with(&db, FakeProvider::new("claudeAgent").without_steering());
    let settled = crate::lock(&engine.inner().worker_hooks).settled.clone();
    dispatch(&engine, create("t1", "c1")).await;
    let mut thread = engine
        .subscribe_thread(from_json(json!({"threadId": "t1"})).unwrap())
        .await
        .unwrap();
    next(&mut thread).await;
    dispatch(&engine, message("t1", "c2", "hang")).await;
    until_provider_turn(&mut thread).await;

    dispatch(
        &engine,
        message_with(
            "t1",
            "c3",
            "web steer after archive",
            json!({"type": "queue_after_active"}),
            None,
        ),
    )
    .await;
    let orig = wait_for_requeued_run(&mut thread, "message:c3", &[]).await;
    dispatch(
        &engine,
        json!({
            "type": "queued-run.cancel",
            "commandId": "cancel-orig",
            "threadId": "t1",
            "runId": orig,
        }),
    )
    .await;
    dispatch(
        &engine,
        json!({"type": "thread.archive", "commandId": "arch-t1", "threadId": "t1"}),
    )
    .await;

    engine
        .inner()
        .db(|store| {
            let mut tx = store.tx()?;
            tx.enqueue(
                Some("steer-after-archive"),
                &[Effect::Steer {
                    thread_id: "t1".into(),
                    run_id: "run:t1:1".into(),
                    message_id: "message:c3".into(),
                    attempt_id: Some("01ARZ3NDEKTSV4RRFFQ69G5FB0".into()),
                    command_id: Some("steer-after-archive".into()),
                    model_selection: None,
                }],
            )?;
            tx.commit(None)
        })
        .await
        .unwrap();
    engine.inner().effects_wake.notify_one();

    timeout(Duration::from_secs(5), async {
        loop {
            let notified = settled.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if outbox_statuses(&db, "provider-turn.steer") == ["failed"] {
                break;
            }
            notified.await;
        }
    })
    .await
    .expect("declined web steer on archived thread settled as failed");

    let rows = outbox_rows(&db, "provider-turn.steer");
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].1, "failed");
    assert!(
        rows[0].2.as_deref().is_some_and(|e| e.contains("archived")),
        "expected archived-thread refusal detail, got: {:?}",
        rows[0].2
    );
    let p = projection(&engine, "t1").await;
    assert_eq!(
        p["runs"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["status"] == "queued")
            .count(),
        0,
        "declined web steer on archived thread must not create a queued run"
    );
}

/// Calling `begin_shutdown()` wakes a steer parked inside `wait_steer_retry` immediately so
/// graceful drain is never stalled on a long backoff sleep.
#[tokio::test(flavor = "current_thread")]
async fn begin_shutdown_wakes_sleeping_steer_backoff_immediately() {
    let db = TempDb::new("steer-begin-shutdown-wake");
    let (engine, provider) = open_with(&db, FakeProvider::new("claudeAgent"));
    dispatch(&engine, create("t1", "c1")).await;
    let mut thread = engine
        .subscribe_thread(from_json(json!({"threadId": "t1"})).unwrap())
        .await
        .unwrap();
    next(&mut thread).await;
    dispatch(&engine, message("t1", "c2", "hang")).await;
    until_provider_turn(&mut thread).await;

    dispatch(
        &engine,
        message_with(
            "t1",
            "c3",
            "woken by begin_shutdown",
            json!({"type": "queue_after_active"}),
            None,
        ),
    )
    .await;
    let orig = wait_for_requeued_run(&mut thread, "message:c3", &[]).await;
    dispatch(
        &engine,
        json!({
            "type": "queued-run.cancel",
            "commandId": "cancel-orig",
            "threadId": "t1",
            "runId": orig,
        }),
    )
    .await;

    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
    {
        let mut hooks = crate::lock(&engine.inner().worker_hooks);
        hooks.steer_read_busy_faults = 1;
        hooks.steer_backoff_entered = Some(entered_tx);
    }
    let inner = engine.inner().clone();
    let steer_task = tokio::spawn(async move {
        inner
            .run_effect(Effect::Steer {
                thread_id: "t1".into(),
                run_id: "run:t1:1".into(),
                message_id: "message:c3".into(),
                attempt_id: Some("01ARZ3NDEKTSV4RRFFQ69G5FB3".into()),
                command_id: Some("steer-begin-shutdown".into()),
                model_selection: None,
            })
            .await
    });

    timeout(Duration::from_secs(5), entered_rx)
        .await
        .expect("steer parked inside wait_steer_retry backoff")
        .unwrap();
    let started = std::time::Instant::now();
    engine.begin_shutdown();

    // Must wake immediately via `shutdown_wake` rather than waiting out the 100ms+ backoff.
    let settlement = timeout(Duration::from_millis(50), steer_task)
        .await
        .expect("begin_shutdown woke sleeping steer retry immediately")
        .unwrap();
    assert!(
        started.elapsed() < Duration::from_millis(50),
        "expected immediate wake, took {:?}",
        started.elapsed()
    );
    assert!(matches!(settlement, EffectSettlement::Settle(Err(_))));
    assert_eq!(
        provider
            .steer_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );
}

/// Drop during `app_context` (right before the final provider boundary) and a permanent
/// ownership-read error both fail closed without calling `live.session.steer_turn`.
#[tokio::test(flavor = "current_thread")]
async fn steer_provider_boundary_and_fail_closed_ownership_block_stale_delivery() {
    // 1. Engine Drop after `app_context` resolves prevents invoking `steer_turn`.
    let db = TempDb::new("steer-drop-at-provider-boundary");
    let (engine, provider) = open_with(&db, FakeProvider::new("claudeAgent"));
    dispatch(&engine, create("t1", "c1")).await;
    let mut thread = engine
        .subscribe_thread(from_json(json!({"threadId": "t1"})).unwrap())
        .await
        .unwrap();
    next(&mut thread).await;
    dispatch(&engine, message("t1", "c2", "hang")).await;
    until_provider_turn(&mut thread).await;

    dispatch(
        &engine,
        message_with(
            "t1",
            "c3",
            "dropped before steer_turn",
            json!({"type": "queue_after_active"}),
            None,
        ),
    )
    .await;
    let orig = wait_for_requeued_run(&mut thread, "message:c3", &[]).await;
    dispatch(
        &engine,
        json!({
            "type": "queued-run.cancel",
            "commandId": "cancel-orig",
            "threadId": "t1",
            "runId": orig,
        }),
    )
    .await;

    let (paused_tx, paused_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    crate::lock(&engine.inner().worker_hooks).steer_before_turn_pause =
        Some((paused_tx, release_rx));
    let inner = engine.inner().clone();
    let steer_task = tokio::spawn(async move {
        inner
            .run_effect(Effect::Steer {
                thread_id: "t1".into(),
                run_id: "run:t1:1".into(),
                message_id: "message:c3".into(),
                attempt_id: Some("01ARZ3NDEKTSV4RRFFQ69G5FB4".into()),
                command_id: Some("steer-drop-boundary".into()),
                model_selection: None,
            })
            .await
    });

    timeout(Duration::from_secs(5), paused_rx)
        .await
        .expect("steer paused right after app_context, before steer_turn gate")
        .unwrap();
    drop(engine);
    release_tx.send(()).unwrap();

    let settlement = timeout(Duration::from_secs(5), steer_task)
        .await
        .expect("steer completed after drop")
        .unwrap();
    assert!(matches!(settlement, EffectSettlement::Settle(Err(_))));
    assert_eq!(
        provider
            .steer_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        0,
        "engine Drop after app_context must prevent calling steer_turn"
    );

    // 2. Permanent ownership-check read failure fails closed (no `steer_turn` call).
    let db2 = TempDb::new("steer-owns-fail-closed");
    let (engine2, provider2) = open_with(&db2, FakeProvider::new("claudeAgent"));
    dispatch(&engine2, create("t1", "c1")).await;
    let mut thread2 = engine2
        .subscribe_thread(from_json(json!({"threadId": "t1"})).unwrap())
        .await
        .unwrap();
    next(&mut thread2).await;
    dispatch(&engine2, message("t1", "c2", "hang")).await;
    until_provider_turn(&mut thread2).await;
    dispatch(
        &engine2,
        message_with(
            "t1",
            "c3",
            "owns fault",
            json!({"type": "queue_after_active"}),
            None,
        ),
    )
    .await;
    let orig2 = wait_for_requeued_run(&mut thread2, "message:c3", &[]).await;
    dispatch(
        &engine2,
        json!({
            "type": "queued-run.cancel",
            "commandId": "cancel-orig2",
            "threadId": "t1",
            "runId": orig2,
        }),
    )
    .await;

    crate::lock(&engine2.inner().worker_hooks).steer_owns_fault = true;
    let settlement2 = engine2
        .inner()
        .clone()
        .run_effect(Effect::Steer {
            thread_id: "t1".into(),
            run_id: "run:t1:1".into(),
            message_id: "message:c3".into(),
            attempt_id: Some("01ARZ3NDEKTSV4RRFFQ69G5FB5".into()),
            command_id: Some("steer-owns-fault".into()),
            model_selection: None,
        })
        .await;
    assert!(matches!(settlement2, EffectSettlement::Settle(Err(_))));
    assert_eq!(
        provider2
            .steer_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        0,
        "permanent ownership read fault must fail closed before steer_turn"
    );
}

/// If `shutdown()` enters while the fallback `message.dispatch` is awaiting commit,
/// `SteerFallbackCommitGate` refuses the commit atomically so no queued follow-up run is written.
#[tokio::test(flavor = "current_thread")]
async fn shutdown_during_fallback_commit_is_refused_atomically_by_commit_gate() {
    let db = TempDb::new("steer-fallback-commit-gate-shutdown");
    let (engine, _) = open_with(&db, FakeProvider::new("claudeAgent").without_steering());
    dispatch(&engine, create("t1", "c1")).await;
    let mut thread = engine
        .subscribe_thread(from_json(json!({"threadId": "t1"})).unwrap())
        .await
        .unwrap();
    next(&mut thread).await;
    dispatch(&engine, message("t1", "c2", "hang")).await;
    until_provider_turn(&mut thread).await;

    dispatch(
        &engine,
        message_with(
            "t1",
            "c3",
            "shutdown during commit",
            json!({"type": "queue_after_active"}),
            None,
        ),
    )
    .await;
    let orig = wait_for_requeued_run(&mut thread, "message:c3", &[]).await;
    dispatch(
        &engine,
        json!({
            "type": "queued-run.cancel",
            "commandId": "cancel-orig",
            "threadId": "t1",
            "runId": orig,
        }),
    )
    .await;

    let attempt_id = "01ARZ3NDEKTSV4RRFFQ69G5FB6";
    let fallback_cid = format!("command:steer-follow-up-attempt:{attempt_id}");
    let (paused_tx, paused_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    *crate::lock(&engine.inner().commit_pause) = Some(crate::engine::CommitPause {
        command_id: fallback_cid,
        paused: paused_tx,
        release: release_rx,
    });

    let inner = engine.inner().clone();
    let steer_task = tokio::spawn(async move {
        inner
            .run_effect(Effect::Steer {
                thread_id: "t1".into(),
                run_id: "run:t1:1".into(),
                message_id: "message:c3".into(),
                attempt_id: Some(attempt_id.into()),
                command_id: Some("steer-commit-gate".into()),
                model_selection: None,
            })
            .await
    });

    tokio::task::spawn_blocking(move || paused_rx.recv_timeout(Duration::from_secs(5)))
        .await
        .unwrap()
        .expect("fallback dispatch paused right before commit_gate");

    engine.shutdown().await;
    release_tx.send(()).unwrap();

    let settlement = timeout(Duration::from_secs(5), steer_task)
        .await
        .expect("fallback steer completed after commit gate refusal")
        .unwrap();
    assert!(
        matches!(&settlement, EffectSettlement::Settle(Err(e)) if e.contains("access was revoked")),
        "expected commit-gate refusal, got something else"
    );
    let p = projection(&engine, "t1").await;
    assert_eq!(
        p["runs"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["status"] == "queued")
            .count(),
        0,
        "shutdown racing fallback commit must not persist a queued follow-up run"
    );
}

/// Regression test for Race 1: if `Drop` runs after the blocking `store.owns_store()` read
/// returns `Ok(true)` and before `verify_steer_delivery_open` resumes, rechecking
/// `engine_dropped` on the `SteerOwnership::Owned` path blocks calling `live.session.steer_turn`.
#[tokio::test(flavor = "current_thread")]
async fn drop_after_lease_read_before_steer_resumes_blocks_steer_turn() {
    let db = TempDb::new("steer-drop-after-lease-read");
    let (engine, provider) = open_with(&db, FakeProvider::new("claudeAgent"));
    dispatch(&engine, create("t1", "c1")).await;
    let mut thread = engine
        .subscribe_thread(from_json(json!({"threadId": "t1"})).unwrap())
        .await
        .unwrap();
    next(&mut thread).await;
    dispatch(&engine, message("t1", "c2", "hang")).await;
    until_provider_turn(&mut thread).await;

    dispatch(
        &engine,
        message_with(
            "t1",
            "c3",
            "dropped right after lease read",
            json!({"type": "queue_after_active"}),
            None,
        ),
    )
    .await;
    let orig = wait_for_requeued_run(&mut thread, "message:c3", &[]).await;
    dispatch(
        &engine,
        json!({
            "type": "queued-run.cancel",
            "commandId": "cancel-orig",
            "threadId": "t1",
            "runId": orig,
        }),
    )
    .await;

    let (paused_tx, paused_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    crate::lock(&engine.inner().worker_hooks).steer_after_owns_read_pause =
        Some((paused_tx, release_rx));

    let inner = engine.inner().clone();
    let steer_task = tokio::spawn(async move {
        inner
            .run_effect(Effect::Steer {
                thread_id: "t1".into(),
                run_id: "run:t1:1".into(),
                message_id: "message:c3".into(),
                attempt_id: Some("01ARZ3NDEKTSV4RRFFQ69G5FB7".into()),
                command_id: Some("steer-drop-after-owns".into()),
                model_selection: None,
            })
            .await
    });

    timeout(Duration::from_secs(5), paused_rx)
        .await
        .expect("steer paused immediately after blocking owns_store() returned Ok(true)")
        .unwrap();
    drop(engine);
    release_tx.send(()).unwrap();

    let settlement = timeout(Duration::from_secs(5), steer_task)
        .await
        .expect("steer completed after drop")
        .unwrap();
    assert!(
        matches!(&settlement, EffectSettlement::Settle(Err(e)) if e.contains("engine dropped")),
        "expected engine-dropped refusal after lease read"
    );
    assert_eq!(
        provider
            .steer_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        0,
        "Drop after blocking lease read must not invoke live.session.steer_turn"
    );
}

/// Regression test: if `Drop` finishes after `verify_steer_delivery_open()` returns `Ok(())`
/// while the steer task is blocked acquiring `live.state`, `admit_and_start_steer_turn`
/// atomically rejects admission after `live.state` is released and never calls `steer_turn`.
#[tokio::test(flavor = "current_thread")]
async fn drop_while_blocked_on_live_state_after_owned_recheck_blocks_steer_turn() {
    let db = TempDb::new("steer-drop-while-blocked-on-live-state");
    let (engine, provider) = open_with(&db, FakeProvider::new("claudeAgent"));
    dispatch(&engine, create("t1", "c1")).await;
    let mut thread = engine
        .subscribe_thread(from_json(json!({"threadId": "t1"})).unwrap())
        .await
        .unwrap();
    next(&mut thread).await;
    dispatch(&engine, message("t1", "c2", "hang")).await;
    until_provider_turn(&mut thread).await;

    dispatch(
        &engine,
        message_with(
            "t1",
            "c3",
            "dropped while blocked on live.state",
            json!({"type": "queue_after_active"}),
            None,
        ),
    )
    .await;
    let orig = wait_for_requeued_run(&mut thread, "message:c3", &[]).await;
    dispatch(
        &engine,
        json!({
            "type": "queued-run.cancel",
            "commandId": "cancel-orig",
            "threadId": "t1",
            "runId": orig,
        }),
    )
    .await;

    let live = engine
        .inner()
        .live_thread("t1")
        .expect("active thread has live session");
    let (paused_tx, paused_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();
    let (entering_tx, entering_rx) = tokio::sync::oneshot::channel();
    {
        let mut hooks = crate::lock(&engine.inner().worker_hooks);
        hooks.steer_before_live_state_pause = Some((paused_tx, release_rx));
        hooks.steer_entering_live_state = Some(entering_tx);
    }

    let inner = engine.inner().clone();
    let steer_task = tokio::spawn(async move {
        inner
            .run_effect(Effect::Steer {
                thread_id: "t1".into(),
                run_id: "run:t1:1".into(),
                message_id: "message:c3".into(),
                attempt_id: Some("01ARZ3NDEKTSV4RRFFQ69G5FBA".into()),
                command_id: Some("steer-drop-on-live-state".into()),
                model_selection: None,
            })
            .await
    });

    timeout(Duration::from_secs(5), paused_rx)
        .await
        .expect("steer passed Owned recheck and paused right before live.state")
        .unwrap();

    // Hold `live.state` on a helper OS thread across `release_tx` -> `entering_rx` ->
    // `drop(engine)` so the steer task on the Tokio thread blocks on `live.state` while `Drop`
    // runs to completion without deadlocking.
    let drop_thread = std::thread::spawn(move || {
        let state_guard = live.hold_state_for_test();
        release_tx.send(()).unwrap();
        entering_rx
            .blocking_recv()
            .expect("steer entered live.state lock acquisition");
        drop(engine);
        drop(state_guard);
    });

    let settlement = timeout(Duration::from_secs(5), steer_task)
        .await
        .expect("steer completed after live.state released")
        .unwrap();
    tokio::task::spawn_blocking(move || drop_thread.join().unwrap())
        .await
        .unwrap();
    assert!(
        matches!(&settlement, EffectSettlement::Settle(Err(e)) if e.contains("engine dropped")),
        "expected engine-dropped refusal after live.state contention"
    );
    assert_eq!(
        provider
            .steer_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        0,
        "Drop while blocked on live.state must not invoke live.session.steer_turn"
    );
}

/// Regression test: the very first poll of `shutdown()` synchronously closes the steer commit
/// gate before any `.await` so new fallbacks are immediately refused, while an already-admitted
/// in-flight fallback commit finishes cleanly before `shutdown().await` completes.
#[tokio::test(flavor = "current_thread")]
async fn shutdown_first_poll_refuses_new_fallback_while_draining_in_flight_commit() {
    use crate::guard::{CommitDecision, CommitGate};
    use std::task::{Context, Poll, Waker};

    let db = TempDb::new("steer-commit-gate-first-poll-shutdown");
    let (engine, _) = open_with(&db, FakeProvider::new("claudeAgent").without_steering());
    dispatch(&engine, create("t1", "c1")).await;
    let mut thread = engine
        .subscribe_thread(from_json(json!({"threadId": "t1"})).unwrap())
        .await
        .unwrap();
    next(&mut thread).await;
    dispatch(&engine, message("t1", "c2", "hang")).await;
    until_provider_turn(&mut thread).await;

    dispatch(
        &engine,
        message_with(
            "t1",
            "c3",
            "in-flight during shutdown",
            json!({"type": "queue_after_active"}),
            None,
        ),
    )
    .await;
    let orig = wait_for_requeued_run(&mut thread, "message:c3", &[]).await;
    dispatch(
        &engine,
        json!({
            "type": "queued-run.cancel",
            "commandId": "cancel-orig",
            "threadId": "t1",
            "runId": orig,
        }),
    )
    .await;

    let (paused_tx, paused_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    *crate::lock(&engine.inner().steer_commit_gate.in_commit_pause) = Some((paused_tx, release_rx));

    let inner = engine.inner().clone();
    let steer_task = tokio::spawn(async move {
        inner
            .run_effect(Effect::Steer {
                thread_id: "t1".into(),
                run_id: "run:t1:1".into(),
                message_id: "message:c3".into(),
                attempt_id: Some("01ARZ3NDEKTSV4RRFFQ69G5FB8".into()),
                command_id: Some("steer-serialize-shutdown".into()),
                model_selection: None,
            })
            .await
    });

    tokio::task::spawn_blocking(move || paused_rx.recv_timeout(Duration::from_secs(5)))
        .await
        .unwrap()
        .expect("already-admitted fallback commit paused inside commit_if_open");

    // Poll `shutdown()` exactly once synchronously on the sole `current_thread` runtime thread.
    // It must publish closure immediately (without queueing a blocking job) and return `Pending`
    // while waiting asynchronously for the already-admitted commit.
    let mut shutdown_fut = engine.shutdown();
    let mut cx = Context::from_waker(Waker::noop());
    assert!(
        matches!(shutdown_fut.as_mut().poll(&mut cx), Poll::Pending),
        "shutdown() must stay pending asynchronously until the already-admitted commit finishes"
    );
    assert!(
        engine
            .inner()
            .shutdown_entered
            .load(std::sync::atomic::Ordering::SeqCst),
        "first poll of shutdown() must publish shutdown_entered synchronously"
    );

    // Any new fallback reaching `commit_if_open` immediately after the first poll of `shutdown()`
    // must be refused synchronously.
    let mut new_fallback_ran = false;
    assert_eq!(
        engine
            .inner()
            .steer_commit_gate
            .commit_if_open(&mut || new_fallback_ran = true),
        CommitDecision::Refused,
        "new fallback reaching commit_if_open right after first shutdown poll must be refused"
    );
    assert!(!new_fallback_ran);
    assert!(
        !engine.inner().steer_commit_gate.wait_until_open().await,
        "wait_until_open must immediately report closed after first shutdown poll"
    );

    // Release the already-admitted commit; it finishes cleanly and unblocks `shutdown().await`.
    release_tx.send(()).unwrap();
    timeout(Duration::from_secs(5), shutdown_fut)
        .await
        .expect("shutdown() completed once in-flight commit finished");
    let settlement = timeout(Duration::from_secs(5), steer_task)
        .await
        .expect("in-flight steer finished")
        .unwrap();
    assert!(matches!(settlement, EffectSettlement::Settle(Ok(()))));

    let p = projection(&engine, "t1").await;
    assert_eq!(
        p["runs"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["status"] == "queued")
            .count(),
        1,
        "already-admitted fallback commit must persist cleanly before shutdown() completes"
    );
}

/// Regression test: dropping `SqliteEngine` on a `current_thread` Tokio runtime while a fallback
/// commit is in flight does not stall the runtime thread, immediately closes admission, and
/// prevents the paused fallback from committing after `Drop`.
#[tokio::test(flavor = "current_thread")]
async fn drop_on_current_thread_runtime_does_not_stall_and_prevents_post_drop_commit() {
    use crate::guard::{CommitDecision, CommitGate};

    let db = TempDb::new("steer-commit-gate-current-thread-drop");
    let (engine, _) = open_with(&db, FakeProvider::new("claudeAgent").without_steering());
    dispatch(&engine, create("t1", "c1")).await;
    let mut thread = engine
        .subscribe_thread(from_json(json!({"threadId": "t1"})).unwrap())
        .await
        .unwrap();
    next(&mut thread).await;
    dispatch(&engine, message("t1", "c2", "hang")).await;
    until_provider_turn(&mut thread).await;

    dispatch(
        &engine,
        message_with(
            "t1",
            "c3",
            "in-flight during current_thread drop",
            json!({"type": "queue_after_active"}),
            None,
        ),
    )
    .await;
    let orig = wait_for_requeued_run(&mut thread, "message:c3", &[]).await;
    dispatch(
        &engine,
        json!({
            "type": "queued-run.cancel",
            "commandId": "cancel-orig",
            "threadId": "t1",
            "runId": orig,
        }),
    )
    .await;

    let (paused_tx, paused_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    *crate::lock(&engine.inner().steer_commit_gate.in_commit_pause) = Some((paused_tx, release_rx));

    let inner = engine.inner().clone();
    let gate = Arc::clone(&inner.steer_commit_gate);
    let dropped_flag = Arc::clone(&inner.engine_dropped);
    let steer_task = tokio::spawn(async move {
        inner
            .run_effect(Effect::Steer {
                thread_id: "t1".into(),
                run_id: "run:t1:1".into(),
                message_id: "message:c3".into(),
                attempt_id: Some("01ARZ3NDEKTSV4RRFFQ69G5FB9".into()),
                command_id: Some("steer-current-thread-drop".into()),
                model_selection: None,
            })
            .await
    });

    tokio::task::spawn_blocking(move || paused_rx.recv_timeout(Duration::from_secs(5)))
        .await
        .unwrap()
        .expect("fallback commit paused inside commit_if_open before SQLite commit");

    // Drop `engine` directly on the sole `current_thread` Tokio thread BEFORE releasing
    // `release_tx`. If `Drop` blocked on the in-flight commit, this line would deadlock.
    drop(engine);
    assert!(
        dropped_flag.load(std::sync::atomic::Ordering::SeqCst),
        "Drop must publish engine_dropped synchronously without blocking"
    );
    let mut ran_after_drop = false;
    assert_eq!(
        gate.commit_if_open(&mut || ran_after_drop = true),
        CommitDecision::Refused,
        "new fallback commit after Drop must be refused"
    );
    assert!(!ran_after_drop);

    release_tx.send(()).unwrap();
    let settlement = timeout(Duration::from_secs(5), steer_task)
        .await
        .expect("paused steer settled after Drop")
        .unwrap();
    assert!(
        matches!(&settlement, EffectSettlement::Settle(Err(e)) if e.contains("access was revoked")),
        "expected commit-gate refusal after Drop"
    );

    let store = crate::store::Store::open(&db.path()).unwrap();
    let p = store.thread_projection("t1").unwrap().unwrap();
    assert_eq!(
        p["runs"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["status"] == "queued")
            .count(),
        0,
        "fallback paused across Drop must not persist a queued follow-up run"
    );
}

/// Drop must join a commit that already passed the last ownership check: interrupting an idle
/// SQLite connection cannot prevent its next COMMIT. The worker needs no Tokio progress to exit.
#[tokio::test(flavor = "current_thread")]
async fn drop_waits_for_steer_fallback_after_final_ownership_check() {
    use crate::guard::{CommitDecision, CommitGate};

    let db = TempDb::new("steer-commit-gate-final-ownership-drop");
    let (engine, _) = open_with(&db, FakeProvider::new("claudeAgent").without_steering());
    dispatch(&engine, create("t1", "c1")).await;
    let mut thread = engine
        .subscribe_thread(from_json(json!({"threadId": "t1"})).unwrap())
        .await
        .unwrap();
    next(&mut thread).await;
    dispatch(&engine, message("t1", "c2", "hang")).await;
    until_provider_turn(&mut thread).await;

    dispatch(
        &engine,
        message_with(
            "t1",
            "c3",
            "in-flight during current_thread drop",
            json!({"type": "queue_after_active"}),
            None,
        ),
    )
    .await;
    let orig = wait_for_requeued_run(&mut thread, "message:c3", &[]).await;
    dispatch(
        &engine,
        json!({
            "type": "queued-run.cancel",
            "commandId": "cancel-orig",
            "threadId": "t1",
            "runId": orig,
        }),
    )
    .await;

    let attempt_id = "01ARZ3NDEKTSV4RRFFQ69G5FBA";
    let fallback_cid = format!("command:steer-follow-up-attempt:{attempt_id}");
    let (paused_tx, paused_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    engine
        .inner()
        .db(move |store| {
            store.before_sqlite_commit = Some(crate::engine::CommitPause {
                command_id: fallback_cid,
                paused: paused_tx,
                release: release_rx,
            });
        })
        .await;

    let inner = engine.inner().clone();
    let gate = Arc::clone(&inner.steer_commit_gate);
    let steer_task = tokio::spawn(async move {
        inner
            .run_effect(Effect::Steer {
                thread_id: "t1".into(),
                run_id: "run:t1:1".into(),
                message_id: "message:c3".into(),
                attempt_id: Some(attempt_id.into()),
                command_id: Some("steer-final-ownership-drop".into()),
                model_selection: None,
            })
            .await
    });
    tokio::task::spawn_blocking(move || paused_rx.recv_timeout(Duration::from_secs(5)))
        .await
        .unwrap()
        .expect("fallback passed its final ownership check before SQLite COMMIT");

    let (closing_tx, closing_rx) = std::sync::mpsc::channel();
    let (closed_tx, closed_rx) = std::sync::mpsc::channel();
    let closing_gate = Arc::clone(&gate);
    let drop_thread = std::thread::spawn(move || {
        closing_tx.send(()).unwrap();
        closing_gate.close_for_drop();
        closed_tx.send(()).unwrap();
    });
    closing_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    // This timeout only detects an early return; all worker progress uses explicit barriers.
    let returned_early = closed_rx.recv_timeout(Duration::from_millis(100));
    // Always release and join before asserting, so a failed regression cannot hang the runtime.
    release_tx.send(()).unwrap();
    drop_thread.join().unwrap();
    assert!(
        matches!(
            returned_early,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ),
        "close_for_drop returned while the fallback could still execute SQLite COMMIT"
    );
    closed_rx.recv_timeout(Duration::from_secs(5)).unwrap();

    // close_for_drop has returned while the sole Tokio executor has made no progress. The
    // admitted fallback must already have committed or rolled back, with no later changes.
    let store = crate::store::Store::open(&db.path()).unwrap();
    let before = store.thread_projection("t1").unwrap().unwrap();
    let queued = before["runs"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["status"] == "queued")
        .count();
    let mut ran = false;
    assert_eq!(
        gate.commit_if_open(&mut || ran = true),
        CommitDecision::Refused
    );
    assert!(!ran);
    drop(engine);
    let settlement = timeout(Duration::from_secs(5), steer_task)
        .await
        .unwrap()
        .unwrap();
    match settlement {
        EffectSettlement::Settle(Ok(())) => assert_eq!(queued, 1),
        EffectSettlement::Settle(Err(error)) => {
            assert!(
                error.contains("interrupt"),
                "unexpected fallback error: {error}"
            );
            assert_eq!(queued, 0, "an interrupted commit must roll back");
        }
        _ => panic!("fallback did not settle"),
    }
    assert_eq!(
        store.thread_projection("t1").unwrap().unwrap(),
        before,
        "the fallback cannot change the projection after close_for_drop returned"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn promote_to_steer_while_target_is_preparing_sets_steer_when_ready_and_promotes_first() {
    let db = TempDb::new("promote-preparing-steer-when-ready");
    let (engine, _provider) = open_with(&db, FakeProvider::new("claudeAgent"));
    dispatch(&engine, create("t1", "c1")).await;

    // All commands land before the turn's start effect runs, so `run:t1:1` is still `starting`.
    dispatch(&engine, message("t1", "c2", "hang")).await;
    dispatch(
        &engine,
        message_with(
            "t1",
            "c3",
            "queued one",
            json!({"type": "queue_after_active"}),
            None,
        ),
    )
    .await;
    dispatch(
        &engine,
        message_with(
            "t1",
            "c4",
            "queued two",
            json!({"type": "queue_after_active"}),
            None,
        ),
    )
    .await;

    // Promote the second queued run (`run:t1:3`) to steer while target `run:t1:1` has no running providerTurn.
    dispatch(
        &engine,
        json!({
            "type": "queued-message.promote-to-steer",
            "commandId": "promote-preparing",
            "threadId": "t1",
            "queuedRunId": "run:t1:3",
            "targetRunId": "run:t1:1",
        }),
    )
    .await;

    let p = projection(&engine, "t1").await;
    let promoted = p["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == "run:t1:3")
        .expect("promoted run must remain queued with steerWhenReadyRunId");
    assert_eq!(promoted["status"], "queued");
    assert_eq!(promoted["steerWhenReadyRunId"], "run:t1:1");
    assert_eq!(promoted["queuePosition"], 1);
}

#[tokio::test(flavor = "current_thread")]
async fn steer_updated_with_at_prompt_start_repositions_steer_after_in_flight_answer() {
    let db = TempDb::new("steer-updated-at-prompt-start");
    let (engine, _provider) = open_with(&db, FakeProvider::new("claudeAgent"));
    dispatch(&engine, create("t1", "c1")).await;
    // Seed a running turn with a steered user message (status pending) and an in-flight
    // assistant message that has a higher ordinal than the steer.
    engine
        .inner()
        .write(|tx| {
            tx.append(
                crate::store::Draft::new(
                    "t1",
                    "turn-item.updated",
                    json!({
                        "id": "turn-item:m-steer",
                        "threadId": "t1",
                        "runId": "run:t1:1",
                        "nodeId": "node:root",
                        "providerThreadId": "pt-1",
                        "providerTurnId": "turn-1",
                        "nativeItemRef": null,
                        "parentItemId": null,
                        "ordinal": 2,
                        "status": "pending",
                        "title": null,
                        "startedAt": "2026-11-20T00:00:00.000Z",
                        "completedAt": null,
                        "updatedAt": "2026-11-20T00:00:00.000Z",
                        "type": "user_message",
                        "messageId": "m-steer",
                        "inputIntent": "steer",
                        "text": "follow up",
                        "attachments": [],
                    }),
                )
                .run(Some("run:t1:1")),
            )?;
            tx.append(
                crate::store::Draft::new(
                    "t1",
                    "turn-item.updated",
                    json!({
                        "id": "turn-item:a1",
                        "threadId": "t1",
                        "runId": "run:t1:1",
                        "nodeId": "node:a1",
                        "providerThreadId": "pt-1",
                        "providerTurnId": "turn-1",
                        "nativeItemRef": null,
                        "parentItemId": null,
                        "ordinal": 3,
                        "status": "completed",
                        "title": null,
                        "startedAt": "2026-11-20T00:00:01.000Z",
                        "completedAt": "2026-11-20T00:00:02.000Z",
                        "updatedAt": "2026-11-20T00:00:02.000Z",
                        "type": "assistant_message",
                        "messageId": "a1",
                        "text": "First answer",
                        "streaming": false,
                        "phase": "final_answer",
                    }),
                )
                .run(Some("run:t1:1")),
            )?;
            Ok(())
        })
        .await
        .unwrap();

    // Reposition the steer item via `steer.updated` (`completed`, `atPromptStart: true`).
    engine
        .inner()
        .steer_updated_for_test("t1", "m-steer".into(), "completed", true)
        .await;

    let p = projection(&engine, "t1").await;
    let items = p["turnItems"].as_array().unwrap();
    let first_ord = items.iter().find(|i| i["id"] == "turn-item:a1").unwrap()["ordinal"]
        .as_i64()
        .unwrap();
    let steer_item = items
        .iter()
        .find(|i| i["id"] == "turn-item:m-steer")
        .unwrap();
    let steer_ord = steer_item["ordinal"].as_i64().unwrap();
    assert_eq!(steer_item["status"], "completed");
    assert!(
        first_ord < steer_ord,
        "expected first answer ordinal ({first_ord}) < repositioned steer ordinal ({steer_ord})"
    );
}

/// A steer the provider took (`steer_turn` returned `Ok`) and declined later through
/// `steer.declined` is queued after the active run and delivered once on the next turn.
#[tokio::test(flavor = "current_thread")]
async fn late_declined_steer_is_queued_and_delivered_on_the_next_turn() {
    let db = TempDb::new("steer-late-declined");
    let (engine, _) = open_with(
        &db,
        FakeProvider::new("claudeAgent").declining_steers_late(),
    );
    dispatch(&engine, create("t1", "c1")).await;
    let mut thread = engine
        .subscribe_thread(from_json(json!({"threadId": "t1"})).unwrap())
        .await
        .unwrap();
    next(&mut thread).await;
    dispatch(&engine, message("t1", "c2", "hang")).await;
    until_provider_turn(&mut thread).await;

    dispatch(
        &engine,
        message_with(
            "t1",
            "c3",
            "refused steer",
            json!({"type": "steer_active", "targetRunId": "run:t1:1"}),
            None,
        ),
    )
    .await;
    let requeued = wait_for_requeued_run(&mut thread, "message:c3", &[]).await;
    assert_eq!(requeued, "run:t1:2");
    let p = projection(&engine, "t1").await;
    let run = run_for(&p, "message:c3");
    assert_eq!(run["status"], "queued");
    assert_eq!(run["steerFollowUpOfRunId"], "run:t1:1");

    dispatch(
        &engine,
        json!({"type": "run.interrupt", "commandId": "stop", "threadId": "t1", "runId": "run:t1:1"}),
    )
    .await;
    for _ in 0..2 {
        until_run_ends(&mut thread).await;
    }
    let p = projection(&engine, "t1").await;
    let echoes: Vec<_> = item_texts(&p)
        .into_iter()
        .filter(|t| t == "assistant_message echo: refused steer")
        .collect();
    assert_eq!(echoes, ["assistant_message echo: refused steer"]);
    assert_eq!(run_for(&p, "message:c3")["status"], "completed");
}

/// An unread steer (still `pending` when Stop interrupts the turn) is marked `cancelled`
/// rather than `completed` so it never looks delivered.
#[tokio::test(flavor = "current_thread")]
async fn unread_steer_is_marked_cancelled_when_stop_interrupts_turn() {
    let db = TempDb::new("unread-steer-cancelled-on-stop");
    let (engine, _) = open_with(&db, FakeProvider::new("claudeAgent"));
    dispatch(&engine, create("t1", "c1")).await;
    let mut thread = engine
        .subscribe_thread(from_json(json!({"threadId": "t1"})).unwrap())
        .await
        .unwrap();
    next(&mut thread).await;
    dispatch(&engine, message("t1", "c2", "hang")).await;
    until_provider_turn(&mut thread).await;

    // Seed a steered user message that Codex has not yet echoed (status: pending).
    engine
        .inner()
        .write(|tx| {
            let now = tx.now().to_owned();
            tx.append(
                crate::store::Draft::new(
                    "t1",
                    "message.updated",
                    json!({
                        "id": "m-unread",
                        "threadId": "t1",
                        "runId": "run:t1:1",
                        "nodeId": "node:t1:1",
                        "role": "user",
                        "text": "dropped steer",
                        "attachments": [],
                        "streaming": false,
                        "createdAt": now,
                        "updatedAt": now,
                    }),
                )
                .run(Some("run:t1:1")),
            )?;
            tx.append(
                crate::store::Draft::new(
                    "t1",
                    "turn-item.updated",
                    json!({
                        "id": "turn-item:m-unread",
                        "threadId": "t1",
                        "runId": "run:t1:1",
                        "nodeId": "node:t1:1",
                        "providerThreadId": "pt:t1:1",
                        "providerTurnId": null,
                        "nativeItemRef": null,
                        "parentItemId": null,
                        "ordinal": 2,
                        "status": "pending",
                        "title": null,
                        "startedAt": now,
                        "completedAt": null,
                        "updatedAt": now,
                        "type": "user_message",
                        "messageId": "m-unread",
                        "inputIntent": "steer",
                        "text": "dropped steer",
                        "attachments": [],
                    }),
                )
                .run(Some("run:t1:1")),
            )?;
            Ok(())
        })
        .await
        .unwrap();

    dispatch(
        &engine,
        json!({"type": "run.interrupt", "commandId": "stop", "threadId": "t1", "runId": "run:t1:1"}),
    )
    .await;
    until_run_ends(&mut thread).await;

    let p = projection(&engine, "t1").await;
    let item = p["turnItems"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["id"] == "turn-item:m-unread")
        .expect("unread steer turn item");
    assert_eq!(item["status"], "cancelled");
}

/// An unread steer (still `pending` when a turn completes normally) is queued as the next
/// turn instead of being silently dropped.
#[tokio::test(flavor = "current_thread")]
async fn unread_steer_is_requeued_when_turn_completes_without_reading_it() {
    let db = TempDb::new("unread-steer-requeued-on-complete");
    let (engine, _) = open_with(&db, FakeProvider::new("claudeAgent"));
    dispatch(&engine, create("t1", "c1")).await;
    let mut thread = engine
        .subscribe_thread(from_json(json!({"threadId": "t1"})).unwrap())
        .await
        .unwrap();
    next(&mut thread).await;
    dispatch(&engine, message("t1", "c2", "hang")).await;
    until_provider_turn(&mut thread).await;

    // Seed a steered user message still pending when the turn ends normally.
    engine
        .inner()
        .write(|tx| {
            let now = tx.now().to_owned();
            tx.append(
                crate::store::Draft::new(
                    "t1",
                    "message.updated",
                    json!({
                        "id": "m-unread-done",
                        "threadId": "t1",
                        "runId": "run:t1:1",
                        "nodeId": "node:t1:1",
                        "createdBy": "user",
                        "creationSource": "user",
                        "role": "user",
                        "text": "unread follow-up",
                        "attachments": [],
                        "streaming": false,
                        "createdAt": now,
                        "updatedAt": now,
                    }),
                )
                .run(Some("run:t1:1")),
            )?;
            tx.append(
                crate::store::Draft::new(
                    "t1",
                    "turn-item.updated",
                    json!({
                        "id": "turn-item:m-unread-done",
                        "threadId": "t1",
                        "runId": "run:t1:1",
                        "nodeId": "node:t1:1",
                        "providerThreadId": "pt:t1:1",
                        "providerTurnId": null,
                        "nativeItemRef": null,
                        "parentItemId": null,
                        "ordinal": 2,
                        "status": "pending",
                        "title": null,
                        "startedAt": now,
                        "completedAt": null,
                        "updatedAt": now,
                        "type": "user_message",
                        "messageId": "m-unread-done",
                        "inputIntent": "steer",
                        "text": "unread follow-up",
                        "attachments": [],
                    }),
                )
                .run(Some("run:t1:1")),
            )?;
            Ok(())
        })
        .await
        .unwrap();

    // End the active run as `completed` while the steer is still pending.
    engine
        .inner()
        .end_run_for_test("t1", "run:t1:1", "completed")
        .await;
    until_run_ends(&mut thread).await;
    until_run_ends(&mut thread).await;

    let p = projection(&engine, "t1").await;
    let echoes: Vec<_> = item_texts(&p)
        .into_iter()
        .filter(|t| t == "assistant_message echo: unread follow-up")
        .collect();
    assert_eq!(echoes, ["assistant_message echo: unread follow-up"]);
    let follow_up = run_for(&p, "m-unread-done");
    assert_eq!(follow_up["steerFollowUpOfRunId"], "run:t1:1");
    assert_eq!(follow_up["status"], "completed");
}
