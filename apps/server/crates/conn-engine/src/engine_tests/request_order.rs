//! The shell row shows a pending approval before a pending question, whatever came first.
//! Answering one moves the row on to the other; neither is dropped. A child's or side chat's
//! own shell row follows the same order, and that row is what the parent rolls up.

use super::*;

const T0: &str = "2026-01-01T00:00:00.000Z";
const T1: &str = "2026-01-01T00:00:01.000Z";

fn request(thread: &str, id: &str, kind: &str, status: &str, at: &str) -> crate::store::Draft {
    let resolved = if status == "pending" {
        Value::Null
    } else {
        json!(T1)
    };
    crate::store::Draft::new(
        thread,
        "runtime-request.updated",
        json!({"id": id, "nodeId": null, "providerTurnId": null, "nativeRequestRef": null,
            "kind": kind, "status": status, "responseCapability": {"type": "live"},
            "createdAt": at, "resolvedAt": resolved}),
    )
}

/// Writes one request change in its own commit, as a provider event would.
async fn write(engine: &SqliteEngine, draft: crate::store::Draft) {
    engine
        .inner()
        .write(move |tx| tx.append(draft).map(|_| ()))
        .await
        .unwrap();
}

async fn shown(engine: &SqliteEngine, thread: &str) -> Value {
    engine.thread_shell(thread.into()).await.unwrap().unwrap()["pendingRuntimeRequest"].clone()
}

async fn shown_id(engine: &SqliteEngine, thread: &str) -> Option<String> {
    shown(engine, thread)
        .await
        .get("id")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

async fn pending_ids(engine: &SqliteEngine, thread: &str) -> Vec<String> {
    let thread = thread.to_owned();
    let mut ids: Vec<String> = engine
        .inner()
        .write(move |tx| tx.entities_where(&thread, "runtimeRequests", "status", "pending"))
        .await
        .unwrap()
        .iter()
        .filter_map(|r| r["id"].as_str().map(str::to_owned))
        .collect();
    ids.sort();
    ids
}

/// Makes `child` a child of `t1`: a subagent, or a side chat.
async fn make_child(engine: &SqliteEngine, child: &str, side_chat: bool) {
    dispatch(engine, create(child, &format!("create-{child}"))).await;
    let lineage = if side_chat {
        json!({"rootThreadId": "t1", "parentThreadId": "t1", "relationshipToParent": null,
            "sideChat": true})
    } else {
        json!({"rootThreadId": "t1", "parentThreadId": "t1",
            "relationshipToParent": "subagent"})
    };
    let child = child.to_owned();
    engine
        .inner()
        .write(move |tx| {
            let mut row = tx.thread(&child)?.unwrap();
            row["lineage"] = lineage;
            tx.append(crate::store::Draft::new(
                &child,
                "thread.metadata-updated",
                row,
            ))
            .map(|_| ())
        })
        .await
        .unwrap();
}

/// An approval, then a newer question: the row shows the approval. Answering the approval
/// moves it to the question; answering the question clears it.
async fn approval_then_question(engine: &SqliteEngine, thread: &str) {
    write(
        engine,
        request(thread, "approval", "command", "pending", T0),
    )
    .await;
    write(
        engine,
        request(thread, "question", "user_input", "pending", T1),
    )
    .await;
    assert_eq!(shown_id(engine, thread).await.as_deref(), Some("approval"));
    assert_eq!(shown(engine, thread).await["kind"], "command");
    assert_eq!(pending_ids(engine, thread).await, ["approval", "question"]);

    write(
        engine,
        request(thread, "approval", "command", "resolved", T0),
    )
    .await;
    assert_eq!(shown_id(engine, thread).await.as_deref(), Some("question"));
    assert_eq!(shown(engine, thread).await["kind"], "user_input");
    assert_eq!(pending_ids(engine, thread).await, ["question"]);

    write(
        engine,
        request(thread, "question", "user_input", "resolved", T1),
    )
    .await;
    assert!(shown(engine, thread).await.is_null());
}

/// A question, then an approval: the row shows the approval. Answering the question first
/// keeps the approval; the row never loses it.
async fn question_then_approval(engine: &SqliteEngine, thread: &str) {
    write(
        engine,
        request(thread, "question", "user_input", "pending", T0),
    )
    .await;
    assert_eq!(shown_id(engine, thread).await.as_deref(), Some("question"));
    write(
        engine,
        request(thread, "approval", "command", "pending", T1),
    )
    .await;
    assert_eq!(shown_id(engine, thread).await.as_deref(), Some("approval"));

    write(
        engine,
        request(thread, "question", "user_input", "resolved", T0),
    )
    .await;
    assert_eq!(shown_id(engine, thread).await.as_deref(), Some("approval"));
    assert_eq!(pending_ids(engine, thread).await, ["approval"]);

    write(
        engine,
        request(thread, "approval", "command", "resolved", T1),
    )
    .await;
    assert!(shown(engine, thread).await.is_null());
}

#[tokio::test(flavor = "current_thread")]
async fn an_older_approval_shows_before_a_newer_question() {
    let db = TempDb::new("order-approval-question");
    let (engine, _) = open(&db);
    dispatch(&engine, create("t1", "create")).await;
    approval_then_question(&engine, "t1").await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_newer_approval_shows_before_an_older_question() {
    let db = TempDb::new("order-question-approval");
    let (engine, _) = open(&db);
    dispatch(&engine, create("t1", "create")).await;
    question_then_approval(&engine, "t1").await;
}

/// The newest approval shows first among approvals, as before; answering it shows the older one,
/// and the question waits behind both.
#[tokio::test(flavor = "current_thread")]
async fn approvals_show_newest_first_and_the_question_waits_behind_them() {
    let db = TempDb::new("order-two-approvals");
    let (engine, _) = open(&db);
    dispatch(&engine, create("t1", "create")).await;
    write(&engine, request("t1", "a1", "command", "pending", T0)).await;
    write(&engine, request("t1", "q1", "user_input", "pending", T0)).await;
    write(&engine, request("t1", "a2", "file_change", "pending", T1)).await;
    assert_eq!(shown_id(&engine, "t1").await.as_deref(), Some("a2"));
    write(&engine, request("t1", "a2", "file_change", "resolved", T1)).await;
    assert_eq!(shown_id(&engine, "t1").await.as_deref(), Some("a1"));
    write(&engine, request("t1", "a1", "command", "resolved", T0)).await;
    assert_eq!(shown_id(&engine, "t1").await.as_deref(), Some("q1"));
}

/// A subagent's row, which the parent rolls up, follows the same order. The parent's own row
/// stays clear: the child's requests stay on the child.
#[tokio::test(flavor = "current_thread")]
async fn a_subagents_approval_shows_before_its_question() {
    let db = TempDb::new("order-subagent");
    let (engine, _) = open(&db);
    dispatch(&engine, create("t1", "create")).await;
    make_child(&engine, "child-a", false).await;
    make_child(&engine, "child-b", false).await;
    approval_then_question(&engine, "child-a").await;
    question_then_approval(&engine, "child-b").await;
    assert!(shown(&engine, "t1").await.is_null());
}

#[tokio::test(flavor = "current_thread")]
async fn a_side_chats_approval_shows_before_its_question() {
    let db = TempDb::new("order-side-chat");
    let (engine, _) = open(&db);
    dispatch(&engine, create("t1", "create")).await;
    make_child(&engine, "side-a", true).await;
    make_child(&engine, "side-b", true).await;
    approval_then_question(&engine, "side-a").await;
    question_then_approval(&engine, "side-b").await;
    assert!(shown(&engine, "t1").await.is_null());
}
