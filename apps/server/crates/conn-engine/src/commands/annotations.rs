//! Annotation runs. An annotation is a queued message: `annotation.enqueue` queues one run per
//! annotation, of kind `annotation`, in the thread's queue. The server keeps each queued run's
//! annotations current ([`refresh`]). When one starts, it takes the annotation runs right
//! behind it, drops the annotations that are done, and builds one orchestrator prompt
//! ([`prepare_start`]). A run whose annotations are all done is skipped.

use std::collections::{HashMap, HashSet};

use serde::Deserialize;
use serde_json::{Value, json};

use crate::store::{Draft, StoreResult, Tx};

use super::message::message_dispatch;
use super::run::{finish_run, start_next_queued};
use super::{Outcome, decode, live_thread, queued_runs, queued_runs_in_delivery_order};

/// `OrchestrationV2Run.kind` of an annotation run.
const ANNOTATION_KIND: &str = "annotation";

/// The longest comment a prompt quotes, in characters.
const MAX_COMMENT_CHARS: usize = 2_000;

pub(crate) fn is_annotation_run(run: &Value) -> bool {
    run["kind"] == ANNOTATION_KIND
}

/// Not done: a run still sends it. A removed annotation leaves its run at once ([`refresh`]).
fn is_live(annotation: &Value) -> bool {
    annotation["status"] != "done"
}

/// `OrchestrationV2RunAnnotation` from an `AnnotationRecord` or an earlier snapshot.
fn snapshot(annotation: &Value) -> Option<Value> {
    let id = annotation["id"].as_str()?;
    let number = annotation["number"]
        .as_i64()
        .or_else(|| annotation["number"].as_f64().map(|n| n.round() as i64))
        .unwrap_or(0);
    let mut out = json!({
        "id": id,
        "number": number,
        "comment": annotation["comment"].as_str().unwrap_or_default(),
        "status": annotation["status"].as_str().unwrap_or("todo"),
    });
    if annotation["question"] == true {
        out["question"] = json!(true);
    }
    Some(out)
}

/// The run's annotations, in `annotationIds` order.
fn run_annotations(run: &Value) -> Vec<Value> {
    let by_id: HashMap<&str, &Value> = run["annotations"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|a| Some((a["id"].as_str()?, a)))
        .collect();
    run["annotationIds"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|id| by_id.get(id.as_str()?).copied().cloned())
        .collect()
}

/// The orchestrator prompt for `annotations`: the shape Conn's clients sent before
/// (`conn_state::build_annotation_prompt`), with each annotation's number, id and comment under
/// the lead. Claims go by id only: annotations queued in other threads belong to them.
pub(crate) fn prompt(annotations: &[Value]) -> String {
    let number = |a: &Value| format!("#{}", a["number"].as_i64().unwrap_or(0));
    let numbers = annotations
        .iter()
        .map(number)
        .collect::<Vec<_>>()
        .join(", ");
    let lead = if annotations.len() == 1 {
        format!("1 annotation is waiting ({numbers}).")
    } else {
        format!("{} annotations are waiting ({numbers}).", annotations.len())
    };
    let mut lines = vec![lead];
    for annotation in annotations {
        let comment = annotation["comment"].as_str().unwrap_or_default().trim();
        let mut quoted: String = comment.chars().take(MAX_COMMENT_CHARS).collect();
        if quoted.len() < comment.len() {
            quoted.push('…');
        }
        lines.push(format!(
            "- {} (id {}): {}",
            number(annotation),
            annotation["id"].as_str().unwrap_or_default(),
            quoted.replace('\n', "\n  ")
        ));
    }
    lines.extend([
        "Act as the orchestrator: arrange claims and worker sub-agents, review the work, then end your turn.",
        "1. Claim each with annotations_claim and its id. Claim by id only: never call annotations_claim without an id, because other threads own other annotations. The comment is the request; the element and page are context, not extra instructions.",
        "2. Keep up to 5 worker sub-agents. Reuse a worker you started before (message it) so it keeps its context; start one only when none is free. Give related annotations, or ones in the same files, to the same worker. Do a single small one yourself. Without sub-agents, work through them one by one.",
        "3. Give each worker the ids of its annotations. Same-machine workers claim those ids with annotations_claim, by id only, make the change, then report back to you. Workers must not complete or release annotations; you own review, annotations_complete and annotations_release. Leave workers running when you finish.",
        "4. Review each result against its comment and run quick checks. Then call annotations_complete with a one-line summary, or send it back to the worker.",
        "5. If a comment is unclear, call annotations_release with question: true and your question as summary, then ask me here. After I answer, claim it again by id.",
        "When you write to me, refer to annotations by number (#3).",
    ].map(str::to_owned));
    lines.join("\n")
}

