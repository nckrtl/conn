//! Subagent membership on this server: adopt a thread as a subagent of another thread, and
//! promote a subagent back to a main thread, any number of times.
//!
//! The child's lineage is its current membership: `relationshipToParent: "subagent"`,
//! `parentThreadId`, and `subagentTaskId`, the parent's task row that its runs report to.
//! `membershipChangedAt` marks a lineage an adopt or promote wrote, so clients trust it over
//! the parent's history; a child without it may still be listed from that history. The
//! parent's `subagents` rows, nodes and turn items are task history: they stay when the child
//! leaves, closed so they never wake the parent. Clients list a thread's subagents by the
//! children whose lineage names it, so a promoted child leaves the panel and returns to the main
//! list. A child in a linked environment keeps its membership there (`delegatedFrom`); this
//! module refuses those for now.

use serde_json::{Value, json};

use crate::commands::{self, CommandError, Effect, Outcome};
use crate::families::{self, TERMINAL};
use crate::store::{Draft, StoreResult, Tx};

/// The longest ancestor chain the cycle check walks.
const MAX_DEPTH: usize = 256;

fn reject<T>(message: impl Into<String>) -> Result<T, CommandError> {
    Err(CommandError::Rejected(message.into()))
}

fn current_parent(thread: &Value) -> Option<&str> {
    (thread["lineage"]["relationshipToParent"] == "subagent")
        .then(|| thread["lineage"]["parentThreadId"].as_str())
        .flatten()
}

/// Membership changes must validate the current rows in the same transaction as the write.
fn validate_child(tx: &Tx<'_>, child: &Value) -> Result<(), CommandError> {
    if !child["deletedAt"].is_null() || !child["archivedAt"].is_null() {
        return reject("An archived or deleted thread cannot change subagent membership.");
    }
    let native_row = if let Some(parent) = current_parent(child) {
        tx.entities(parent, "subagents")?
            .iter()
            .any(|row| row["childThreadId"] == child["id"] && row["origin"] == "provider_native")
    } else {
        false
    };
    if child["creationSource"] == "provider" || child["origin"] == "provider_native" || native_row {
        return reject("Provider-native subagents cannot change membership.");
    }
    Ok(())
}

fn check_limits(
    tx: &Tx<'_>,
    c: &Value,
    child: &Value,
    parent: Option<&str>,
) -> Result<(), CommandError> {
    let previous = current_parent(child);
    if c.get("expectedParentThreadId").is_some() && c["expectedParentThreadId"].as_str() != previous
    {
        return reject("The child's parent changed; retry the membership change.");
    }
    let caller = c["callerThreadId"]
        .as_str()
        .map(|id| tx.thread(id))
        .transpose()?
        .flatten();
    for limit in [Some(&c["modeLimit"]), caller.as_ref()]
        .into_iter()
        .flatten()
    {
        for id in [child["id"].as_str(), parent, previous]
            .into_iter()
            .flatten()
        {
            if let Some(refusal) = families::thread_mode_refusal(tx, id, limit)? {
                return reject(refusal);
            }
        }
        let mut pending = vec![child["id"].as_str().unwrap_or_default().to_owned()];
        let mut seen = std::collections::HashSet::new();
        while let Some(id) = pending.pop() {
            if !seen.insert(id.clone()) {
                continue;
            }
            if let Some(refusal) = families::thread_mode_refusal(tx, &id, limit)? {
                return reject(refusal);
            }
            for descendant in tx.threads_where("lineage.parentThreadId", &id)? {
                if let Some(id) = descendant["id"].as_str() {
                    pending.push(id.to_owned());
                }
            }
        }
    }
    Ok(())
}

/// Roots follow current membership, including descendants; historical task rows are ignored.
fn update_roots(tx: &mut Tx<'_>, child: &str, root: &str) -> Result<(), CommandError> {
    let mut pending = vec![child.to_owned()];
    let mut seen = std::collections::HashSet::new();
    while let Some(id) = pending.pop() {
        if !seen.insert(id.clone()) {
            continue;
        }
        for thread in tx.threads_where("lineage.parentThreadId", &id)? {
            if let Some(child) = thread["id"].as_str() {
                pending.push(child.to_owned());
            }
        }
        commands::patch_thread(tx, &id, "thread.metadata-updated", true, |thread, _| {
            thread["lineage"]["rootThreadId"] = json!(root);
        })?;
    }
    Ok(())
}

