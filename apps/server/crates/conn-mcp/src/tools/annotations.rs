//! `annotations_list`, `annotations_claim`, `annotations_complete`, `annotations_release`:
//! `apps/server/src/mcp/toolkits/annotations/handlers.ts`. Annotations belong to the calling
//! thread's project. Every failure reaches the agent as its plain message, as Effect's
//! `McpServer` renders this toolkit's declared errors.
//!
//! A thread lists and claims only the annotations of what it has open on the desktop: pages of
//! its browser tabs' origins, files open in its Files panel, Device pins while its Device panel
//! is open. A sub-agent works for its parent, so it also has open what its parents have open.
//! Until a desktop reports what threads have open, the whole project counts, as before.
//! Complete and release are not scoped: they act on an annotation already claimed.

use conn_contract::AnnotationThreadOpenScope;
use serde_json::{Value, json};

use crate::ports::AnnotationsPort;

use super::{Args, Cx, ToolError, ToolResult, bool_arg, str_arg};

/// `AnnotationId`: `^[a-zA-Z0-9][a-zA-Z0-9_-]{0,199}$`.
fn is_annotation_id(id: &str) -> bool {
    let bytes = id.as_bytes();
    bytes.first().is_some_and(u8::is_ascii_alphanumeric)
        && bytes.len() <= 200
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
}

fn store<'a>(cx: &'a Cx<'_>) -> Result<&'a dyn AnnotationsPort, ToolError> {
    cx.config()
        .features
        .annotations
        .as_deref()
        .ok_or_else(|| ToolError::Message("Annotations are not available here.".into()))
}

fn tagged(error: String) -> ToolError {
    ToolError::Message(error)
}

/// An access refusal, as plain text.
fn plain(error: ToolError) -> ToolError {
    match error {
        ToolError::Failure { message, .. } => ToolError::Message(message),
        other => other,
    }
}

/// `AnnotationId` decodes with its pattern before any access rule.
fn checked_id(args: &Args) -> Result<Option<String>, ToolError> {
    match str_arg(args, "id") {
        Some(id) if !is_annotation_id(id) => Err(ToolError::InvalidParams(
            "Expected a string matching the RegExp ^[a-zA-Z0-9][a-zA-Z0-9_-]{0,199}$\n  at [\"id\"]"
                .to_owned(),
        )),
        other => Ok(other.map(str::to_owned)),
    }
}

/// `callerProject`: the calling thread's project.
async fn caller_project(cx: &Cx<'_>) -> Result<String, ToolError> {
    let thread = cx.require_thread("Annotations").map_err(plain)?;
    match cx.projection(&thread.thread_id).await {
        Ok(projection) => Ok(projection["thread"]["projectId"]
            .as_str()
            .unwrap_or_default()
            .to_owned()),
        Err(_) => Err(ToolError::Message("The calling thread is gone.".into())),
    }
}

/// `actsAsCaller`: a thread caller with a live run.
async fn acting_caller(cx: &Cx<'_>) -> Result<(), ToolError> {
    cx.require_thread("This tool").map_err(plain)?;
    cx.writing_caller().await.map(|_| ()).map_err(plain)
}

/// How far up a sub-agent's parents its open scope reaches.
const MAX_SCOPE_DEPTH: usize = 16;

/// What the caller has open: its own scope, with its parents' while it is their sub-agent.
/// Files count only from threads of `project`, as they name paths in their own project.
/// `None` while no desktop has reported, when the whole project counts.
async fn caller_scope(
    cx: &Cx<'_>,
    store: &dyn AnnotationsPort,
    project: &str,
) -> Result<Option<AnnotationThreadOpenScope>, ToolError> {
    let caller = cx
        .require_thread("Annotations")
        .map_err(plain)?
        .thread_id
        .clone();
    let Some(mut scope) = store.open_scope(&caller) else {
        return Ok(None);
    };
    let mut thread = caller;
    for _ in 0..MAX_SCOPE_DEPTH {
        let Ok(projection) = cx.projection(&thread).await else {
            break;
        };
        let lineage = &projection["thread"]["lineage"];
        let Some(parent) = lineage["parentThreadId"]
            .as_str()
            .filter(|_| lineage["relationshipToParent"] == "subagent")
            .map(str::to_owned)
        else {
            break;
        };
        let same_project = match cx.projection(&parent).await {
            Ok(parent_projection) => parent_projection["thread"]["projectId"] == project,
            Err(_) => break,
        };
        if let Some(parent_scope) = store.open_scope(&parent) {
            scope.absorb(&parent_scope, same_project);
        }
        thread = parent;
    }
    Ok(Some(scope))
}

/// The refusal for a claim of an annotation the caller does not have open.
fn not_open(id: &str) -> ToolError {
    ToolError::Message(format!(
        "Annotation {id} is not open in this thread. Open its page or file in this thread's \
         panel first."
    ))
}