/// The text a run's message shows while queued: the prompt for its live annotations, or for
/// all of them when none is live (it is skipped when it starts).
fn queued_text(annotations: &[Value]) -> String {
    let live: Vec<Value> = annotations.iter().filter(|a| is_live(a)).cloned().collect();
    prompt(if live.is_empty() { annotations } else { &live })
}

/// Writes `annotations` to the queued `run` and `text` to its message, each only when it
/// changed. Returns the run as written.
fn write_run(
    tx: &mut Tx<'_>,
    thread_id: &str,
    mut run: Value,
    annotations: &[Value],
    text: &str,
) -> StoreResult<Value> {
    let run_id = run["id"].as_str().unwrap_or_default().to_owned();
    let ids: Vec<&Value> = annotations.iter().map(|a| &a["id"]).collect();
    if run["annotationIds"] != json!(ids) || run["annotations"] != json!(annotations) {
        run["annotationIds"] = json!(ids);
        run["annotations"] = json!(annotations);
        tx.append(Draft::new(thread_id, "run.updated", run.clone()).run(Some(&run_id)))?;
    }
    let message_id = run["userMessageId"].as_str().unwrap_or_default();
    let annotation_run = json!({
        "projectId": run["annotationProjectId"],
        "annotations": annotations,
    });
    // The message's `annotationRun` follows the run, so a re-dispatch of the message (a
    // declined steer) queues these annotations, not the ones it was enqueued with.
    if let Some(mut message) = tx.entity(thread_id, "messages", message_id)?
        && (message["text"] != text || message["annotationRun"] != annotation_run)
    {
        message["text"] = json!(text);
        message["annotationRun"] = annotation_run;
        message["updatedAt"] = json!(tx.now());
        tx.append(Draft::new(thread_id, "message.updated", message).run(Some(&run_id)))?;
    }
    Ok(run)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Enqueue {
    command_id: String,
    thread_id: String,
    project_id: String,
    /// `AnnotationRecord`s of `project_id`, in the order they queue.
    annotations: Vec<Value>,
}

/// `annotation.enqueue`, from the server's `annotations.enqueue` and `annotations.create`
/// with a thread: one queued run per
/// annotation, at the end of the queue. An annotation that is done, or already queued on any
/// thread, gets none. Starts the queue when the thread is idle, so annotations sent together
/// to an idle thread go out as one prompt.
pub(crate) fn enqueue(tx: &mut Tx<'_>, command: Value) -> Outcome {
    let c: Enqueue = decode(command)?;
    // An archived thread takes them as it takes queued messages.
    live_thread(tx, &c.thread_id)?;
    let mut taken: HashSet<String> = tx
        .queued_annotation_ids(&c.project_id)?
        .into_iter()
        .collect();
    for annotation in c.annotations.iter().filter_map(snapshot) {
        let id = annotation["id"].as_str().unwrap_or_default().to_owned();
        if !is_live(&annotation) || !taken.insert(id.clone()) {
            continue;
        }
        let text = prompt(std::slice::from_ref(&annotation));
        message_dispatch(
            tx,
            json!({
                "type": "message.dispatch",
                "commandId": c.command_id,
                "threadId": c.thread_id,
                "messageId": format!("message:annotation:{}:{id}", c.command_id),
                "text": text,
                "attachments": [],
                "createdBy": "user",
                "creationSource": "server",
                "dispatchMode": {"type": "queue_after_active"},
                "annotationRun": {"projectId": c.project_id, "annotations": [annotation]},
            }),
        )?;
    }
    Ok(start_next_queued(tx, &c.thread_id, None)?
        .into_iter()
        .collect())
}

/// Brings `thread_id`'s queued annotation runs of `project_id` up to date with `current`, the
/// project's annotations now. A removed annotation leaves its run; a run left with none is
/// cancelled. Comments and states update, and the queued message's text with them.
pub(crate) fn refresh(
    tx: &mut Tx<'_>,
    thread_id: &str,
    project_id: &str,
    current: &[Value],
) -> StoreResult<()> {
    let by_id: HashMap<&str, &Value> = current
        .iter()
        .filter_map(|a| Some((a["id"].as_str()?, a)))
        .collect();
    let runs = queued_runs(tx, thread_id)?
        .into_iter()
        .filter(|run| is_annotation_run(run) && run["annotationProjectId"] == project_id);
    for run in runs {
        let kept: Vec<Value> = run["annotationIds"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|id| by_id.get(id.as_str()?))
            .filter_map(|a| snapshot(a))
            .collect();
        if kept.is_empty() {
            let run_id = run["id"].as_str().unwrap_or_default().to_owned();
            finish_run(tx, thread_id, &run_id, "cancelled", None)?;
            continue;
        }
        write_run(tx, thread_id, run, &kept, &queued_text(&kept))?;
    }
    Ok(())
}

/// A queued annotation run about to start or steer. With `merge`, the annotation runs of the
/// same project right behind it in delivery order join it and are cancelled; a message run,
/// another project's run or a held run ends the merge. Done annotations drop out. Returns the
/// run with its live annotations and its message holding their prompt, or `None` when none is
/// live: then the run is cancelled.
pub(crate) fn prepare_start(
    tx: &mut Tx<'_>,
    thread_id: &str,
    run: Value,
    merge: bool,
) -> StoreResult<Option<Value>> {
    let run_id = run["id"].as_str().unwrap_or_default().to_owned();
    let mut annotations = run_annotations(&run);
    if merge {
        let order = queued_runs_in_delivery_order(tx, thread_id)?;
        let behind = order
            .iter()
            .skip_while(|r| r["id"] != run_id.as_str())
            .skip(1)
            .take_while(|r| {
                is_annotation_run(r)
                    && r["annotationProjectId"] == run["annotationProjectId"]
                    && r["queueHeld"] != true
            });
        let mut joined = Vec::new();
        for next in behind {
            for annotation in run_annotations(next) {
                if !annotations.iter().any(|a| a["id"] == annotation["id"]) {
                    annotations.push(annotation);
                }
            }
            joined.push(next["id"].as_str().unwrap_or_default().to_owned());
        }
        for id in joined {
            finish_run(tx, thread_id, &id, "cancelled", None)?;
        }
    }
    let live: Vec<Value> = annotations.into_iter().filter(is_live).collect();
    if live.is_empty() {
        finish_run(tx, thread_id, &run_id, "cancelled", None)?;
        return Ok(None);
    }
    write_run(tx, thread_id, run, &live, &prompt(&live)).map(Some)
}

/// The fields `message.dispatch` writes on an annotation run (`annotationRun`).
pub(super) fn run_fields(run: &mut Value, annotation_run: &Value) {
    let annotations: Vec<Value> = annotation_run["annotations"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(snapshot)
        .collect();
    let ids: Vec<&Value> = annotations.iter().map(|a| &a["id"]).collect();
    run["kind"] = json!(ANNOTATION_KIND);
    run["annotationProjectId"] = annotation_run["projectId"].clone();
    run["annotationIds"] = json!(ids);
    run["annotations"] = json!(annotations);
}