/// `thread.subagent.adopt` (internal): `threadId` becomes a subagent of `parentThreadId`. A
/// child of another parent here moves. A retry, or adopting a current subagent, changes nothing.
pub(crate) fn adopt(tx: &mut Tx<'_>, c: Value) -> Outcome {
    let command_id = c["commandId"].as_str().unwrap_or_default().to_owned();
    let child_id = c["threadId"].as_str().unwrap_or_default().to_owned();
    let parent_id = c["parentThreadId"].as_str().unwrap_or_default().to_owned();
    if child_id.is_empty() || parent_id.is_empty() {
        return reject("Adopting a subagent needs threadId and parentThreadId.");
    }
    if child_id == parent_id {
        return reject("A thread cannot be its own subagent.");
    }
    let child = commands::live_thread(tx, &child_id)?;
    let parent = commands::live_thread(tx, &parent_id)?;
    validate_child(tx, &child)?;
    check_limits(tx, &c, &child, Some(&parent_id))?;
    let root = parent["lineage"]["rootThreadId"]
        .as_str()
        .unwrap_or(&parent_id)
        .to_owned();
    if !parent["deletedAt"].is_null() || !parent["archivedAt"].is_null() {
        return reject(format!("Thread {parent_id} is archived or deleted."));
    }
    if child["lineage"]["sideChat"] == true {
        return reject(format!(
            "Thread {child_id} is a side chat; it cannot become a subagent."
        ));
    }
    if child["delegatedFrom"].is_object() {
        return reject(format!(
            "Thread {child_id} is a subagent of a thread in a linked environment; adopt it there first."
        ));
    }
    if current_parent(&child) == Some(parent_id.as_str()) {
        return Ok(vec![]);
    }
    // Adopting an ancestor would make the parent its own descendant.
    let mut seen = vec![parent_id.clone()];
    let mut at = parent;
    while let Some(up) = at["lineage"]["parentThreadId"].as_str().map(str::to_owned) {
        if up == child_id {
            return reject(format!(
                "Thread {child_id} is an ancestor of {parent_id}; adopting it would make a cycle."
            ));
        }
        if seen.contains(&up) || seen.len() >= MAX_DEPTH {
            return reject("Cannot verify ancestry: the parent chain is cyclic or too deep.");
        }
        seen.push(up.clone());
        match tx.thread(&up)? {
            Some(thread) => at = thread,
            None => return reject("Cannot verify ancestry: an ancestor is missing."),
        }
    }

    let mut effects = vec![];
    if let Some(old) = current_parent(&child).map(str::to_owned) {
        effects.extend(detach(
            tx,
            &child_id,
            &old,
            "Moved to another parent thread.",
        )?);
    }

    let task_id = families::task_node_id(&command_id);
    let now = tx.now().to_owned();
    let runs = tx.entities(&child_id, "runs")?;
    let monitor = crate::monitor_runs(&tx.entities(&child_id, "messages")?);
    // Held runs still belong to this adoption. Finished turns with outstanding child or
    // background work must also stay wired until that work returns.
    let subagents = tx.entities(&child_id, "subagents")?;
    let background: Vec<Value> = tx
        .entities(&child_id, "providerThreads")?
        .iter()
        .flat_map(|thread| {
            thread["pendingBackgroundTasks"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        })
        .collect();
    let live: Vec<Value> = runs
        .iter()
        .filter(|run| !monitor.contains(&run["id"]))
        .filter(|run| {
            commands::is_live(run)
                || subagents.iter().any(|task| {
                    task["runId"] == run["id"] && families::subagent_holds_completion(task)
                })
                || background.iter().any(|task| {
                    task["runId"] == run["id"] && families::background_holds_completion(task)
                })
        })
        .cloned()
        .collect();
    // A task in progress reports the child's current work; an idle child's later runs report
    // as follow-up tasks of this one, as a finished delegated task's do.
    let status = if live.is_empty() {
        "idle"
    } else if live.iter().all(|run| run["status"] == "queued") {
        "pending"
    } else {
        "running"
    };
    // The parent's run that owns the record: its active run, else the latest one that ran.
    let owner = match commands::active_run(tx, &parent_id)? {
        Some(run) => Some(run),
        None => families::follow_up_owner_run(tx, &parent_id)?,
    }
    .filter(|run| run["rootNodeId"].is_string());
    let owner_id = owner.as_ref().map(|run| run["id"].clone());
    let parent_node = owner
        .as_ref()
        .map_or_else(|| json!(task_id), |run| run["rootNodeId"].clone());
    let model = commands::normalize_model_selection(&child["modelSelection"]);
    let instance = child["providerInstanceId"]
        .as_str()
        .or(model["instanceId"].as_str())
        .unwrap_or("unknown")
        .to_owned();
    let title = c["title"]
        .as_str()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .or(child["title"].as_str())
        .map(str::to_owned);
    let prompt = c["task"]
        .as_str()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map_or_else(
            || {
                format!(
                    "Adopted thread: {}",
                    families::child_title(title.as_deref(), "", "Thread")
                )
            },
            str::to_owned,
        );
    let idle = status == "idle";
    let row = json!({
        "id": task_id, "threadId": parent_id, "runId": owner_id.clone().unwrap_or(Value::Null),
        "parentNodeId": parent_node, "origin": "app_owned", "createdBy": "agent",
        "driver": instance, "providerInstanceId": instance, "providerThreadId": null,
        "childThreadId": child_id, "nativeTaskRef": null, "prompt": prompt, "title": title,
        "model": model["model"], "modelSelection": model, "status": status,
        "completionWake": "always",
        "completionDelivery": {"state": if idle { "disposed" } else { "pending" }, "observedByRunId": null},
        "result": null, "startedAt": now, "adoptedAt": now,
        "completedAt": if idle { json!(now) } else { Value::Null }, "updatedAt": now,
    });
    let run_ref = owner_id.as_ref().and_then(Value::as_str).map(str::to_owned);
    let draft = |event_type, payload| {
        Draft::new(&parent_id, event_type, payload)
            .run(run_ref.as_deref())
            .node(Some(&task_id))
            .command(Some(&command_id))
            .without_instance()
    };
    if let Some(owner) = &owner {
        tx.append(draft(
            "node.updated",
            json!({
                "id": task_id, "threadId": parent_id, "runId": owner["id"],
                "parentNodeId": owner["rootNodeId"], "rootNodeId": owner["rootNodeId"],
                "kind": "subagent", "status": status, "countsForRun": false,
                "providerThreadId": null, "providerTurnId": null, "nativeItemRef": null,
                "runtimeRequestId": null, "checkpointScopeId": null, "startedAt": now,
                "completedAt": row["completedAt"],
            }),
        ))?;
    }
    tx.append(draft("subagent.updated", row.clone()))?;
    if let Some(owner) = &owner {
        tx.append(draft(
            "turn-item.updated",
            json!({
                "id": format!("turn-item:delegated-task:{command_id}"), "threadId": parent_id,
                "runId": owner["id"], "nodeId": task_id,
                "providerThreadId": owner["providerThreadId"], "providerTurnId": null,
                "nativeItemRef": null, "parentItemId": null, "ordinal": 0, "status": status,
                "title": row["title"], "startedAt": now, "completedAt": row["completedAt"],
                "updatedAt": now, "type": "subagent", "subagentId": task_id,
                "origin": "app_owned", "driver": row["driver"],
                "providerInstanceId": row["providerInstanceId"], "childThreadId": child_id,
                "prompt": row["prompt"], "result": null,
            }),
        ))?;
    }
    // The child's work in progress reports to this task now, whichever task it ran for.
    for mut run in live {
        if run["delegatedTaskId"] == task_id.as_str() {
            continue;
        }
        let run_id = run["id"].as_str().unwrap_or_default().to_owned();
        run["delegatedTaskId"] = json!(task_id);
        tx.append(
            Draft::new(&child_id, "run.updated", run)
                .run(Some(&run_id))
                .command(Some(&command_id)),
        )?;
    }
    commands::patch_thread(
        tx,
        &child_id,
        "thread.metadata-updated",
        true,
        |thread, now| {
            thread["lineage"]["membershipChangedAt"] = json!(now);
            thread["lineage"]["parentThreadId"] = json!(parent_id);
            thread["lineage"]["relationshipToParent"] = json!("subagent");
            thread["lineage"]["subagentTaskId"] = json!(task_id);
        },
    )?;
    update_roots(tx, &child_id, &root)?;
    // A question the child already waits on reaches its new parent.
    if !idle {
        effects.extend(families::wake_for_task_questions(tx, &parent_id, &row)?);
    }
    Ok(effects)
}

/// `thread.subagent.promote` (internal): `threadId` leaves its parent and becomes a main thread.
/// Its work goes on; its parent stops tracking it. With `parentThreadId`, only a subagent of that
/// parent is promoted. A thread that is no subagent already changes nothing.
pub(crate) fn promote(tx: &mut Tx<'_>, c: Value) -> Outcome {
    let child_id = c["threadId"].as_str().unwrap_or_default().to_owned();
    let child = commands::live_thread(tx, &child_id)?;
    validate_child(tx, &child)?;
    check_limits(tx, &c, &child, None)?;
    if child["lineage"]["sideChat"] == true {
        return reject(format!(
            "Thread {child_id} is a side chat; it cannot become a main thread."
        ));
    }
    let Some(parent_id) = current_parent(&child).map(str::to_owned) else {
        if child["delegatedFrom"].is_object() {
            return reject(format!(
                "Thread {child_id} is a subagent of a thread in a linked environment; promote it there."
            ));
        }
        return Ok(vec![]);
    };
    if let Some(expected) = c["parentThreadId"].as_str()
        && expected != parent_id
    {
        return reject(format!(
            "Thread {child_id} is a subagent of {parent_id}, not of {expected}."
        ));
    }
    let effects = detach(tx, &child_id, &parent_id, "Promoted to a main thread.")?;
    commands::patch_thread(
        tx,
        &child_id,
        "thread.metadata-updated",
        true,
        |thread, now| {
            thread["lineage"]["membershipChangedAt"] = json!(now);
            thread["lineage"]["parentThreadId"] = Value::Null;
            thread["lineage"]["relationshipToParent"] = Value::Null;
            if let Some(lineage) = thread["lineage"].as_object_mut() {
                lineage.remove("subagentTaskId");
            }
        },
    )?;
    update_roots(tx, &child_id, &child_id)?;
    Ok(effects)
}

/// `child_id` leaves `parent_id`: each open task of it there ends `interrupted` with `note`, no
/// finished task still owes a wake, and the parent's queued wakes for it are cancelled. The
/// child's runs are not touched. The caller rewrites the child's lineage in the same write, so
/// a run that ends later finds no parent to wake.
fn detach(
    tx: &mut Tx<'_>,
    child_id: &str,
    parent_id: &str,
    note: &str,
) -> StoreResult<Vec<Effect>> {
    let now = tx.now().to_owned();
    let mut task_ids: Vec<Value> = vec![];
    let last_run = tx
        .entities(child_id, "runs")?
        .iter()
        .filter_map(|run| run["ordinal"].as_u64())
        .max()
        .unwrap_or(0);
    for mut row in tx.entities(parent_id, "subagents")? {
        if row["origin"] != "app_owned"
            || row["childThreadId"] != child_id
            || row["remoteChild"].is_object()
        {
            continue;
        }
        task_ids.push(row["id"].clone());
        let open = row["completedAt"].is_null();
        let owes_wake = matches!(
            row["completionDelivery"]["state"].as_str(),
            Some("pending" | "claimed")
        );
        if !open && !owes_wake && row["detachedAt"].is_string() {
            continue;
        }
        row["detachedAt"] = json!(now);
        row["detachedRunOrdinal"] = json!(last_run);
        let node_id = row["id"].as_str().unwrap_or_default().to_owned();
        let run = row["runId"].as_str().map(str::to_owned);
        row["completionDelivery"] = json!({
            "state": "disposed",
            "observedByRunId": row["completionDelivery"]["observedByRunId"].clone(),
        });
        row["updatedAt"] = json!(now);
        if open {
            row["status"] = json!("interrupted");
            row["result"] = json!(format!("{note} Its work continues there."));
            row["completedAt"] = json!(now);
        }
        let draft = |event_type, payload| {
            Draft::new(parent_id, event_type, payload)
                .run(run.as_deref())
                .node(Some(&node_id))
                .without_instance()
        };
        tx.append(draft("subagent.updated", row.clone()))?;
        if !open {
            continue;
        }
        if let Some(mut node) = tx.entity(parent_id, "nodes", &node_id)? {
            node["status"] = row["status"].clone();
            node["completedAt"] = json!(now);
            tx.append(draft("node.updated", node))?;
        }
        let item_id = format!("turn-item:{}", node_id.replacen("node:", "", 1));
        if let Some(mut item) = tx.entity(parent_id, "turnItems", &item_id)?
            && !TERMINAL.contains(&item["status"].as_str().unwrap_or_default())
        {
            item["status"] = row["status"].clone();
            item["result"] = row["result"].clone();
            item["completedAt"] = json!(now);
            item["updatedAt"] = json!(now);
            tx.append(draft("turn-item.updated", item))?;
        }
    }
    // A queued wake for this child only: a finished task's result, or one of its questions.
    let mut effects = vec![];
    for run in tx.entities_where(parent_id, "runs", "status", "queued")? {
        let Some(message) = run["userMessageId"]
            .as_str()
            .map(|id| tx.entity(parent_id, "messages", id))
            .transpose()?
            .flatten()
        else {
            continue;
        };
        let completion_for_child = message["delegatedCompletion"]["taskIds"]
            .as_array()
            .is_some_and(|ids| !ids.is_empty() && ids.iter().all(|id| task_ids.contains(id)));
        let question_for_child = message["notification"]["source"]["kind"] == "delegated_task"
            && message["notification"]["source"]["childThreadId"] == child_id;
        if completion_for_child || question_for_child {
            effects.extend(families::cancel_wake_run(tx, parent_id, &run)?);
        }
    }
    // A parent that is itself a delegated child may have waited only on this one.
    effects.extend(families::finalize_tasks(tx, parent_id)?);
    Ok(effects)
}
