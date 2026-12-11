//! `annotations_list`, `annotations_claim`, `annotations_complete`, `annotations_release`:
//! `apps/server/src/mcp/toolkits/annotations/handlers.ts`. Annotations belong to the calling
//! thread's project. Every failure reaches the agent as its plain message, as Effect's
//! `McpServer` renders this toolkit's declared errors.
//!
//! A claim is held by the calling thread (`claimedByThreadId`). A delegated worker calls as its
//! own thread; a native sub-agent shares its parent's credential, so it calls as the parent.
//! Complete and release take a claim held by the caller, or by a thread whose parent is the
//! caller, so an orchestrator finishes its workers' claims.

use serde_json::{Value, json};

use crate::ports::{AnnotationsPort, ClaimCheck};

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

/// `annotations_list` (`readsAsCaller`): todo and in progress, or all with `all`.
pub(super) async fn list(cx: &Cx<'_>, args: &Args) -> ToolResult {
    cx.require_thread("This tool").map_err(plain)?;
    let project = caller_project(cx).await?;
    let mut list = store(cx)?.list(&project).await.map_err(tagged)?;
    if bool_arg(args, "all") != Some(true)
        && let Some(items) = list["annotations"].as_array_mut()
    {
        items.retain(|a| a["status"] != "done");
    }
    Ok(list)
}

/// `annotations_claim`: the oldest waiting one, or one by id, with its screenshot's path. Any
/// thread claims any `todo` annotation; the claim is held by the calling thread.
pub(super) async fn claim(cx: &Cx<'_>, args: &Args) -> ToolResult {
    let id = checked_id(args)?;
    acting_caller(cx).await?;
    let project = caller_project(cx).await?;
    let caller = caller_id(cx)?;
    let store = store(cx)?;
    let Some(mut claimed) = store
        .claim(&project, id, Some(caller))
        .await
        .map_err(tagged)?
    else {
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

fn caller_id(cx: &Cx<'_>) -> Result<String, ToolError> {
    Ok(cx
        .require_thread("Annotations")
        .map_err(plain)?
        .thread_id
        .clone())
}

/// The claim `caller` may finish on annotation `id`: one it holds, one held by a thread whose
/// parent it is, or one with no holder (claimed before claims recorded their thread; every
/// claim since names one). The store refuses the write when the claim changed
/// since. An annotation that is not in progress gets the caller's own check: the store returns
/// a done or todo one unchanged, and reports a missing one.
async fn claim_check(
    cx: &Cx<'_>,
    store: &dyn AnnotationsPort,
    project: &str,
    id: &str,
    caller: &str,
) -> Result<ClaimCheck, ToolError> {
    let list = store.list(project).await.map_err(tagged)?;
    let record = list["annotations"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|a| a["id"] == id);
    let Some(record) = record.filter(|a| a["status"] == "in_progress") else {
        return Ok(ClaimCheck::HeldBy(Some(caller.to_owned())));
    };
    let Some(holder) = record["claimedByThreadId"].as_str() else {
        return Ok(ClaimCheck::HeldBy(None));
    };
    if holder == caller {
        return Ok(ClaimCheck::HeldBy(Some(holder.to_owned())));
    }
    let parent = match cx.projection(holder).await {
        Ok(projection) => projection["thread"]["lineage"]["parentThreadId"]
            .as_str()
            .map(str::to_owned),
        Err(_) => None,
    };
    if parent.as_deref() == Some(caller) {
        return Ok(ClaimCheck::HeldBy(Some(holder.to_owned())));
    }
    Err(ToolError::Message(format!(
        "Annotation {id} is claimed by thread {holder}. Only that thread or its parent can complete or release it."
    )))
}

pub(super) async fn complete(cx: &Cx<'_>, args: &Args) -> ToolResult {
    let id = checked_id(args)?.unwrap_or_default();
    acting_caller(cx).await?;
    let project = caller_project(cx).await?;
    let caller = caller_id(cx)?;
    let summary = str_arg(args, "summary").map(str::to_owned);
    let store = store(cx)?;
    let check = claim_check(cx, store, &project, &id, &caller).await?;
    let annotation = store
        .complete(&project, id, summary, check)
        .await
        .map_err(tagged)?;
    Ok(json!({ "annotation": annotation }))
}

pub(super) async fn release(cx: &Cx<'_>, args: &Args) -> ToolResult {
    let id = checked_id(args)?.unwrap_or_default();
    acting_caller(cx).await?;
    let project = caller_project(cx).await?;
    let caller = caller_id(cx)?;
    let summary = str_arg(args, "summary").map(str::to_owned);
    let question = bool_arg(args, "question") == Some(true);
    let store = store(cx)?;
    let check = claim_check(cx, store, &project, &id, &caller).await?;
    let annotation = store
        .release(&project, id, summary, question, check)
        .await
        .map_err(tagged)?;
    Ok(json!({ "annotation": annotation }))
}
