//! Read routes for a sidecar on the same host (Orbit's agent in a task instance). The Conn
//! Server never calls Orbit: the agent follows events and pulls the rest. Contract:
//! `docs/orbit-sidecar.md`.
//!
//! - `GET /api/orbit/events`: thread and turn events as server-sent events
//!   ([`crate::orbit_events`]).
//! - `GET /api/orbit/threads/{threadId}/usage`: tokens by provider and model.
//! - `GET /api/orbit/threads/{threadId}/line-diff`: lines added and removed by the thread.
//! - `GET /api/orbit/work`: unpushed work in every checkout this server knows.
//!
//! Every route needs a bearer session with `orchestration:read`, as the orchestration
//! snapshot routes do. Answers hold counts, IDs, model names, branch names, paths and commit
//! subjects; never message text, thread titles, error messages or credentials.

use std::{
    collections::BTreeMap,
    convert::Infallible,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use axum::{
    Json, Router,
    body::Body,
    extract::{Path, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use conn_contract::{SubscribeShellInput, from_json, to_json};
use conn_engine::Engine;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::{
    AppState,
    orbit_events::{Tracker, sse_frame},
};

/// The scope every route here needs.
const SCOPE: &str = "orchestration:read";
/// A comment line this often keeps proxies and the reader's idle timer from closing the stream.
const KEEP_ALIVE: Duration = Duration::from_secs(15);
/// Checkouts `GET /api/orbit/work` reads, at most.
const MAX_CHECKOUTS: usize = 64;

pub(super) fn router() -> Router<AppState> {
    Router::new()
        .route("/api/orbit/events", get(events))
        .route("/api/orbit/threads/{thread_id}/usage", get(usage))
        .route("/api/orbit/threads/{thread_id}/line-diff", get(line_diff))
        .route("/api/orbit/work", get(work))
}

/// The session behind the request, checked off the runtime thread (the auth store may read
/// its file).
async fn authorize(state: &AppState, headers: &HeaderMap) -> Result<(), Response> {
    let state = state.clone();
    let headers = headers.clone();
    match tokio::task::spawn_blocking(move || {
        crate::http::require_scope_blocking(&state, &headers, SCOPE).map(drop)
    })
    .await
    {
        Ok(Ok(())) => Ok(()),
        Ok(Err(response)) => Err(*response),
        Err(error) => {
            eprintln!("conn-server: orbit route auth task failed: {error}");
            Err(crate::http::internal_reason("auth_verification_failed"))
        }
    }
}

fn engine(state: &AppState) -> Result<Arc<dyn Engine>, Response> {
    state
        .engine
        .clone()
        .or_else(|| state.deps.engine.clone())
        .ok_or_else(|| StatusCode::NOT_FOUND.into_response())
}

fn failed(reason: &str, error: &str) -> Response {
    eprintln!("conn-server: {reason}: {error}");
    crate::http::internal_reason(reason)
}

fn thread_not_found() -> Response {
    crate::http::error(
        StatusCode::NOT_FOUND,
        "OrbitThreadNotFoundError",
        "not_found",
        "thread_not_found",
    )
}

/// `GET /api/orbit/threads/{threadId}/usage`.
async fn usage(
    State(state): State<AppState>,
    Path(thread_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = authorize(&state, &headers).await {
        return response;
    }
    let engine = match engine(&state) {
        Ok(engine) => engine,
        Err(response) => return response,
    };
    match engine.thread_usage(&thread_id).await {
        Ok(Some(usage)) => Json(usage).into_response(),
        Ok(None) => thread_not_found(),
        Err(error) => failed("orbit_usage_failed", &error),
    }
}

/// `GET /api/orbit/threads/{threadId}/line-diff`.
async fn line_diff(
    State(state): State<AppState>,
    Path(thread_id): Path<String>,
    headers: HeaderMap,
) -> Response {
    if let Err(response) = authorize(&state, &headers).await {
        return response;
    }
    let engine = match engine(&state) {
        Ok(engine) => engine,
        Err(response) => return response,
    };
    match engine.thread_line_diff(&thread_id).await {
        Ok(Some(diff)) => Json(diff).into_response(),
        Ok(None) => thread_not_found(),
        Err(error) => failed("orbit_line_diff_failed", &error),
    }
}

/// One checkout to read: a project's root, a git worktree of it, or a thread's worktree.
#[derive(Default)]
struct Checkout {
    project_id: Value,
    /// Live, archived and deleted threads that work in it.
    thread_ids: Vec<String>,
    /// The folder exists.
    exists: bool,
    /// A project names it as its root, or git lists it as a worktree.
    listed: bool,
}

/// A path as it was named, with the project and thread that named it.
struct Named {
    path: String,
    project_id: Value,
    thread_id: Option<String>,
    /// Named by a project root or by `git worktree list`, not only by a thread.
    listed: bool,
}

/// Every checkout that may hold work, by canonical path: each project's root and every git
/// worktree of it (`git worktree list`, so worktrees made outside Conn count), plus the
/// worktree of every live, archived and deleted thread (cleanup is off by default, so their
/// folders stay). The second value is true when a project's worktrees could not be listed.
async fn checkouts(known: &Value) -> (BTreeMap<String, Checkout>, bool) {
    let mut named: Vec<Named> = Vec::new();
    let mut incomplete = false;
    let projects = known["projects"].as_array().into_iter().flatten();
    for project in projects {
        let Some(root) = project["workspaceRoot"].as_str().filter(|r| !r.is_empty()) else {
            continue;
        };
        let project_id = project["id"].clone();
        named.push(Named {
            path: root.to_owned(),
            project_id: project_id.clone(),
            thread_id: None,
            listed: true,
        });
        let root_path = std::path::Path::new(root);
        match conn_vcs::worktree::list_worktrees(root_path).await {
            Ok(worktrees) => named.extend(worktrees.into_iter().map(|worktree| Named {
                path: worktree.path.to_string_lossy().into_owned(),
                project_id: project_id.clone(),
                thread_id: None,
                listed: true,
            })),
            // A project folder that is no repository has no worktrees to miss.
            Err(_) if conn_vcs::repo::is_plain_folder(root_path).await => {}
            Err(error) => {
                eprintln!("conn-server: orbit work worktree listing failed: {error}");
                incomplete = true;
            }
        }
    }
    let threads = known["threads"].as_array().into_iter().flatten();
    for thread in threads {
        let (Some(path), Some(id)) = (
            thread["worktreePath"].as_str().filter(|p| !p.is_empty()),
            thread["id"].as_str(),
        ) else {
            continue;
        };
        named.push(Named {
            path: path.to_owned(),
            project_id: thread["projectId"].clone(),
            thread_id: Some(id.to_owned()),
            listed: false,
        });
    }
    // Git and the store may spell one folder two ways (a symlink, `..`): key by the real path.
    let resolved = tokio::task::spawn_blocking(move || {
        named
            .into_iter()
            .map(|n| {
                let real = std::fs::canonicalize(&n.path).ok();
                let exists = real.is_some();
                let key = real.map_or_else(|| n.path.clone(), |p| p.to_string_lossy().into_owned());
                (key, exists, n)
            })
            .collect::<Vec<_>>()
    })
    .await
    .unwrap_or_default();
    let mut out: BTreeMap<String, Checkout> = BTreeMap::new();
    for (key, exists, named) in resolved {
        let entry = out.entry(key).or_default();
        entry.exists |= exists;
        entry.listed |= named.listed;
        if entry.project_id.is_null() {
            entry.project_id = named.project_id;
        }
        if let Some(id) = named.thread_id
            && !entry.thread_ids.contains(&id)
        {
            entry.thread_ids.push(id);
        }
    }
    // A folder only a thread names and that is gone holds nothing: drop it before the limit,
    // or old deleted threads (their rows stay) would fill it and keep the state `unknown`.
    // Git still lists a removed worktree until it is pruned; that one stays, as `missing`.
    out.retain(|_, checkout| checkout.exists || checkout.listed);
    (out, incomplete)
}

/// `GET /api/orbit/work`.
async fn work(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(response) = authorize(&state, &headers).await {
        return response;
    }
    let engine = match engine(&state) {
        Ok(engine) => engine,
        Err(response) => return response,
    };
    let known = match engine.work_checkouts().await {
        Ok(known) => known,
        Err(error) => return failed("orbit_work_failed", &error),
    };
    let (all, incomplete) = checkouts(&known).await;
    Json(read_work(all, MAX_CHECKOUTS, incomplete).await).into_response()
}

/// The `/work` answer for the first `limit` checkouts. When some were left out, or a
/// project's worktrees could not be listed (`incomplete`), and none of the listed checkouts
/// is dirty, the top state is `unknown`: an unread checkout may hold work.
async fn read_work(all: BTreeMap<String, Checkout>, limit: usize, incomplete: bool) -> Value {
    let truncated = all.len() > limit;
    let (mut dirty, mut unknown) = (false, incomplete || truncated);
    let mut rows = Vec::new();
    for (path, checkout) in all.into_iter().take(limit) {
        let read = if checkout.exists {
            conn_vcs::work::unpushed_work(std::path::Path::new(&path)).await
        } else {
            Ok(None)
        };
        let (work, reason) = match read {
            Ok(Some(work)) => {
                dirty |= work.state == conn_vcs::work::WorkState::Dirty;
                (serde_json::to_value(&work).unwrap_or(Value::Null), None)
            }
            Ok(None) if !checkout.exists => (Value::Null, Some("missing")),
            Ok(None) => (Value::Null, Some("not_a_repository")),
            Err(error) => {
                eprintln!("conn-server: orbit work read failed: {error}");
                unknown = true;
                (Value::Null, Some("git_failed"))
            }
        };
        rows.push(json!({
            "path": path,
            "projectId": checkout.project_id,
            "threadIds": checkout.thread_ids,
            "work": work,
            "reason": reason,
        }));
    }
    let state = if dirty {
        "dirty"
    } else if unknown {
        "unknown"
    } else {
        "clean"
    };
    json!({
        "readAt": conn_support::time::now_iso(),
        "state": state,
        "checkouts": rows,
        "truncated": truncated,
    })
}

/// A body fed by a channel of text frames.
struct Frames(mpsc::Receiver<String>);

impl futures_core::Stream for Frames {
    type Item = Result<String, Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.0.poll_recv(cx).map(|frame| frame.map(Ok))
    }
}

/// The events of one shell row. When the row moved past a run that started and has no end
/// event yet, that run's stored state is read first, so its end is not lost.
async fn observe(
    engine: &dyn Engine,
    tracker: &mut Tracker,
    row: &Value,
    initial: bool,
) -> Vec<Value> {
    let outcome = match tracker.stale_run(row) {
        Some((thread_id, run_id)) => match engine.run_outcome(&thread_id, &run_id).await {
            Ok(outcome) => outcome,
            Err(error) => {
                eprintln!("conn-server: orbit events run read failed: {error}");
                None
            }
        },
        None => None,
    };
    let now = conn_support::time::now_iso();
    tracker.observe(row, initial, &now, outcome.as_ref())
}

/// Sends the events one shell item causes. False when the reader is gone.
async fn forward(
    engine: &dyn Engine,
    tracker: &mut Tracker,
    item: &Value,
    initial: bool,
    tx: &mpsc::Sender<String>,
) -> bool {
    let mut events = Vec::new();
    match item["kind"].as_str() {
        Some("snapshot") => {
            let threads = item["snapshot"]["threads"].as_array().into_iter().flatten();
            for row in threads {
                events.extend(observe(engine, tracker, row, initial).await);
            }
        }
        Some("thread.updated") => {
            events.extend(observe(engine, tracker, &item["thread"], initial).await);
        }
        Some("thread.removed") => {
            if let Some(id) = item["threadId"].as_str() {
                tracker.removed(id);
            }
        }
        _ => {}
    }
    for event in events {
        if tx.send(sse_frame(&event)).await.is_err() {
            return false;
        }
    }
    true
}

/// `GET /api/orbit/events`: the current state of every followed thread (`initial: true`),
/// a `synchronized` event, then live events, with a keep-alive comment every 15 s.
async fn events(State(state): State<AppState>, headers: HeaderMap) -> Response {
    if let Err(response) = authorize(&state, &headers).await {
        return response;
    }
    let engine = match engine(&state) {
        Ok(engine) => engine,
        Err(response) => return response,
    };
    let input: SubscribeShellInput = match from_json(json!({"requestCompletionMarker": true})) {
        Ok(input) => input,
        Err(error) => return failed("orbit_events_failed", &error.to_string()),
    };
    let mut shell = match engine.subscribe_shell(input).await {
        Ok(shell) => shell,
        Err(error) => return failed("orbit_events_failed", &format!("{error:?}")),
    };
    let (tx, rx) = mpsc::channel::<String>(16);
    tokio::spawn(async move {
        let mut tracker = Tracker::new();
        let mut initial = true;
        let mut keep_alive = tokio::time::interval(KEEP_ALIVE);
        keep_alive.tick().await;
        loop {
            tokio::select! {
                () = tx.closed() => return,
                _ = keep_alive.tick() => {
                    if tx.send(": keep-alive\n\n".to_owned()).await.is_err() {
                        return;
                    }
                }
                item = shell.recv() => {
                    let Some(Ok(item)) = item else {
                        // The shell stream ended or failed: end ours, the reader reconnects.
                        return;
                    };
                    let item = to_json(&item);
                    if item["kind"] == "synchronized" {
                        initial = false;
                        let frame = sse_frame(&json!({
                            "version": crate::orbit_events::EVENTS_VERSION,
                            "eventId": "synchronized",
                            "type": "synchronized",
                            "occurredAt": conn_support::time::now_iso(),
                        }));
                        if tx.send(frame).await.is_err() {
                            return;
                        }
                        continue;
                    }
                    if !forward(engine.as_ref(), &mut tracker, &item, initial, &tx).await {
                        return;
                    }
                }
            }
        }
    });
    let mut response = Body::from_stream(Frames(rx)).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    response
}

#[cfg(test)]
#[path = "orbit_tests.rs"]
mod tests;
