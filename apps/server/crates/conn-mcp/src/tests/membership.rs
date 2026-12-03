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
    for field in ["adoptedAt", "detachedAt", "detachedRunOrdinal"] {
        assert!(follow_up.get(field).is_none(), "{field}: {follow_up}");
    }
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

/// Adoption takes main-thread access from the child's live credential at once, as a remote
/// attachment does. Promotion gives it back without interrupting the running turn, and the
/// child's later turns run as a main thread.
#[tokio::test(flavor = "current_thread")]
async fn adoption_downgrades_the_live_credential_and_promotion_restores_it_for_the_next_turn() {
    let host = Arc::new(super::shared_runtime::CredentialHost::default());
    let fake = FakeProvider::new("claudeAgent");
    let servers = fake.mcp_servers.clone();
    let f = fixture_full("membership-credential", Some(host.clone()), fake, None);
    host.0.set(f.service.clone()).ok().unwrap();
    let (parent, mut operator, mut agent) = parent_with_agent(&f).await;
    // The child's session opens last, so the provider holds its servers.
    let child = running(&f, &mut operator, "Worker").await;
    let bearer = || {
        crate::lock(&servers)[0].headers[0]
            .1
            .strip_prefix("Bearer ")
            .unwrap()
            .to_owned()
    };
    let original = bearer();
    let caller = |token: &str| f.service.resolve_thread_token(token).unwrap();
    assert_eq!(caller(&original).thread_id, child);
    assert!(!caller(&original).subagent && caller(&original).device);

    agent
        .ok("attach_subagent", json!({"threadId": child}))
        .await;
    let downgraded = caller(&original);
    assert!(downgraded.subagent && !downgraded.device);
    let mut child_agent = Client::open(&f.service, Caller::Thread(downgraded)).await;
    assert_eq!(
        rpc_error(&mut child_agent, "device_open", json!({}))
            .await
            .1,
        "Only main threads can use the Conn Desktop. Ask your parent agent to do this."
    );
    let lineage = projection_of(&f, &child).await["thread"]["lineage"].clone();
    assert!(lineage["membershipChangedAt"].is_string(), "{lineage}");

    agent
        .ok("detach_subagent", json!({"threadId": child}))
        .await;
    assert_eq!(parent_of(&f, &child).await, None);
    let lineage = projection_of(&f, &child).await["thread"]["lineage"].clone();
    assert!(lineage["membershipChangedAt"].is_string(), "{lineage}");
    // The live credential is a main thread's again; the promote did not interrupt the turn.
    let restored = caller(&original);
    assert!(!restored.subagent && restored.device);
    assert!(
        projection_of(&f, &child).await["runs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|run| run["status"] == "running")
    );
    finish(&mut operator, &child).await;
    operator
        .ok(
            "conn_thread_send",
            json!({"threadId": child, "message": "hang"}),
        )
        .await;
    until_provider_turn(&f, &child).await;
    let next = bearer();
    let restored = caller(&next);
    assert_eq!(restored.thread_id, child);
    assert!(!restored.subagent && restored.device);
    assert!(crate::lock(&servers)[0].device_tools);
    let _ = parent;
    f.service.config.engine.shutdown().await;
}

/// A delegated child's session runs as a subagent. Promoted mid-turn, it keeps that turn; its
/// next turn opens a main thread's session.
#[tokio::test(flavor = "current_thread")]
async fn a_promoted_delegate_runs_its_next_turn_as_a_main_thread() {
    let host = Arc::new(super::shared_runtime::CredentialHost::default());
    let fake = FakeProvider::new("claudeAgent");
    let servers = fake.mcp_servers.clone();
    let f = fixture_full("membership-promote-session", Some(host.clone()), fake, None);
    host.0.set(f.service.clone()).ok().unwrap();
    let (_parent, mut operator, mut agent) = parent_with_agent(&f).await;
    let task = agent.ok("delegate_task", json!({"task": "hang"})).await;
    let child = task["childThreadId"].as_str().unwrap().to_owned();
    until_provider_turn(&f, &child).await;
    let bearer = || {
        crate::lock(&servers)[0].headers[0]
            .1
            .strip_prefix("Bearer ")
            .unwrap()
            .to_owned()
    };
    let caller = |token: &str| f.service.resolve_thread_token(token).unwrap();
    let first = bearer();
    assert!(caller(&first).subagent && !caller(&first).device);

    agent
        .ok("detach_subagent", json!({"threadId": child}))
        .await;
    // The running turn keeps its session.
    assert!(caller(&first).subagent);
    finish(&mut operator, &child).await;
    operator
        .ok(
            "conn_thread_send",
            json!({"threadId": child, "message": "hang"}),
        )
        .await;
    until_provider_turn(&f, &child).await;
    let next = bearer();
    assert_ne!(next, first, "the next turn opens a main thread's session");
    let main = caller(&next);
    assert_eq!(main.thread_id, child);
    assert!(!main.subagent && main.device);
    f.service.config.engine.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn idle_adoption_excludes_old_runs_and_cancel_leaves_followups_running() {
    let f = fixture("membership-idle-cancel");
    let (parent, mut operator, mut agent) = parent_with_agent(&f).await;
    let child = idle(&mut operator, "Worker").await;
    let task = agent
        .ok("attach_subagent", json!({"threadId": child}))
        .await;
    assert_eq!(task["status"], "idle");
    assert!(task.get("next").is_none(), "{task}");
    assert!(task["childRunId"].is_null(), "{task}");
    assert!(task["latestTerminalRunId"].is_null(), "{task}");
    operator
        .ok(
            "conn_thread_send",
            json!({"threadId": child, "message": "hang"}),
        )
        .await;
    until_provider_turn(&f, &child).await;
    let cancelled = agent
        .ok("task_cancel", json!({"taskId": task["taskId"]}))
        .await;
    assert_eq!(cancelled["status"], "idle");
    f.service.config.engine.cancel_delegated_task(json!({
        "commandId": "idle-cancel-write", "parentThreadId": parent, "threadId": child,
        "taskId": task["taskId"], "modeLimit": {"runtimeMode":"auto","interactionMode":"default"}
    })).await.unwrap();
    assert!(
        projection_of(&f, &child).await["runs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["status"] == "running")
    );
    agent
        .ok("detach_subagent", json!({"threadId": child}))
        .await;
    let history = agent
        .ok("task_status", json!({"taskId": task["taskId"]}))
        .await;
    assert_eq!(history["status"], "idle");
    assert!(history.get("next").is_none());
    assert!(history["latestTerminalRunId"].is_null());
    f.service.config.engine.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn completed_task_history_survives_moves_and_roots_follow_live_descendants() {
    let f = fixture("membership-roots-history");
    let (parent, mut operator, mut agent) = parent_with_agent(&f).await;
    let child = running(&f, &mut operator, "Child").await;
    let mut child_agent = Client::open(&f.service, agent_of(&f, &child)).await;
    let grandchild = child_agent
        .ok("delegate_task", json!({"task":"hello","mode":"wait"}))
        .await;
    let grandchild_id = grandchild["childThreadId"].as_str().unwrap();
    let task = agent.ok("attach_subagent", json!({"threadId":child})).await;
    for id in [&child, grandchild_id] {
        assert_eq!(
            projection_of(&f, id).await["thread"]["lineage"]["rootThreadId"],
            parent
        );
    }
    finish(&mut operator, &child).await;
    let finished = agent
        .ok("task_status", json!({"taskId":task["taskId"]}))
        .await;
    assert_eq!(finished["status"], "completed", "{finished}");
    agent.ok("detach_subagent", json!({"threadId":child})).await;
    for id in [&child, grandchild_id] {
        assert_eq!(
            projection_of(&f, id).await["thread"]["lineage"]["rootThreadId"],
            child
        );
    }
    let second = running(&f, &mut operator, "Second").await;
    let mut second_agent = Client::open(&f.service, agent_of(&f, &second)).await;
    second_agent
        .ok("attach_subagent", json!({"threadId":child}))
        .await;
    let history = agent
        .ok("task_status", json!({"taskId":task["taskId"]}))
        .await;
    assert_eq!(history["summary"], finished["summary"]);
    assert_eq!(history["status"], "completed");
    for id in [&child, grandchild_id] {
        assert_eq!(
            projection_of(&f, id).await["thread"]["lineage"]["rootThreadId"],
            second
        );
    }
    f.service.config.engine.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn adopting_a_child_waiting_on_grandchildren_keeps_the_task_open() {
    let f = fixture("membership-waiting");
    let (old_parent, mut operator, mut old_agent) = parent_with_agent(&f).await;
    let first = old_agent.ok("delegate_task", json!({"task":"hang"})).await;
    let child = first["childThreadId"].as_str().unwrap();
    until_provider_turn(&f, child).await;
    let mut child_agent = Client::open(&f.service, agent_of(&f, child)).await;
    let grandchild = child_agent
        .ok("delegate_task", json!({"task":"hang"}))
        .await;
    let grandchild_id = grandchild["childThreadId"].as_str().unwrap();
    until_provider_turn(&f, grandchild_id).await;
    operator
        .ok(
            "conn_thread_send",
            json!({"threadId":child,"message":"waiting","mode":"steer"}),
        )
        .await;
    operator
        .ok(
            "conn_thread_wait",
            json!({"threadId":child,"runId":first["childRunId"],"timeoutMs":5000}),
        )
        .await;
    let new_parent = running(&f, &mut operator, "New parent").await;
    let mut new_agent = Client::open(&f.service, agent_of(&f, &new_parent)).await;
    let task = new_agent
        .ok("attach_subagent", json!({"threadId":child}))
        .await;
    assert_eq!(task["workState"], "waiting_for_children", "{task}");
    assert!(row(&f, &new_parent, &task["taskId"]).await["completedAt"].is_null());
    finish(&mut operator, grandchild_id).await;
    let settled = operator
        .ok(
            "conn_thread_wait",
            json!({"threadId":child,"untilDelegatedWorkSettled":true,"timeoutMs":5000}),
        )
        .await;
    assert_eq!(settled["timedOut"], false, "{settled}");
    let done = row(&f, &new_parent, &task["taskId"]).await;
    assert_eq!(done["status"], "completed", "{done}");
    assert!(woken_for(&f, &new_parent, &task["taskId"]).await);
    assert!(!woken_for(&f, &old_parent, &first["taskId"]).await);
    f.service.config.engine.shutdown().await;
}

/// Stop holds the queued turn, but the adopted task must publish the running turn's
/// interruption whether Stop targets the child directly or cascades from its parent.
#[tokio::test(flavor = "current_thread")]
async fn stopping_an_adopted_child_with_queued_work_finalizes_the_task() {
    for stop_parent in [false, true] {
        let f = fixture("membership-stop-adopted-queue");
        let (parent, mut operator, mut agent) = parent_with_agent(&f).await;
        let child = running(&f, &mut operator, "Child").await;
        operator
            .ok(
                "conn_thread_send",
                json!({"threadId":child,"message":"queued work","mode":"queue"}),
            )
            .await;
        let task = agent.ok("attach_subagent", json!({"threadId":child})).await;
        assert_eq!(task["workState"], "working", "{task}");
        let before = projection_of(&f, &child).await;
        let runs = before["runs"].as_array().unwrap();
        assert_eq!(runs.len(), 2, "{runs:?}");
        assert!(
            runs.iter()
                .all(|run| run["delegatedTaskId"] == task["taskId"])
        );
        assert!(runs.iter().any(|run| run["status"] == "running"));
        assert!(
            runs.iter()
                .any(|run| run["status"] == "queued" && run["queueHeld"] != true)
        );

        dispatch(
            &f,
            json!({"type":"thread.stop","commandId":"stop-adopted",
                "threadId":if stop_parent { &parent } else { &child }}),
        )
        .await;
        let waited = operator
            .ok(
                "conn_thread_wait",
                json!({"threadId":child,"runId":task["childRunId"],"timeoutMs":5000}),
            )
            .await;
        assert_eq!(waited["timedOut"], false, "{waited}");
        let after = projection_of(&f, &child).await;
        let runs = after["runs"].as_array().unwrap();
        assert!(runs.iter().any(|run| run["status"] == "interrupted"));
        assert!(
            runs.iter()
                .any(|run| run["status"] == "queued" && run["queueHeld"] == true)
        );
        let done = row(&f, &parent, &task["taskId"]).await;
        assert_eq!(
            done["status"], "interrupted",
            "stop_parent={stop_parent}: {done}"
        );
        assert!(done["completedAt"].is_string(), "{done}");
        // Stop revokes the parent's active caller; read the result from its next turn.
        if stop_parent {
            let stopped = operator
                .ok(
                    "conn_thread_wait",
                    json!({"threadId":parent,"timeoutMs":5000}),
                )
                .await;
            assert_eq!(stopped["timedOut"], false, "{stopped}");
            operator
                .ok(
                    "conn_thread_send",
                    json!({"threadId":parent,"message":"hang","mode":"queue"}),
                )
                .await;
            until_provider_turn(&f, &parent).await;
            agent = Client::open(&f.service, agent_of(&f, &parent)).await;
        }
        let status = agent
            .ok("task_status", json!({"taskId":task["taskId"]}))
            .await;
        assert_eq!(status["status"], "interrupted", "{status}");
        assert_eq!(status["workState"], "result_available", "{status}");
        assert_eq!(status["hasPendingChildRuns"], false, "{status}");
        f.service.config.engine.shutdown().await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn adoption_keeps_held_queue_work_bound_until_resume() {
    let f = fixture("membership-held-queue");
    let (parent, mut operator, mut agent) = parent_with_agent(&f).await;
    let child = running(&f, &mut operator, "Child").await;
    operator
        .ok(
            "conn_thread_send",
            json!({"threadId":child,"message":"queued work","mode":"queue"}),
        )
        .await;
    operator
        .ok(
            "conn_thread_send",
            json!({"threadId":child,"message":"drop this","mode":"queue"}),
        )
        .await;
    dispatch(
        &f,
        json!({"type":"thread.stop","commandId":"hold-child","threadId":child}),
    )
    .await;
    operator
        .ok(
            "conn_thread_wait",
            json!({"threadId":child,"timeoutMs":5000}),
        )
        .await;
    let queued = projection_of(&f, &child).await["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["status"] == "queued" && r["queueHeld"] == true)
        .unwrap()
        .clone();
    let task = agent.ok("attach_subagent", json!({"threadId":child})).await;
    assert_ne!(task["status"], "idle", "{task}");
    assert!(
        task["latestTerminalRunId"].is_null(),
        "old interrupted run is not adopted: {task}"
    );
    assert_eq!(task["childRunId"], queued["id"]);
    assert!(row(&f, &parent, &task["taskId"]).await["completedAt"].is_null());
    let dropped = projection_of(&f, &child).await["runs"]
        .as_array()
        .unwrap()
        .iter()
        .max_by_key(|r| r["ordinal"].as_u64())
        .unwrap()
        .clone();
    dispatch(
        &f,
        json!({"type":"run.interrupt", "commandId":"drop-held",
        "threadId":child, "runId":dropped["id"]}),
    )
    .await;
    assert!(row(&f, &parent, &task["taskId"]).await["completedAt"].is_null());
    let waiting = agent
        .ok("task_status", json!({"taskId":task["taskId"]}))
        .await;
    assert_eq!(waiting["workState"], "working", "{waiting}");
    dispatch(
        &f,
        json!({"type":"queue.resume","commandId":"resume-child","threadId":child}),
    )
    .await;
    let settled = operator
        .ok(
            "conn_thread_wait",
            json!({"threadId":child,"untilDelegatedWorkSettled":true,"timeoutMs":5000}),
        )
        .await;
    assert_eq!(settled["timedOut"], false, "{settled}");
    let done = row(&f, &parent, &task["taskId"]).await;
    assert_eq!(done["result"], "echo: queued work", "{done}");
    assert!(woken_for(&f, &parent, &task["taskId"]).await);
    f.service.config.engine.shutdown().await;
}

/// Any agent may adopt and promote, whatever the modes of the child, its former parent or its
/// descendants: membership grants no control. Controlling the child's runs is still checked.
#[tokio::test(flavor = "current_thread")]
async fn membership_ignores_modes_and_control_still_checks_them() {
    let f = fixture("membership-mode-limits");
    let (parent, mut operator, mut agent) = parent_with_agent(&f).await;
    let child = launch_as_swamp(&mut operator, "Child", "hang", "full-access", "default").await;
    until_provider_turn(&f, &child).await;
    let high = launch_as_swamp(&mut operator, "High", "hang", "full-access", "default").await;
    until_provider_turn(&f, &high).await;
    let mut high_agent = Client::open(&f.service, agent_of(&f, &high)).await;
    high_agent
        .ok("attach_subagent", json!({"threadId":child}))
        .await;
    // The narrower agent promotes a broader child away from a broader parent, then adopts it.
    let promoted = agent.ok("detach_subagent", json!({"threadId":child})).await;
    assert_eq!(promoted["previousParentThreadId"], high.as_str());
    assert_eq!(parent_of(&f, &child).await, None);
    agent.ok("attach_subagent", json!({"threadId":child})).await;
    assert_eq!(
        parent_of(&f, &child).await.as_deref(),
        Some(parent.as_str())
    );
    // Membership is no control: sending into the broader child is still refused.
    let (code, message) = agent
        .failure(
            "conn_thread_send",
            json!({"threadId":child,"message":"x","mode":"queue"}),
        )
        .await;
    assert_eq!(code, "runtime_mode_escalation_denied", "{message}");
    // A changed parent between the tool read and commit fails instead of reporting the wrong parent.
    let changed = f
        .service
        .config
        .engine
        .subagent_membership(json!({
            "type":"thread.subagent.promote","commandId":"stale-parent","threadId":child,
            "expectedParentThreadId": high
        }))
        .await;
    assert!(matches!(
        changed,
        Err(conn_engine::EngineError::Rejected(_))
    ));
    assert_eq!(
        parent_of(&f, &child).await.as_deref(),
        Some(parent.as_str())
    );
    f.service.config.engine.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn cancellation_ignores_promoted_descendants_and_rechecks_live_membership() {
    let f = fixture("membership-cancel-live");
    let (parent, _operator, mut agent) = parent_with_agent(&f).await;
    let task = agent.ok("delegate_task", json!({"task":"hang"})).await;
    let child = task["childThreadId"].as_str().unwrap();
    until_provider_turn(&f, child).await;
    let mut child_agent = Client::open(&f.service, agent_of(&f, child)).await;
    let grandchild = child_agent
        .ok("delegate_task", json!({"task":"hang"}))
        .await;
    let grandchild_id = grandchild["childThreadId"].as_str().unwrap();
    until_provider_turn(&f, grandchild_id).await;
    child_agent
        .ok("detach_subagent", json!({"threadId":grandchild_id}))
        .await;
    dispatch(&f, json!({"type":"thread.runtime-mode.set","commandId":"raise-promoted","threadId":grandchild_id,"runtimeMode":"full-access"})).await;
    // Both the tool's traversal and the transaction's traversal must skip historical rows.
    agent
        .ok("task_cancel", json!({"taskId":task["taskId"]}))
        .await;
    assert!(
        projection_of(&f, grandchild_id).await["runs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["status"] == "running")
    );
    agent.ok("detach_subagent", json!({"threadId":child})).await;
    let rejected = f.service.config.engine.cancel_delegated_task(json!({
        "commandId":"stale-cancel","parentThreadId":parent,"threadId":child,"taskId":task["taskId"],
        "modeLimit":{"runtimeMode":"auto","interactionMode":"default"}
    })).await;
    assert!(matches!(
        rejected,
        Err(conn_engine::EngineError::Rejected(_))
    ));
    f.service.config.engine.shutdown().await;
}

/// Archived and provider-native children change membership like any other thread, and keep
/// their archive state and provider ownership.
#[tokio::test(flavor = "current_thread")]
async fn archived_and_provider_native_children_change_membership_and_keep_their_state() {
    let f = fixture("membership-archived-native");
    let (parent, mut operator, mut agent) = parent_with_agent(&f).await;
    let child = idle(&mut operator, "Archived").await;
    dispatch(
        &f,
        json!({"type":"thread.archive","commandId":"archive-child","threadId":child}),
    )
    .await;
    let archived = projection_of(&f, &child).await["thread"]["archivedAt"].clone();
    assert!(archived.is_string());
    agent.ok("attach_subagent", json!({"threadId":child})).await;
    assert_eq!(
        parent_of(&f, &child).await.as_deref(),
        Some(parent.as_str())
    );
    agent.ok("detach_subagent", json!({"threadId":child})).await;
    assert_eq!(parent_of(&f, &child).await, None);
    assert_eq!(
        projection_of(&f, &child).await["thread"]["archivedAt"],
        archived
    );

    let child = idle(&mut operator, "Native").await;
    let db = rusqlite::Connection::open(f.dir.join("engine.sqlite")).unwrap();
    db.execute("UPDATE threads SET thread = json_set(thread, '$.creationSource', 'provider') WHERE id = ?1", [&child]).unwrap();
    agent.ok("attach_subagent", json!({"threadId":child})).await;
    agent.ok("detach_subagent", json!({"threadId":child})).await;
    assert_eq!(parent_of(&f, &child).await, None);
    assert_eq!(
        projection_of(&f, &child).await["thread"]["creationSource"],
        "provider"
    );
    f.service.config.engine.shutdown().await;
}

/// A delayed retry of an adoption that already took effect replays its receipt and changes
/// nothing: once the child was promoted since, its live credential keeps main-thread access.
#[tokio::test(flavor = "current_thread")]
async fn a_replayed_adoption_after_a_promote_leaves_main_thread_access() {
    let host = Arc::new(super::shared_runtime::CredentialHost::default());
    let fake = FakeProvider::new("claudeAgent");
    let servers = fake.mcp_servers.clone();
    let f = fixture_full(
        "membership-replay-credential",
        Some(host.clone()),
        fake,
        None,
    );
    host.0.set(f.service.clone()).ok().unwrap();
    let (_parent, mut operator, mut agent) = parent_with_agent(&f).await;
    let child = running(&f, &mut operator, "Worker").await;
    let token = crate::lock(&servers)[0].headers[0]
        .1
        .strip_prefix("Bearer ")
        .unwrap()
        .to_owned();
    let caller = || f.service.resolve_thread_token(&token).unwrap();
    let adopt = json!({"threadId": child, "clientRequestId": "adopt-once"});

    agent.ok("attach_subagent", adopt.clone()).await;
    assert!(caller().subagent && !caller().device);
    agent
        .ok("detach_subagent", json!({"threadId": child}))
        .await;
    assert!(!caller().subagent && caller().device);

    // The replay keeps the promote: the retry fails and the token keeps its access.
    let (code, _) = agent.failure("attach_subagent", adopt).await;
    assert_eq!(code, "orchestration_error");
    assert_eq!(parent_of(&f, &child).await, None);
    let kept = caller();
    assert!(!kept.subagent && kept.device, "{kept:?}");
    f.service.config.engine.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn adoption_fails_closed_when_the_ancestor_walk_reaches_its_limit() {
    let f = fixture("membership-depth-limit");
    let (parent, mut operator, mut agent) = parent_with_agent(&f).await;
    let child = idle(&mut operator, "Ancestor").await;
    // An imported ancestry chain deeper than the bounded walk, ending at the proposed child.
    let mut template = projection_of(&f, &child).await["thread"].clone();
    let mut db = rusqlite::Connection::open(f.dir.join("engine.sqlite")).unwrap();
    let tx = db.transaction().unwrap();
    for i in 0..256 {
        let id = format!("deep-{i}");
        template["id"] = json!(id);
        template["lineage"]["relationshipToParent"] = json!("subagent");
        template["lineage"]["parentThreadId"] = if i == 255 {
            json!(child)
        } else {
            json!(format!("deep-{}", i + 1))
        };
        tx.execute(
            "INSERT INTO threads (id, project_id, activity_at, thread) VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params![
                id,
                template["projectId"].as_str().unwrap(),
                "2026-12-03T00:00:00Z",
                template.to_string()
            ],
        )
        .unwrap();
    }
    tx.execute("UPDATE threads SET thread = json_set(thread, '$.lineage.relationshipToParent', 'subagent', '$.lineage.parentThreadId', 'deep-0') WHERE id = ?1", [&parent]).unwrap();
    tx.commit().unwrap();
    let (code, message) = agent
        .failure("attach_subagent", json!({"threadId":child}))
        .await;
    assert_eq!(code, "invalid_request", "{message}");
    assert!(message.contains("too deep"), "{message}");
    assert_eq!(parent_of(&f, &child).await, None);
    f.service.config.engine.shutdown().await;
}

/// A child whose task row in its parent is the provider's keeps that row when it is promoted
/// and adopted again: the provider still owns it.
#[tokio::test(flavor = "current_thread")]
async fn a_provider_native_child_keeps_its_providers_task_row() {
    let f = fixture("membership-native-origin");
    let (parent, _operator, mut agent) = parent_with_agent(&f).await;
    let task = agent
        .ok("delegate_task", json!({"task":"hello","mode":"wait"}))
        .await;
    let child = task["childThreadId"].as_str().unwrap();
    let db = rusqlite::Connection::open(f.dir.join("engine.sqlite")).unwrap();
    db.execute("UPDATE entities SET body = json_set(body, '$.origin', 'provider_native') WHERE thread_id = ?1 AND kind = 'subagents' AND id = ?2", rusqlite::params![parent, task["taskId"].as_str().unwrap()]).unwrap();
    let native = row(&f, &parent, &task["taskId"]).await;
    agent.ok("detach_subagent", json!({"threadId":child})).await;
    assert_eq!(parent_of(&f, child).await, None);
    agent.ok("attach_subagent", json!({"threadId":child})).await;
    assert_eq!(parent_of(&f, child).await.as_deref(), Some(parent.as_str()));
    let kept = row(&f, &parent, &task["taskId"]).await;
    assert_eq!(kept["origin"], "provider_native");
    for key in ["status", "result", "completedAt", "completionDelivery"] {
        assert_eq!(kept[key], native[key], "{key}: {kept}");
    }
    f.service.config.engine.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn adopting_a_monitor_only_turn_is_idle_and_does_not_owe_a_result() {
    let f = fixture("membership-monitor-only");
    let (parent, mut operator, mut agent) = parent_with_agent(&f).await;
    let child = idle(&mut operator, "Monitored").await;
    dispatch(&f, monitor_update(&child, "monitor-adopt", "hang")).await;
    until_provider_turn(&f, &child).await;
    let task = agent.ok("attach_subagent", json!({"threadId":child})).await;
    assert_eq!(task["status"], "idle", "{task}");
    assert!(task["childRunId"].is_null());
    assert!(task.get("next").is_none());
    finish(&mut operator, &child).await;
    assert!(!woken_for(&f, &parent, &task["taskId"]).await);
    assert_eq!(row(&f, &parent, &task["taskId"]).await["status"], "idle");
    f.service.config.engine.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn a_promoted_delegates_new_main_runs_do_not_change_its_task_history() {
    let f = fixture("membership-detached-history");
    let (_parent, mut operator, mut agent) = parent_with_agent(&f).await;
    let task = agent
        .ok("delegate_task", json!({"task":"original","mode":"wait"}))
        .await;
    let child = task["childThreadId"].as_str().unwrap();
    agent.ok("detach_subagent", json!({"threadId":child})).await;
    operator
        .ok(
            "conn_thread_send",
            json!({"threadId":child,"message":"hang"}),
        )
        .await;
    until_provider_turn(&f, child).await;
    let running = agent
        .ok("task_status", json!({"taskId":task["taskId"]}))
        .await;
    assert_eq!(running["hasPendingChildRuns"], false, "{running}");
    finish(&mut operator, child).await;
    let history = agent
        .ok("task_status", json!({"taskId":task["taskId"]}))
        .await;
    for key in [
        "childRunId",
        "latestTerminalRunId",
        "latestTerminalStatus",
        "summary",
        "model",
        "options",
    ] {
        assert_eq!(history[key], task[key], "{key}: {history}");
    }
    f.service.config.engine.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn forks_and_side_chats_follow_roots_and_participate_in_cycle_checks() {
    let f = fixture("membership-fork-lineage");
    let (parent, mut operator, mut agent) = parent_with_agent(&f).await;
    let child = running(&f, &mut operator, "Source").await;
    let fork = running(&f, &mut operator, "Fork").await;
    let side = idle(&mut operator, "Side chat").await;
    let db = rusqlite::Connection::open(f.dir.join("engine.sqlite")).unwrap();
    for (id, up, relation) in [(&fork, &child, "fork"), (&side, &fork, "side_chat")] {
        db.execute("UPDATE threads SET thread = json_set(thread, '$.lineage.parentThreadId', ?2, '$.lineage.relationshipToParent', ?3, '$.lineage.rootThreadId', ?4) WHERE id = ?1", rusqlite::params![id, up, relation, child]).unwrap();
    }
    let mut fork_agent = Client::open(&f.service, agent_of(&f, &fork)).await;
    let (code, message) = fork_agent
        .failure("attach_subagent", json!({"threadId":child}))
        .await;
    assert_eq!(code, "invalid_request", "{message}");
    assert!(message.contains("ancestor"), "{message}");
    agent.ok("attach_subagent", json!({"threadId":child})).await;
    for id in [&child, &fork, &side] {
        assert_eq!(
            projection_of(&f, id).await["thread"]["lineage"]["rootThreadId"],
            parent
        );
    }
    agent.ok("detach_subagent", json!({"threadId":child})).await;
    for id in [&child, &fork, &side] {
        assert_eq!(
            projection_of(&f, id).await["thread"]["lineage"]["rootThreadId"],
            child
        );
    }
    // A broader descendant does not block membership.
    dispatch(&f, json!({"type":"thread.runtime-mode.set","commandId":"raise-fork","threadId":fork,"runtimeMode":"full-access"})).await;
    agent.ok("attach_subagent", json!({"threadId":child})).await;
    assert_eq!(
        parent_of(&f, &child).await.as_deref(),
        Some(parent.as_str())
    );
    f.service.config.engine.shutdown().await;
}

/// Preparation has no startedAt. A direct Stop or preparation failure still closes the
/// adopted task, without waiting on its held queue or mistaking a dropped queued run for work.
#[tokio::test(flavor = "current_thread")]
async fn an_adopted_preparation_ends_with_held_queue_work() {
    for failure in [false, true] {
        let f = fixture("membership-preparation-end");
        let (parent, mut operator, mut agent) = parent_with_agent(&f).await;
        let child = idle(&mut operator, "Preparing").await;
        dispatch(
            &f,
            json!({
                "type":"message.dispatch", "commandId":"prepare", "threadId":child,
                "messageId":"message:prepare", "text":"work", "attachments":[],
                "dispatchMode":{"type":"defer_start", "workspaceStrategy":{
                    "type":"worktree", "baseRef":"HEAD", "startFromOrigin":false
                }}, "createdBy":"user", "creationSource":"web"
            }),
        )
        .await;
        for text in ["held work", "dropped work"] {
            operator
                .ok(
                    "conn_thread_send",
                    json!({"threadId":child,"message":text,"mode":"queue"}),
                )
                .await;
        }
        let task = agent.ok("attach_subagent", json!({"threadId":child})).await;
        let before = projection_of(&f, &child).await;
        let runs = before["runs"].as_array().unwrap();
        let preparing = runs.iter().find(|r| r["status"] == "preparing").unwrap();
        assert!(preparing["startedAt"].is_null());
        let dropped = runs.iter().max_by_key(|r| r["ordinal"].as_u64()).unwrap();
        dispatch(
            &f,
            json!({"type":"run.interrupt", "commandId":"drop-queued",
            "threadId":child, "runId":dropped["id"]}),
        )
        .await;
        // Cancelling a queued turn must not publish a result for the active preparation.
        assert!(row(&f, &parent, &task["taskId"]).await["completedAt"].is_null());
        if failure {
            let db = rusqlite::Connection::open(f.dir.join("engine.sqlite")).unwrap();
            db.execute("UPDATE entities SET body = json_set(body, '$.queueHeld', json('true')) WHERE thread_id = ?1 AND kind = 'runs' AND json_extract(body, '$.status') = 'queued'", [&child]).unwrap();
            drop(db);
            dispatch(&f, json!({"type":"prepared-run.fail", "commandId":"fail-prepare",
                "threadId":child, "runId":preparing["id"],
                "failure":{"class":"validation_error", "message":"Setup failed", "code":null, "retryable":false}
            })).await;
        } else {
            dispatch(
                &f,
                json!({"type":"thread.stop", "commandId":"stop-prepare", "threadId":child}),
            )
            .await;
        }
        let expected = if failure { "failed" } else { "interrupted" };
        let after = projection_of(&f, &child).await;
        assert!(
            after["runs"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["status"] == "queued" && r["queueHeld"] == true)
        );
        let done = row(&f, &parent, &task["taskId"]).await;
        assert_eq!(done["status"], expected, "{done}");
        assert!(done["completedAt"].is_string(), "{done}");
        let status = agent
            .ok("task_status", json!({"taskId":task["taskId"]}))
            .await;
        assert_eq!(status["workState"], "result_available", "{status}");
        assert_eq!(status["hasPendingChildRuns"], false, "{status}");
        assert_eq!(status["status"], expected, "{status}");
        f.service.config.engine.shutdown().await;
    }
}
