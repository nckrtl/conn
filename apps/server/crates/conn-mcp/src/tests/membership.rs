//! Subagent membership on one server: `attach_subagent` adopts a thread here, idle or running,
//! and `detach_subagent` promotes it back to a main thread, any number of times.

use super::*;

/// The thread's current parent, when it is a subagent.
async fn parent_of(f: &Fixture, thread: &str) -> Option<String> {
    let lineage = projection_of(f, thread).await["thread"]["lineage"].clone();
    (lineage["relationshipToParent"] == "subagent")
        .then(|| lineage["parentThreadId"].as_str().map(str::to_owned))
        .flatten()
}

/// `parent`'s task rows for `child`.
async fn rows(f: &Fixture, parent: &str, child: &str) -> Vec<Value> {
    projection_of(f, parent).await["subagents"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["childThreadId"] == child)
        .cloned()
        .collect()
}

async fn row(f: &Fixture, parent: &str, task: &Value) -> Value {
    projection_of(f, parent).await["subagents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == *task)
        .cloned()
        .unwrap_or_else(|| panic!("no row {task} in {parent}"))
}

/// Whether a wake message in `parent` names `task`.
async fn woken_for(f: &Fixture, parent: &str, task: &Value) -> bool {
    let wake = format!("Delegated task {}", task.as_str().unwrap());
    projection_of(f, parent).await["messages"]
        .as_array()
        .unwrap()
        .iter()
        .any(|m| m["text"].as_str().is_some_and(|t| t.starts_with(&wake)))
}

/// A thread whose first turn hangs until a steer ends it.
async fn running(f: &Fixture, operator: &mut Client<'_>, title: &str) -> String {
    let thread = launch_as_swamp(operator, title, "hang", "auto", "default").await;
    until_provider_turn(f, &thread).await;
    thread
}

/// A thread whose first turn already ended.
async fn idle(operator: &mut Client<'_>, title: &str) -> String {
    let thread = launch_as_swamp(operator, title, "hello", "auto", "default").await;
    operator
        .ok(
            "conn_thread_wait",
            json!({"threadId": thread, "timeoutMs": 10_000}),
        )
        .await;
    thread
}

/// Ends a hanging turn with a steer and waits for the thread.
async fn finish(operator: &mut Client<'_>, thread: &str) {
    operator
        .ok(
            "conn_thread_send",
            json!({"threadId": thread, "message": "done", "mode": "steer"}),
        )
        .await;
    operator
        .ok(
            "conn_thread_wait",
            json!({"threadId": thread, "untilDelegatedWorkSettled": true, "timeoutMs": 10_000}),
        )
        .await;
}

/// Adopt, promote and adopt again, with retries of each and a restart in between: each step
/// takes effect once, and the state outlives the restart.
#[tokio::test(flavor = "current_thread")]
async fn adopt_and_promote_repeat_idempotently_and_survive_a_restart() {
    let f = fixture("membership-repeat");
    let (parent, child, first, second) = {
        let (parent, mut operator, mut agent) = parent_with_agent(&f).await;
        let child = idle(&mut operator, "Worker").await;

        let first = agent
            .ok("attach_subagent", json!({"threadId": child}))
            .await;
        assert_eq!(
            (first["status"].as_str(), first["workState"].as_str()),
            (Some("idle"), Some("idle")),
            "{first}"
        );
        assert_eq!(first["childThreadId"], child.as_str());
        assert_eq!(
            parent_of(&f, &child).await.as_deref(),
            Some(parent.as_str())
        );
        // A retry, with or without its key, changes nothing.
        let again = agent
            .ok("attach_subagent", json!({"threadId": child}))
            .await;
        assert_eq!(again["taskId"], first["taskId"]);
        assert_eq!(rows(&f, &parent, &child).await.len(), 1);
        // Adopting an idle child wakes nobody.
        assert!(!woken_for(&f, &parent, &first["taskId"]).await);

        let promoted = agent
            .ok("detach_subagent", json!({"threadId": child}))
            .await;
        assert_eq!(promoted["promoted"], true);
        assert_eq!(promoted["previousParentThreadId"], parent.as_str());
        assert_eq!(parent_of(&f, &child).await, None);
        let retried = agent
            .ok("detach_subagent", json!({"threadId": child}))
            .await;
        assert_eq!(retried["promoted"], true);
        assert!(retried["previousParentThreadId"].is_null());
        // History stays in the parent; only membership changed.
        assert_eq!(rows(&f, &parent, &child).await.len(), 1);

        let second = agent
            .ok(
                "attach_subagent",
                json!({"threadId": child, "clientRequestId": "second"}),
            )
            .await;
        assert_ne!(second["taskId"], first["taskId"]);
        let replay = agent
            .ok(
                "attach_subagent",
                json!({"threadId": child, "clientRequestId": "second"}),
            )
            .await;
        assert_eq!(replay["taskId"], second["taskId"]);
        assert_eq!(rows(&f, &parent, &child).await.len(), 2);
        (
            parent,
            child,
            first["taskId"].clone(),
            second["taskId"].clone(),
        )
    };

    let f = reopen(f, FakeProvider::new("claudeAgent")).await;
    assert_eq!(
        parent_of(&f, &child).await.as_deref(),
        Some(parent.as_str())
    );
    assert_eq!(rows(&f, &parent, &child).await.len(), 2);
    let mut operator = Client::open(&f.service, client(true)).await;
    // The parent's cut turn continues after the restart; give it a live turn again.
    operator
        .ok(
            "conn_thread_wait",
            json!({"threadId": parent, "timeoutMs": 10_000}),
        )
        .await;
    operator
        .ok(
            "conn_thread_send",
            json!({"threadId": parent, "message": "hang", "mode": "queue"}),
        )
        .await;
    until_provider_turn(&f, &parent).await;
    let mut agent = Client::open(&f.service, agent_of(&f, &parent)).await;
    let promoted = agent
        .ok("detach_subagent", json!({"threadId": child}))
        .await;
    assert_eq!(promoted["previousParentThreadId"], parent.as_str());
    assert_eq!(parent_of(&f, &child).await, None);
    let third = agent
        .ok("attach_subagent", json!({"threadId": child}))
        .await;
    assert_ne!(third["taskId"], first);
    assert_ne!(third["taskId"], second);
    assert_eq!(
        parent_of(&f, &child).await.as_deref(),
        Some(parent.as_str())
    );

    // A later run of the adopted child is a follow-up task that wakes the parent.
    operator
        .ok(
            "conn_thread_send",
            json!({"threadId": child, "message": "follow up", "mode": "queue"}),
        )
        .await;
    operator
        .ok(
            "conn_thread_wait",
            json!({"threadId": child, "untilDelegatedWorkSettled": true, "timeoutMs": 10_000}),
        )
        .await;
    let follow_up = rows(&f, &parent, &child)
        .await
        .into_iter()
        .find(|row| row["prompt"] == "follow up")
        .expect("a follow-up task");
    assert_eq!(follow_up["result"], "echo: follow up", "{follow_up}");
}

/// A running child adopted by a second parent moves: the first parent's task closes and is
/// never woken; the second parent gets the result. Adopting oneself or an ancestor is refused.
#[tokio::test(flavor = "current_thread")]
async fn adopt_moves_a_running_child_and_refuses_cycles() {
    let f = fixture("membership-move");
    let (first, mut operator, mut first_agent) = parent_with_agent(&f).await;
    let second = running(&f, &mut operator, "Second").await;
    let mut second_agent = Client::open(&f.service, agent_of(&f, &second)).await;
    let child = running(&f, &mut operator, "Worker").await;
    let mut child_agent = Client::open(&f.service, agent_of(&f, &child)).await;

    let old = first_agent
        .ok("attach_subagent", json!({"threadId": child}))
        .await;
    assert_eq!(old["status"], "running", "{old}");
    let new = second_agent
        .ok(
            "attach_subagent",
            json!({"threadId": child, "title": "Moved"}),
        )
        .await;
    assert_eq!(new["status"], "running", "{new}");
    assert_eq!(
        parent_of(&f, &child).await.as_deref(),
        Some(second.as_str())
    );
    let closed = row(&f, &first, &old["taskId"]).await;
    assert_eq!(closed["status"], "interrupted", "{closed}");
    assert_eq!(closed["completionDelivery"]["state"], "disposed");
    assert!(closed["detachedAt"].is_string());
    // The old parent reads the closed task without error.
    let status = first_agent
        .ok("task_status", json!({"taskId": old["taskId"]}))
        .await;
    assert_eq!(status["status"], "interrupted", "{status}");
    // A retry by the new parent returns its task.
    let again = second_agent
        .ok("attach_subagent", json!({"threadId": child}))
        .await;
    assert_eq!(again["taskId"], new["taskId"]);

    let (code, message) = second_agent
        .failure("attach_subagent", json!({"threadId": second}))
        .await;
    assert_eq!(code, "invalid_request", "{message}");
    let (code, message) = child_agent
        .failure("attach_subagent", json!({"threadId": second}))
        .await;
    assert_eq!(code, "invalid_request");
    assert!(message.contains("ancestor"), "{message}");
    // first -> second -> child: the child cannot adopt its grandparent either.
    first_agent
        .ok("attach_subagent", json!({"threadId": second}))
        .await;
    let (code, message) = child_agent
        .failure("attach_subagent", json!({"threadId": first}))
        .await;
    assert_eq!(code, "invalid_request");
    assert!(message.contains("ancestor"), "{message}");
    assert_eq!(parent_of(&f, &first).await, None);
    let (code, _) = first_agent
        .failure("attach_subagent", json!({"threadId": "thread:missing"}))
        .await;
    assert_eq!(code, "thread_not_found");

    // The child's run ends: only its current parent hears of it.
    finish(&mut operator, &child).await;
    let done = row(&f, &second, &new["taskId"]).await;
    assert_eq!(done["status"], "completed", "{done}");
    assert!(woken_for(&f, &second, &new["taskId"]).await);
    assert!(!woken_for(&f, &first, &old["taskId"]).await);
    assert_eq!(
        row(&f, &first, &old["taskId"]).await["status"],
        "interrupted"
    );
}

/// Promote never stops the child: its run goes on, and its end, after the promote, wakes no
/// one. The parent's history keeps the task, closed.
#[tokio::test(flavor = "current_thread")]
async fn promote_keeps_the_child_running_and_its_end_never_wakes_the_old_parent() {
    let f = fixture("membership-promote");
    let (parent, mut operator, mut agent) = parent_with_agent(&f).await;
    let task = agent.ok("delegate_task", json!({"task": "hang"})).await;
    let child = task["childThreadId"].as_str().unwrap().to_owned();
    until_provider_turn(&f, &child).await;

    // Promoting it from a parent it does not have is refused.
    let (code, message) = agent
        .failure(
            "detach_subagent",
            json!({"threadId": child, "parentThreadId": "thread:other"}),
        )
        .await;
    assert_eq!(code, "invalid_request", "{message}");
    assert_eq!(
        parent_of(&f, &child).await.as_deref(),
        Some(parent.as_str())
    );
    let promoted = agent
        .ok(
            "detach_subagent",
            json!({"threadId": child, "parentThreadId": parent}),
        )
        .await;
    assert_eq!(promoted["promoted"], true);
    assert_eq!(parent_of(&f, &child).await, None);
    // Still running.
    let projection = projection_of(&f, &child).await;
    assert!(
        projection["runs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|run| run["status"] == "running"),
        "{}",
        projection["runs"]
    );
    let closed = row(&f, &parent, &task["taskId"]).await;
    assert_eq!(closed["status"], "interrupted", "{closed}");
    assert!(
        closed["result"]
            .as_str()
            .is_some_and(|r| r.starts_with("Promoted to a main thread")),
        "{closed}"
    );
    let status = agent
        .ok("task_status", json!({"taskId": task["taskId"]}))
        .await;
    assert_eq!(status["status"], "interrupted", "{status}");
    assert_eq!(status["workState"], "result_available");
    finish(&mut operator, &child).await;
    let runs = projection_of(&f, &child).await["runs"].clone();
    assert_eq!(runs[0]["status"], "completed", "{runs}");
    assert!(!woken_for(&f, &parent, &task["taskId"]).await);
    assert_eq!(
        row(&f, &parent, &task["taskId"]).await["status"],
        "interrupted"
    );
}

/// A child that finished before the promote left a wake queued behind its parent's turn: the
/// promote cancels it, so the parent never runs it.
#[tokio::test(flavor = "current_thread")]
async fn promote_drops_a_wake_already_queued_for_the_parent() {
    let f = fixture("membership-queued-wake");
    let mut operator = Client::open(&f.service, client(true)).await;
    // A turn that waits on a question cannot take a steered wake, so wakes queue behind it.
    let parent = launch_as_swamp(&mut operator, "Parent", "question", "auto", "default").await;
    until_provider_turn(&f, &parent).await;
    let mut agent = Client::open(&f.service, agent_of(&f, &parent)).await;
    let task = agent.ok("delegate_task", json!({"task": "hang"})).await;
    let child = task["childThreadId"].as_str().unwrap().to_owned();
    until_provider_turn(&f, &child).await;
    finish(&mut operator, &child).await;
    let queued_wake = |projection: &Value| {
        projection["runs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|run| {
                run["userMessageId"]
                    .as_str()
                    .is_some_and(|id| id.starts_with("message:delegated-completion:"))
            })
            .cloned()
    };
    let wake = queued_wake(&projection_of(&f, &parent).await).expect("a queued wake");
    assert_eq!(wake["status"], "queued", "{wake}");

    agent
        .ok("detach_subagent", json!({"threadId": child}))
        .await;
    let wake = queued_wake(&projection_of(&f, &parent).await).unwrap();
    assert_eq!(wake["status"], "cancelled", "{wake}");
    // The finished task keeps its result in the parent's history.
    let kept = row(&f, &parent, &task["taskId"]).await;
    assert_eq!(kept["status"], "completed", "{kept}");
    assert_eq!(kept["result"], "steered: done");
}

/// A running child adopted before a restart reports to its adopter after it: the restart's
/// continuation of its cut turn ends the task and wakes the new parent only.
#[tokio::test(flavor = "current_thread")]
async fn an_adopted_running_child_wakes_its_new_parent_after_a_restart() {
    let f = fixture("membership-restart-running");
    let (parent, old_parent, child, task, old_task) = {
        let (parent, mut operator, mut agent) = parent_with_agent(&f).await;
        let old_parent = running(&f, &mut operator, "Old").await;
        let mut old_agent = Client::open(&f.service, agent_of(&f, &old_parent)).await;
        let delegated = old_agent.ok("delegate_task", json!({"task": "hang"})).await;
        let child = delegated["childThreadId"].as_str().unwrap().to_owned();
        until_provider_turn(&f, &child).await;
        let task = agent
            .ok("attach_subagent", json!({"threadId": child}))
            .await;
        assert_eq!(task["status"], "running", "{task}");
        (
            parent,
            old_parent,
            child,
            task["taskId"].clone(),
            delegated["taskId"].clone(),
        )
    };
    let f = reopen(f, FakeProvider::new("claudeAgent")).await;
    let mut operator = Client::open(&f.service, client(true)).await;
    operator
        .ok(
            "conn_thread_wait",
            json!({"threadId": child, "untilDelegatedWorkSettled": true, "timeoutMs": 10_000}),
        )
        .await;
    assert_eq!(
        parent_of(&f, &child).await.as_deref(),
        Some(parent.as_str())
    );
    let done = row(&f, &parent, &task).await;
    assert_eq!(done["status"], "completed", "{done}");
    assert!(woken_for(&f, &parent, &task).await);
    assert!(!woken_for(&f, &old_parent, &old_task).await);
    assert_eq!(
        row(&f, &old_parent, &old_task).await["status"],
        "interrupted"
    );
}
