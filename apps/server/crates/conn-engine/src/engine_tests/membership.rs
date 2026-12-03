//! Membership changes must preserve work owned by a provider rather than an engine run.

use super::*;

#[tokio::test(flavor = "current_thread")]
async fn active_runless_native_children_cannot_be_adopted_or_promoted() {
    let db = TempDb::new("membership-native-active");
    let (engine, _) = open(&db);
    dispatch(&engine, create("t1", "create-parent")).await;
    dispatch(&engine, create("new-parent", "create-new-parent")).await;
    seed_native_subagents(&engine, "pt:native").await;
    engine
        .inner()
        .write(|tx| {
            let mut child = tx.thread("child")?.unwrap();
            child["creationSource"] = json!("provider");
            child["lineage"] = json!({
                "relationshipToParent": "subagent", "parentThreadId": "t1",
                "rootThreadId": "t1", "subagentTaskId": "node:native"
            });
            tx.append(crate::store::Draft::new(
                "child",
                "thread.metadata-updated",
                child,
            ))?;
            Ok(())
        })
        .await
        .unwrap();
    let original = projection(&engine, "child").await;
    assert!(original["runs"].as_array().unwrap().is_empty());
    assert_eq!(original["providerTurns"][0]["status"], "running");
    assert!(original["providerTurns"][0]["runAttemptId"].is_null());
    assert!(original["nodes"][0]["runId"].is_null());

    // Each representation independently blocks a move, even while terminal events arrive.
    for (stage, ended) in [
        ("all-active", None),
        (
            "runless-active",
            Some(("t1", "subagents", "node:native", "subagent.updated")),
        ),
        (
            "turn-active",
            Some(("child", "nodes", "node:child-root", "node.updated")),
        ),
    ] {
        if let Some((thread, kind, id, event)) = ended {
            engine
                .inner()
                .write(move |tx| {
                    let mut row = tx.entity(thread, kind, id)?.unwrap();
                    row["status"] = json!("completed");
                    row["completedAt"] = json!(tx.now());
                    tx.append(crate::store::Draft::new(thread, event, row))?;
                    Ok(())
                })
                .await
                .unwrap();
        }
        let parent_before = projection(&engine, "t1").await;
        let child_before = projection(&engine, "child").await;
        for action in ["adopt", "promote"] {
            let result = engine
                .subagent_membership(json!({
                    "type": format!("thread.subagent.{action}"),
                    "commandId": format!("{action}-{stage}"), "threadId": "child",
                    "parentThreadId": "new-parent"
                }))
                .await;
            assert!(
                matches!(result, Err(EngineError::Rejected(ref error))
                if error["message"].as_str().is_some_and(|text| text.contains("active provider-native"))),
                "{action} at {stage}: {result:?}"
            );
            assert_eq!(projection(&engine, "child").await, child_before);
            assert_eq!(projection(&engine, "t1").await, parent_before);
            assert!(
                projection(&engine, "new-parent").await["subagents"]
                    .as_array()
                    .unwrap()
                    .is_empty()
            );
        }
    }

    engine
        .inner()
        .write(|tx| {
            for (kind, id, event) in [
                ("providerTurns", "turn:child", "provider-turn.updated"),
                ("turnItems", "item:child-cmd", "turn-item.updated"),
            ] {
                let mut row = tx.entity("child", kind, id)?.unwrap();
                row["status"] = json!("completed");
                row["completedAt"] = json!(tx.now());
                tx.append(crate::store::Draft::new("child", event, row))?;
            }
            Ok(())
        })
        .await
        .unwrap();
    let native_history = projection(&engine, "t1").await["subagents"].clone();
    for action in ["adopt", "promote"] {
        engine
            .subagent_membership(json!({
                "type": format!("thread.subagent.{action}"),
                "commandId": format!("{action}-finished"), "threadId": "child",
                "parentThreadId": "new-parent"
            }))
            .await
            .unwrap();
    }
    assert!(projection(&engine, "child").await["thread"]["lineage"]["parentThreadId"].is_null());
    assert_eq!(projection(&engine, "t1").await["subagents"], native_history);
    engine.shutdown().await;
}