/// `annotations_list` (`readsAsCaller`): todo and in progress, or all with `all`, of what the
/// caller has open.
pub(super) async fn list(cx: &Cx<'_>, args: &Args) -> ToolResult {
    cx.require_thread("This tool").map_err(plain)?;
    let project = caller_project(cx).await?;
    let store = store(cx)?;
    let scope = caller_scope(cx, store, &project).await?;
    let mut list = store.list(&project).await.map_err(tagged)?;
    let all = bool_arg(args, "all") == Some(true);
    if let Some(items) = list["annotations"].as_array_mut() {
        items.retain(|a| {
            (all || a["status"] != "done") && scope.as_ref().is_none_or(|s| s.covers_json(a))
        });
    }
    Ok(list)
}

/// `annotations_claim`: the oldest waiting one that no other thread queued, or one by id, with
/// its screenshot's path. Only annotations the caller has open.
pub(super) async fn claim(cx: &Cx<'_>, args: &Args) -> ToolResult {
    let id = checked_id(args)?;
    acting_caller(cx).await?;
    let project = caller_project(cx).await?;
    let caller = cx
        .require_thread("Annotations")
        .map_err(plain)?
        .thread_id
        .clone();
    let store = store(cx)?;
    let claimed = match caller_scope(cx, store, &project).await? {
        // Without an id, only annotations no other thread queued.
        None => store
            .claim_as(&project, id, &caller)
            .await
            .map_err(tagged)?,
        Some(scope) => claim_in_scope(store, &project, id, &caller, &scope).await?,
    };
    let Some(mut claimed) = claimed else {
        return Ok(json!({ "annotation": null }));
    };
    let claimed_id = claimed["id"].as_str().unwrap_or_default().to_owned();
    if let Some(path) = store
        .screenshot_path(&project, claimed_id)
        .await
        .map_err(tagged)?
    {
        claimed["screenshotPath"] = Value::String(path.to_string_lossy().into_owned());
    }
    Ok(json!({ "annotation": claimed }))
}

/// A claim limited to what the caller has open. By id, an annotation that is not open is
/// refused (an unknown id still fails as the store says). Without an id, the oldest waiting
/// one that is open, not a question and not queued in another thread; one another agent
/// claimed meanwhile is passed over.
async fn claim_in_scope(
    store: &dyn AnnotationsPort,
    project: &str,
    id: Option<String>,
    caller: &str,
    scope: &AnnotationThreadOpenScope,
) -> Result<Option<Value>, ToolError> {
    let list = store.list(project).await.map_err(tagged)?;
    let records = list["annotations"].as_array().cloned().unwrap_or_default();
    if let Some(id) = id {
        if let Some(record) = records.iter().find(|a| a["id"] == id.as_str())
            && !scope.covers_json(record)
        {
            return Err(not_open(&id));
        }
        return store
            .claim_as(project, Some(id), caller)
            .await
            .map_err(tagged);
    }
    let mut candidates: Vec<&Value> = records
        .iter()
        .filter(|a| {
            a["status"] == "todo"
                && a["question"] != true
                && (a["queuedThreadId"].is_null() || a["queuedThreadId"] == caller)
                && scope.covers_json(a)
        })
        .collect();
    candidates.sort_by(|a, b| {
        let number = |a: &Value| a["number"].as_f64().unwrap_or(f64::MAX);
        number(a).total_cmp(&number(b))
    });
    for candidate in candidates {
        let Some(candidate_id) = candidate["id"].as_str() else {
            continue;
        };
        match store
            .claim_as(project, Some(candidate_id.to_owned()), caller)
            .await
        {
            Ok(Some(claimed)) => return Ok(Some(claimed)),
            Ok(None) => {}
            // Another agent took it, or it was removed, since the list was read: try the next.
            // Any other failure is the store's, and reaches the agent.
            Err(error) => {
                let now = store.list(project).await.map_err(tagged)?;
                let still_waiting = now["annotations"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .any(|a| a["id"] == candidate_id && a["status"] == "todo");
                if still_waiting {
                    return Err(tagged(error));
                }
            }
        }
    }
    Ok(None)
}

pub(super) async fn complete(cx: &Cx<'_>, args: &Args) -> ToolResult {
    let id = checked_id(args)?.unwrap_or_default();
    acting_caller(cx).await?;
    let project = caller_project(cx).await?;
    let summary = str_arg(args, "summary").map(str::to_owned);
    let annotation = store(cx)?
        .complete(&project, id, summary)
        .await
        .map_err(tagged)?;
    Ok(json!({ "annotation": annotation }))
}

pub(super) async fn release(cx: &Cx<'_>, args: &Args) -> ToolResult {
    let id = checked_id(args)?.unwrap_or_default();
    acting_caller(cx).await?;
    let project = caller_project(cx).await?;
    let summary = str_arg(args, "summary").map(str::to_owned);
    let question = bool_arg(args, "question") == Some(true);
    let annotation = store(cx)?
        .release(&project, id, summary, question)
        .await
        .map_err(tagged)?;
    Ok(json!({ "annotation": annotation }))
}
