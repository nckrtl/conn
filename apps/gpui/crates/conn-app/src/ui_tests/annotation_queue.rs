//! Annotations are queued messages: a pin made in a thread's Browser, Device or Files panel (a
//! drawn Mermaid chart) is created queued in that thread, shows as a row of the queue pile with the message rows, and its row's
//! actions reach the annotation (`annotations.remove`, `annotations.update`). A new-thread
//! draft's pins queue once the thread launches. There is no annotation strip and no Watch.

use std::time::Duration;

use conn_contract::AnnotationStatus;
use conn_contract::support::JsNumber;
use conn_state::{AnnotationRecord, ThreadState};
use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, TestAppContext};
use serde_json::{Value, json};

use super::{
    kitchen_sink_shell, kitchen_sink_thread, mount_app, open_thread_browser, render_frames,
    settle_timeline,
};
use crate::app::ConnApp;
use crate::chat::ChatView;
use crate::panels::annotations::{AnnotationAction, CreateReply};

const PROJECT: &str = "proj-parity";
const THREAD: &str = "thread-selected";
const OTHER_THREAD: &str = "thread-pinned";

// ---------------------------------------------------------------------------------------------
// Fixtures.
// ---------------------------------------------------------------------------------------------

pub(super) fn record(id: &str, status: AnnotationStatus, question: bool) -> AnnotationRecord {
    AnnotationRecord {
        id: id.to_owned(),
        comment: format!("Fix {id}"),
        source: None,
        url: None,
        pathname: None,
        element: None,
        element_path: None,
        x: None,
        y: None,
        width: None,
        height: None,
        bounding_box: None,
        is_fixed: None,
        timestamp: None,
        component: None,
        components: None,
        controller: None,
        route: None,
        react: None,
        screen_size: None,
        scroll_position: None,
        breakpoint: None,
        appearance: None,
        change: None,
        metadata: None,
        screenshot: None,
        project_id: PROJECT.to_owned(),
        number: JsNumber(1.0),
        revision: JsNumber(1.0),
        status,
        summary: None,
        question: question.then_some(true),
        has_screenshot: false,
        created_at: "2026-11-21T18:00:00Z".to_owned(),
        claimed_at: None,
        completed_at: None,
        queued_thread_id: None,
    }
}

/// One queued run of a fixture thread, in the server's queue order.
#[derive(Clone, Copy)]
pub(crate) enum Queued<'a> {
    Message(&'a str),
    /// An annotation run: its annotation's id, number and comment.
    Annotation(&'a str, i64, &'a str),
}

fn run_json(thread_id: &str, id: &str, ordinal: i64, status: &str, position: Option<i64>) -> Value {
    json!({
        "id": id,
        "threadId": thread_id,
        "ordinal": ordinal,
        "providerInstanceId": "codex",
        "modelSelection": { "instanceId": "codex", "model": "gpt-5.5" },
        "providerThreadId": null,
        "userMessageId": format!("msg-{id}"),
        "rootNodeId": null,
        "activeAttemptId": null,
        "status": status,
        "queuePosition": position,
        "requestedAt": "2026-12-06T12:00:00.000Z",
        "startedAt": null,
        "completedAt": null,
        "checkpointId": null,
        "contextHandoffId": null
    })
}

fn message_json(thread_id: &str, run_id: &str, text: &str) -> Value {
    json!({
        "id": format!("msg-{run_id}"),
        "threadId": thread_id,
        "runId": run_id,
        "nodeId": null,
        "role": "user",
        "text": text,
        "attachments": [],
        "streaming": false,
        "createdBy": "user",
        "creationSource": "web",
        "createdAt": "2026-12-06T12:00:00.000Z",
        "updatedAt": "2026-12-06T12:00:00.000Z"
    })
}

/// The run id of queued item `index` (0-based, server order) of a fixture thread.
pub(crate) fn queued_run_id(index: usize) -> String {
    format!("run-q{}", index + 1)
}

/// The timeline entry id the pile keys queued item `index`'s row by.
pub(crate) fn queued_entry_id(index: usize) -> String {
    format!("turn-item:msg-{}", queued_run_id(index))
}

/// `thread_id` as Conn Server sends it: running a turn (or idle) with `queue` waiting behind it,
/// annotation runs and message runs in one order.
pub(crate) fn queued_thread(thread_id: &str, running: bool, queue: &[Queued<'_>]) -> ThreadState {
    let mut runs = vec![run_json(
        thread_id,
        "run-active",
        1,
        if running { "running" } else { "completed" },
        None,
    )];
    let mut messages = vec![message_json(thread_id, "run-active", "Run the checks.")];
    for (index, item) in queue.iter().enumerate() {
        let run_id = queued_run_id(index);
        let ordinal = i64::try_from(index).unwrap_or(0) + 2;
        let position = Some(i64::try_from(index).unwrap_or(0) + 1);
        let mut run = run_json(thread_id, &run_id, ordinal, "queued", position);
        let text = match *item {
            Queued::Message(text) => text.to_owned(),
            Queued::Annotation(id, number, comment) => {
                run["kind"] = json!("annotation");
                run["annotationProjectId"] = json!(PROJECT);
                run["annotationIds"] = json!([id]);
                run["annotations"] = json!([{
                    "id": id, "number": number, "comment": comment, "status": "todo"
                }]);
                format!("1 annotation is waiting (#{number}). Act as the orchestrator…")
            }
        };
        runs.push(run);
        messages.push(message_json(thread_id, &run_id, &text));
    }
    let mut thread = conn_state::ThreadState::new(thread_id);
    let snapshot: conn_contract::OrchestrationV2ThreadStreamItem =
        conn_contract::from_json(json!({
            "kind": "snapshot",
            "snapshotSequence": 1,
            "projection": {
                "thread": thread_shell_json(thread_id, running),
                "runs": runs,
                "attempts": [], "nodes": [], "subagents": [], "providerSessions": [],
                "providerThreads": [], "providerTurns": [], "runtimeRequests": [],
                "messages": messages,
                "plans": [], "turnItems": [], "checkpointScopes": [], "checkpoints": [],
                "contextHandoffs": [], "contextTransfers": [], "visibleTurnItems": [],
                "updatedAt": "2026-12-06T12:00:00.000Z"
            }
        }))
        .expect("a valid thread snapshot");
    thread.apply(snapshot);
    thread
}

fn thread_shell_json(thread_id: &str, running: bool) -> Value {
    json!({
        "createdBy": "user", "creationSource": "web", "id": thread_id,
        "projectId": PROJECT, "title": format!("Thread {thread_id}"),
        "providerInstanceId": "codex",
        "modelSelection": { "instanceId": "codex", "model": "gpt-5.5" },
        "runtimeMode": "full-access", "interactionMode": "default", "branch": null,
        "worktreePath": null,
        "lineage": { "rootThreadId": thread_id, "parentThreadId": null,
                     "relationshipToParent": null },
        "forkedFrom": null, "activeProviderThreadId": null, "latestRunId": "run-active",
        "activeRunId": if running { json!("run-active") } else { Value::Null },
        "status": if running { "running" } else { "idle" },
        "pendingRuntimeRequest": null, "latestVisibleMessage": null,
        "latestUserMessageAt": null, "hasActionableProposedPlan": false,
        "itemCount": 0, "visibleItemCount": 0,
        "createdAt": "2026-11-13T09:00:00.000Z", "updatedAt": "2026-11-13T09:00:00.000Z",
        "archivedAt": null, "settledOverride": null, "settledAt": null, "deletedAt": null
    })
}

/// The mixed queue most tests use: annotation #4, a message, annotation #7, a message.
const MIXED: [Queued<'static>; 4] = [
    Queued::Annotation("ann-4", 4, "Rename the button"),
    Queued::Message("First message"),
    Queued::Annotation("ann-7", 7, "Tighten the padding"),
    Queued::Message("Last message"),
];

// ---------------------------------------------------------------------------------------------
// A loopback server.
// ---------------------------------------------------------------------------------------------

/// What a loopback server heard from the app.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Seen {
    /// Any request, by tag.
    Tag(String),
    /// An `orchestration.dispatchCommand` payload.
    Dispatch(Value),
    /// `annotations.subscribe` for a project.
    Subscribe(String),
    /// An interrupt that ends a project's `annotations.subscribe` stream.
    Cancel(String),
    /// `annotations.create` for a project, queued in a thread or not.
    Create {
        project: String,
        thread: Option<String>,
    },
    /// `annotations.remove` for a project.
    Remove { project: String, ids: Vec<String> },
    /// `annotations.update` of one annotation's comment.
    Update {
        project: String,
        id: String,
        comment: String,
    },
    /// `annotations.enqueue` of annotations in a thread.
    Enqueue {
        project: String,
        thread: String,
        ids: Vec<String>,
    },
    /// `orchestration.launchThread` of a new thread.
    Launch(String),
    /// `annotations.reportOpenScope`: what each thread has open.
    ReportScope(Value),
}

/// How a loopback server answers `orchestration.dispatchCommand`.
#[derive(Clone, Copy)]
pub(super) enum DispatchReply {
    Accept,
    /// A refusal, after `delay`.
    Refuse(Duration),
}

/// How a loopback server answers `annotations.create`.
#[derive(Clone, Copy)]
pub(super) enum CreateMode {
    /// Saves it, after `delay`.
    Accept(Duration),
    /// Refuses a create with a thread, as a session without `orchestration:operate` is.
    RefuseQueueing,
}

/// A loopback `conn-server` that reports what it hears and answers commands and annotation
/// calls; annotation streams stay open without items.
pub(super) fn spawn_mock_server(
    reply: DispatchReply,
) -> (url::Url, std::sync::mpsc::Receiver<Seen>) {
    spawn_server(reply, CreateMode::Accept(Duration::ZERO))
}

fn spawn_server(
    reply: DispatchReply,
    create: CreateMode,
) -> (url::Url, std::sync::mpsc::Receiver<Seen>) {
    use futures::{SinkExt as _, StreamExt as _};
    use tokio_tungstenite::tungstenite::Message;

    let (seen_tx, seen_rx) = std::sync::mpsc::channel::<Seen>();
    let addr = crate::live::RT.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a loopback listener");
        let addr = listener.local_addr().expect("a listener address");
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let seen = seen_tx.clone();
                tokio::spawn(async move {
                    let Ok(ws) = tokio_tungstenite::accept_async(tcp).await else {
                        return;
                    };
                    let (mut sink, mut stream) = ws.split();
                    let (out_tx, mut out_rx) =
                        tokio::sync::mpsc::unbounded_channel::<conn_ws::FromServer>();
                    tokio::spawn(async move {
                        while let Some(frame) = out_rx.recv().await {
                            let text = conn_ws::encode_server_frame(&frame);
                            if sink.send(Message::Text(text.into())).await.is_err() {
                                return;
                            }
                        }
                    });
                    let mut streams = std::collections::HashMap::new();
                    while let Some(Ok(Message::Text(text))) = stream.next().await {
                        for frame in conn_ws::decode_client_message(&text).unwrap_or_default() {
                            let req = match frame {
                                conn_ws::FromClient::Request(req) => req,
                                conn_ws::FromClient::Interrupt { request_id } => {
                                    if let Some(project) = streams.remove(&request_id) {
                                        let _ = seen.send(Seen::Cancel(project));
                                    }
                                    continue;
                                }
                                _ => continue,
                            };
                            let _ = seen.send(Seen::Tag(req.tag.clone()));
                            let payload = req.payload.clone();
                            let text = |key: &str| {
                                payload[key].as_str().unwrap_or_default().to_owned()
                            };
                            let strings = |key: &str| -> Vec<String> {
                                payload[key]
                                    .as_array()
                                    .map(|ids| {
                                        ids.iter()
                                            .filter_map(Value::as_str)
                                            .map(str::to_owned)
                                            .collect()
                                    })
                                    .unwrap_or_default()
                            };
                            let project = text("projectId");
                            let ok = |request_id, value| conn_ws::FromServer::Exit {
                                request_id,
                                exit: conn_ws::Exit::success(value),
                            };
                            match req.tag.as_str() {
                                "orchestration.dispatchCommand" => {
                                    let _ = seen.send(Seen::Dispatch(req.payload));
                                    match reply {
                                        DispatchReply::Accept => {
                                            let _ = out_tx
                                                .send(ok(req.id, json!({"sequence": 1})));
                                        }
                                        DispatchReply::Refuse(delay) => {
                                            let out_tx = out_tx.clone();
                                            tokio::spawn(async move {
                                                tokio::time::sleep(delay).await;
                                                let _ = out_tx.send(conn_ws::FromServer::Exit {
                                                    request_id: req.id,
                                                    exit: conn_ws::Exit::fail(json!({
                                                        "_tag": "OrchestrationDispatchCommandError",
                                                        "message": "thread is archived",
                                                    })),
                                                });
                                            });
                                        }
                                    }
                                }
                                "orchestration.launchThread" => {
                                    let thread = text("threadId");
                                    let _ = seen.send(Seen::Launch(thread.clone()));
                                    let _ = out_tx.send(ok(req.id, json!({"threadId": thread})));
                                }
                                "annotations.subscribe" => {
                                    let _ = seen.send(Seen::Subscribe(project.clone()));
                                    streams.insert(req.id, project);
                                }
                                "annotations.create" => {
                                    let thread = payload["threadId"].as_str().map(str::to_owned);
                                    let queued = thread.is_some();
                                    let id = payload["annotation"]["id"]
                                        .as_str()
                                        .unwrap_or("created")
                                        .to_owned();
                                    let _ = seen.send(Seen::Create {
                                        project: project.clone(),
                                        thread,
                                    });
                                    let created = conn_contract::to_json(
                                        &conn_contract::AnnotationCreateResult {
                                            annotation: AnnotationRecord {
                                                comment: payload["annotation"]["comment"]
                                                    .as_str()
                                                    .unwrap_or_default()
                                                    .to_owned(),
                                                ..record(&id, AnnotationStatus::Todo, false)
                                            },
                                        },
                                    );
                                    let out_tx = out_tx.clone();
                                    match create {
                                        CreateMode::RefuseQueueing if queued => {
                                            let _ = out_tx.send(conn_ws::FromServer::Exit {
                                                request_id: req.id,
                                                exit: conn_ws::Exit::fail(json!({
                                                    "_tag": "EnvironmentAuthorizationError",
                                                    "message": "The authenticated token is missing \
                                                                required scope: orchestration:operate.",
                                                    "requiredPermission": "orchestration:operate",
                                                })),
                                            });
                                        }
                                        CreateMode::Accept(delay) => {
                                            tokio::spawn(async move {
                                                tokio::time::sleep(delay).await;
                                                let _ = out_tx.send(ok(req.id, created));
                                            });
                                        }
                                        CreateMode::RefuseQueueing => {
                                            let _ = out_tx.send(ok(req.id, created));
                                        }
                                    }
                                }
                                "annotations.remove" => {
                                    let _ = seen.send(Seen::Remove {
                                        project,
                                        ids: strings("ids"),
                                    });
                                    let _ = out_tx.send(ok(req.id, json!({})));
                                }
                                "annotations.update" => {
                                    let _ = seen.send(Seen::Update {
                                        project,
                                        id: text("id"),
                                        comment: text("comment"),
                                    });
                                    let _ = out_tx.send(ok(
                                        req.id,
                                        conn_contract::to_json(&record(
                                            "updated",
                                            AnnotationStatus::Todo,
                                            false,
                                        )),
                                    ));
                                }
                                "annotations.reportOpenScope" => {
                                    let _ = seen.send(Seen::ReportScope(payload.clone()));
                                    let _ = out_tx.send(ok(req.id, json!({})));
                                }
                                "annotations.enqueue" => {
                                    let _ = seen.send(Seen::Enqueue {
                                        project,
                                        thread: text("threadId"),
                                        ids: strings("annotationIds"),
                                    });
                                    let _ = out_tx.send(ok(req.id, json!({"runIds": []})));
                                }
                                _ => {}
                            }
                        }
                    }
                });
            }
        });
        addr
    });
    (
        url::Url::parse(&format!("http://{addr}")).expect("a loopback URL"),
        seen_rx,
    )
}

fn server_config(http_base_url: url::Url) -> conn_client::ServerConfig {
    conn_client::ServerConfig {
        http_base_url,
        credential: conn_client::Credential::Bearer("test-token".to_owned()),
    }
}

/// Waits until the server hears something `matches` accepts, and returns it. Everything heard
/// on the way lands in `log`.
fn wait_for(
    cx: &mut TestAppContext,
    seen: &std::sync::mpsc::Receiver<Seen>,
    log: &mut Vec<Seen>,
    mut matches: impl FnMut(&Seen) -> bool,
) -> Seen {
    for _ in 0..400 {
        cx.run_until_parked();
        match seen.recv_timeout(Duration::from_millis(25)) {
            Ok(event) => {
                log.push(event.clone());
                if matches(&event) {
                    return event;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(err) => panic!("the server stopped hearing the app: {err}"),
        }
    }
    panic!("the server never heard the expected request; it heard {log:?}");
}

/// Lets the app and the server settle for a while, and returns what the server heard.
fn quiet(cx: &mut TestAppContext, seen: &std::sync::mpsc::Receiver<Seen>) -> Vec<Seen> {
    let mut log = Vec::new();
    for _ in 0..20 {
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(10));
        log.extend(seen.try_iter());
    }
    log
}

/// The annotation calls among what a server heard.
fn annotation_calls(log: &[Seen]) -> Vec<Seen> {
    log.iter()
        .filter(|event| {
            matches!(
                event,
                Seen::Create { .. }
                    | Seen::Remove { .. }
                    | Seen::Update { .. }
                    | Seen::Enqueue { .. }
            )
        })
        .cloned()
        .collect()
}

fn dispatches(log: &[Seen]) -> Vec<Value> {
    log.iter()
        .filter_map(|event| match event {
            Seen::Dispatch(command) => Some(command.clone()),
            _ => None,
        })
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Mounting.
// ---------------------------------------------------------------------------------------------

struct Mounted {
    window: AnyWindowHandle,
    app: Entity<ConnApp>,
    chat: Entity<ChatView>,
}

impl Mounted {
    fn show(&self, cx: &mut TestAppContext, thread_id: &str, thread: ThreadState) {
        self.app.update(cx, |app, cx| {
            app.set_thread_for_test(thread_id.to_owned(), thread, cx);
        });
        settle_timeline(cx, self.window);
    }

    fn rows(&self, cx: &mut TestAppContext) -> Vec<(String, bool)> {
        self.chat
            .read_with(cx, |chat, _| chat.queue_tray_annotation_runs_for_test())
    }

    fn error(&self, cx: &mut TestAppContext) -> Option<String> {
        self.chat.read_with(cx, |chat, _| chat.error_for_test())
    }

    fn click(&self, cx: &mut TestAppContext, id: String) {
        if id.starts_with("chat-queue-") && !id.starts_with("chat-queue-menu-") {
            self.open_pile(cx);
        }
        cx.update_window(self.window, |_, window, cx| {
            window.render_frame(cx);
            window.click(gpui_kit::SharedString::from(id), cx);
        })
        .expect("mounted window");
        settle_timeline(cx, self.window);
    }

    fn open_pile(&self, cx: &mut TestAppContext) {
        cx.update_window(self.window, |_, window, cx| {
            window.render_frame(cx);
            window.hover("chat-queue-tray", cx);
        })
        .expect("mounted window");
        settle_timeline(cx, self.window);
    }

    /// The labels of the pile's rows, top to bottom, with the pile open.
    fn row_labels(&self, cx: &mut TestAppContext) -> Vec<String> {
        self.open_pile(cx);
        cx.update_window(self.window, |_, window, cx| {
            window.render_frame(cx);
            let mut rows: Vec<(f32, String)> = window
                .elements()
                .iter()
                .filter_map(|element| {
                    let label = element.label()?;
                    ((label.starts_with("Queued message ") || label.starts_with("Annotation "))
                        && label.contains(" of "))
                    .then(|| (f32::from(element.bounds().top()), label.to_string()))
                })
                .collect();
            rows.sort_by(|a, b| a.0.total_cmp(&b.0));
            rows.into_iter().map(|(_, label)| label).collect()
        })
        .expect("mounted window")
    }
}

/// The kitchen sink with no server.
fn mount(cx: &mut TestAppContext) -> Mounted {
    let (window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.set_thread_for_test(THREAD.to_owned(), kitchen_sink_thread(), cx);
        });
    });
    let chat = app.read_with(cx, |app, _| app.chat_for_test());
    settle_timeline(cx, window);
    Mounted { window, app, chat }
}

/// The kitchen sink against a loopback server, with `thread-selected` open.
fn mount_with_server(
    cx: &mut TestAppContext,
    reply: DispatchReply,
    create: CreateMode,
) -> (Mounted, std::sync::mpsc::Receiver<Seen>) {
    cx.executor().allow_parking();
    let (http_base_url, seen) = spawn_server(reply, create);
    let (window, app) = super::mount_app_with_server(
        cx,
        Some(crate::live::StartupServer {
            config: server_config(http_base_url),
            label: None,
            orbit_server_id: None,
        }),
    );
    wait_for(cx, &seen, &mut Vec::new(), |event| {
        *event == Seen::Tag("subscribeServerConfig".to_owned())
    });
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.set_thread_for_test(THREAD.to_owned(), kitchen_sink_thread(), cx);
        });
    });
    let chat = app.read_with(cx, |app, _| app.chat_for_test());
    settle_timeline(cx, window);
    (Mounted { window, app, chat }, seen)
}

/// What a pin's page overlay sends to `__CONN_ANNOTATIONS__.submit`.
fn capture_json(id: &str, comment: &str) -> Value {
    json!({
        "id": id, "comment": comment, "timestamp": 1.0,
        "url": "http://localhost:3000/settings", "pathname": "/settings",
        "element": "button.save", "x": 40.0, "y": 60.0, "source": "browser"
    })
}

fn capture(id: &str, comment: &str) -> conn_contract::AnnotationCapture {
    conn_contract::from_json(capture_json(id, comment)).expect("a capture decodes")
}

type Page = gpui_kit::WeakEntity<crate::panels::BrowserPanelHandle>;

/// Submits a pin from `page`'s overlay, as the page's annotation overlay does.
fn submit_pin(cx: &mut TestAppContext, page: &Page, request: &str, id: &str, comment: &str) {
    cx.update(|cx| {
        let page = page.upgrade().expect("the browser is alive");
        page.update(cx, |page, cx| {
            page.overlay_rpc_for_test(request, "submit", capture_json(id, comment), cx);
        });
    });
}

fn overlay_replies(cx: &mut TestAppContext, page: &Page) -> Vec<(String, Result<Value, String>)> {
    cx.update(|cx| {
        let page = page.upgrade().expect("the browser is alive");
        page.read(cx).overlay_replies_for_test()
    })
}

// ---------------------------------------------------------------------------------------------
// Creating a pin.
// ---------------------------------------------------------------------------------------------

/// A pin made in a thread's browser tab is created queued in that thread. Conn Server starts it
/// at once on an idle thread, so its row never waits in the pile; a pin that waits behind a
/// running turn shows as an annotation row.
#[gpui_kit::test]
fn a_pin_in_a_threads_browser_tab_queues_in_that_thread(cx: &mut TestAppContext) {
    let (mounted, seen) = mount_with_server(
        cx,
        DispatchReply::Accept,
        CreateMode::Accept(Duration::ZERO),
    );
    let (_, page) = open_thread_browser(cx, mounted.window, &mounted.app, THREAD);
    let mut log = Vec::new();
    wait_for(cx, &seen, &mut log, |e| {
        *e == Seen::Subscribe(PROJECT.to_owned())
    });

    // Idle: the server queues and starts it in the same call.
    mounted.show(cx, THREAD, queued_thread(THREAD, false, &[]));
    submit_pin(cx, &page, "1", "ann-new", "Make the save button blue");
    let created = wait_for(cx, &seen, &mut log, |e| matches!(e, Seen::Create { .. }));
    assert_eq!(
        created,
        Seen::Create {
            project: PROJECT.to_owned(),
            thread: Some(THREAD.to_owned()),
        },
        "annotations.create carries the thread that owns the tab"
    );
    for _ in 0..40 {
        render_frames(cx, mounted.window);
        if !overlay_replies(cx, &page).is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let replies = overlay_replies(cx, &page);
    assert_eq!(replies.len(), 1, "the overlay hears back once");
    assert_eq!(replies[0].0, "1");
    assert_eq!(
        replies[0].1.as_ref().ok().and_then(|v| v["id"].as_str()),
        Some("ann-new"),
        "the overlay gets the saved annotation, so its pin stays"
    );
    // The run the server started is the thread's turn, not a queued row.
    let mut started = queued_thread(THREAD, true, &[]);
    started.revision += 1;
    mounted.show(cx, THREAD, started);
    assert!(
        mounted.rows(cx).is_empty(),
        "a started run is not in the pile"
    );

    // Busy: the next pin waits in the pile, as an annotation row with its comment.
    submit_pin(cx, &page, "2", "ann-next", "Then fix the footer");
    wait_for(cx, &seen, &mut log, |e| {
        *e == Seen::Create {
            project: PROJECT.to_owned(),
            thread: Some(THREAD.to_owned()),
        }
    });
    mounted.show(
        cx,
        THREAD,
        queued_thread(
            THREAD,
            true,
            &[Queued::Annotation("ann-next", 2, "Then fix the footer")],
        ),
    );
    assert_eq!(mounted.rows(cx), vec![(queued_run_id(0), true)]);
    assert_eq!(
        mounted.row_labels(cx),
        vec!["Annotation 1 of 1: Then fix the footer".to_owned()]
    );
    assert_eq!(mounted.error(cx), None);
}

/// A pin on a drawn Mermaid chart in Files queues in the thread whose files the panel shows,
/// keyed to the file, the way a browser pin queues in its tab's thread.
#[gpui_kit::test]
fn a_pin_on_a_files_diagram_queues_in_the_shown_thread(cx: &mut TestAppContext) {
    let (mounted, seen) = mount_with_server(
        cx,
        DispatchReply::Accept,
        CreateMode::Accept(Duration::ZERO),
    );
    let mut log = Vec::new();
    wait_for(cx, &seen, &mut log, |e| {
        *e == Seen::Subscribe(PROJECT.to_owned())
    });
    cx.update(|cx| {
        mounted.app.update(cx, |app, cx| {
            app.select_thread(THREAD, cx);
            app.add_right_panel_tab(conn_state::RightPanelTab::Files, cx);
        });
    });
    render_frames(cx, mounted.window);
    let files = cx.update(|cx| {
        let app = mounted.app.read(cx);
        app.right_panel_for_test().read(cx).files_for_test()
    });
    let replies = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    let capture: conn_contract::AnnotationCapture = conn_contract::from_json(json!({
        "id": "diagram-ann-1", "comment": "Name the Nodes", "source": "browser",
        "url": "conn-file:docs/flows/create.mmd", "pathname": "docs/flows/create.mmd",
        "element": "Step 8 · Route active, free Nodes",
        "elementPath": "docs/flows/create.mmd:70",
        "metadata": {"connDiagram": {"v": 1, "x": 337.5, "y": 537.1}},
    }))
    .expect("a capture decodes");
    cx.update(|cx| {
        let replies = replies.clone();
        let reply = CreateReply::new(move |result, _| {
            replies.borrow_mut().push(result.map(|record| record.id));
        });
        files.update(cx, |_, cx| {
            cx.emit(AnnotationAction::Create {
                capture,
                reply: Some(reply),
            });
        });
    });
    let created = wait_for(cx, &seen, &mut log, |e| matches!(e, Seen::Create { .. }));
    assert_eq!(
        created,
        Seen::Create {
            project: PROJECT.to_owned(),
            thread: Some(THREAD.to_owned()),
        },
        "annotations.create carries the thread whose files the panel shows"
    );
    for _ in 0..40 {
        render_frames(cx, mounted.window);
        if !replies.borrow().is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        *replies.borrow(),
        vec![Ok("diagram-ann-1".to_owned())],
        "the panel gets the saved annotation"
    );
}

/// A thread switch while a pin is on its way never moves it: the pin belongs to the thread
/// that owns its tab, named when the pin is made, and the server's answer changes nothing.
#[gpui_kit::test]
fn a_thread_switch_during_create_keeps_the_pin_in_its_thread(cx: &mut TestAppContext) {
    let (mounted, seen) = mount_with_server(
        cx,
        DispatchReply::Accept,
        CreateMode::Accept(Duration::from_millis(300)),
    );
    let (tab, page) = open_thread_browser(cx, mounted.window, &mounted.app, THREAD);

    // The pin is made, and the user moves to another thread before the server answers.
    submit_pin(cx, &page, "1", "ann-1", "Slower spinner");
    mounted
        .app
        .update(cx, |app, cx| app.select_thread(OTHER_THREAD, cx));
    settle_timeline(cx, mounted.window);
    let mut log = Vec::new();
    let created = wait_for(cx, &seen, &mut log, |e| matches!(e, Seen::Create { .. }));
    assert_eq!(
        created,
        Seen::Create {
            project: PROJECT.to_owned(),
            thread: Some(THREAD.to_owned()),
        }
    );

    // A pin whose submit reaches the app after the switch: its tab is hidden now, but it still
    // belongs to the tab's thread, not the one on screen.
    assert_eq!(
        mounted.app.read_with(cx, |app, _| app
            .selected_thread_for_test()
            .map(str::to_owned)),
        Some(OTHER_THREAD.to_owned())
    );
    mounted.app.update(cx, |app, cx| {
        app.annotation_action_for_test(
            Some(tab),
            AnnotationAction::Create {
                capture: capture("ann-2", "Late pin"),
                reply: None,
            },
            cx,
        );
    });
    let created = wait_for(cx, &seen, &mut log, |e| matches!(e, Seen::Create { .. }));
    assert_eq!(
        created,
        Seen::Create {
            project: PROJECT.to_owned(),
            thread: Some(THREAD.to_owned()),
        },
        "the hidden tab's pin goes to its own thread"
    );
    let calls = annotation_calls(&quiet(cx, &seen));
    assert!(
        calls
            .iter()
            .all(|call| !matches!(call, Seen::Create { thread: Some(t), .. } if t == OTHER_THREAD)),
        "nothing went to the thread on screen: {calls:?}"
    );
}

/// A session without `orchestration:operate` may not queue: the create is refused, the chat
/// says why, and the panel hears the error, so the page's overlay keeps the pin and its comment.
#[gpui_kit::test]
fn a_refused_scope_shows_an_error_and_keeps_the_pin(cx: &mut TestAppContext) {
    let (mounted, seen) = mount_with_server(cx, DispatchReply::Accept, CreateMode::RefuseQueueing);
    let (_, page) = open_thread_browser(cx, mounted.window, &mounted.app, THREAD);
    submit_pin(cx, &page, "7", "ann-refused", "Bigger title");
    let mut log = Vec::new();
    wait_for(cx, &seen, &mut log, |e| matches!(e, Seen::Create { .. }));
    let mut replies = Vec::new();
    for _ in 0..60 {
        render_frames(cx, mounted.window);
        replies = overlay_replies(cx, &page);
        if !replies.is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let expected = "Could not queue the annotation: this connection may not run agents (it \
                    lacks orchestration:operate).";
    assert_eq!(replies, vec![("7".to_owned(), Err(expected.to_owned()))]);
    assert_eq!(mounted.error(cx).as_deref(), Some(expected));
    // The pin is not created some other way behind the user's back.
    let calls = annotation_calls(&quiet(cx, &seen));
    assert!(calls.is_empty(), "no second call: {calls:?}");

    // The Device panel's reply keeps its open pin too.
    let replied: std::rc::Rc<std::cell::RefCell<Vec<Result<String, String>>>> =
        std::rc::Rc::default();
    let sink = replied.clone();
    mounted.app.update(cx, |app, cx| {
        app.annotation_action_for_test(
            None,
            AnnotationAction::Create {
                capture: capture("dev-1", "Rounder corners"),
                reply: Some(CreateReply::new(move |result, _| {
                    sink.borrow_mut().push(result.map(|record| record.id));
                })),
            },
            cx,
        );
    });
    wait_for(cx, &seen, &mut log, |e| matches!(e, Seen::Create { .. }));
    for _ in 0..60 {
        cx.run_until_parked();
        if !replied.borrow().is_empty() {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(*replied.borrow(), vec![Err(expected.to_owned())]);
}

/// Without a server the pin is not saved, and the panel hears so.
#[gpui_kit::test]
fn without_a_connection_the_pin_is_not_saved_and_the_panel_hears_why(cx: &mut TestAppContext) {
    let mounted = mount(cx);
    let replied: std::rc::Rc<std::cell::RefCell<Vec<Result<String, String>>>> =
        std::rc::Rc::default();
    let sink = replied.clone();
    mounted.app.update(cx, |app, cx| {
        app.annotation_action_for_test(
            None,
            AnnotationAction::Create {
                capture: capture("a", "Fix it"),
                reply: Some(CreateReply::new(move |result, _| {
                    sink.borrow_mut().push(result.map(|record| record.id));
                })),
            },
            cx,
        );
    });
    settle_timeline(cx, mounted.window);
    assert_eq!(
        *replied.borrow(),
        vec![Err(
            "Could not save the annotation: not connected.".to_owned()
        )]
    );
    assert_eq!(
        mounted.error(cx).as_deref(),
        Some("Could not save the annotation: not connected.")
    );
}

/// A new-thread draft's pins are saved unqueued, wait for the draft, and queue in its thread
/// right after it launches.
#[gpui_kit::test]
fn draft_pins_queue_in_the_thread_after_it_launches(cx: &mut TestAppContext) {
    let (mounted, seen) = mount_with_server(
        cx,
        DispatchReply::Accept,
        CreateMode::Accept(Duration::ZERO),
    );
    let draft_id = cx.update_window(mounted.window, |_, window, cx| {
        mounted.app.update(cx, |app, cx| {
            app.open_project_draft(PROJECT.to_owned(), Some(window), cx)
        })
    });
    let draft_id = draft_id.expect("mounted window");
    settle_timeline(cx, mounted.window);
    mounted.app.update(cx, |app, cx| {
        app.add_right_panel_tab(conn_state::RightPanelTab::Browser, cx);
    });
    render_frames(cx, mounted.window);
    let tab = cx.update(|cx| {
        mounted
            .app
            .read(cx)
            .right_panel_tabs()
            .browser_ids()
            .last()
            .expect("a browser tab is open")
    });
    let page = cx
        .update(|cx| mounted.app.read(cx).browser_weak_for_test(tab, cx))
        .expect("the draft's tab has a browser");

    let mut log = Vec::new();
    let kept = |cx: &mut TestAppContext, count: usize| {
        for _ in 0..60 {
            render_frames(cx, mounted.window);
            if mounted
                .app
                .read_with(cx, |app, _| app.draft_annotation_pins_for_test(&draft_id))
                .len()
                == count
            {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("the draft never kept {count} pins");
    };
    submit_pin(cx, &page, "1", "draft-1", "First pin");
    wait_for(cx, &seen, &mut log, |e| matches!(e, Seen::Create { .. }));
    kept(cx, 1);
    submit_pin(cx, &page, "2", "draft-2", "Second pin");
    wait_for(cx, &seen, &mut log, |e| matches!(e, Seen::Create { .. }));
    kept(cx, 2);
    assert_eq!(
        annotation_calls(&log),
        vec![
            Seen::Create {
                project: PROJECT.to_owned(),
                thread: None,
            };
            2
        ],
        "a draft has no thread yet: its pins are saved unqueued"
    );
    assert_eq!(
        mounted
            .app
            .read_with(cx, |app, _| app.draft_annotation_pins_for_test(&draft_id)),
        vec!["draft-1".to_owned(), "draft-2".to_owned()]
    );

    // Launch: the thread gets the draft's pins, in order, right after it exists.
    mounted.app.update(cx, |app, cx| {
        app.send_prompt("Build the page".to_owned(), cx)
    });
    let launched = match wait_for(cx, &seen, &mut log, |e| matches!(e, Seen::Launch(_))) {
        Seen::Launch(thread) => thread,
        other => unreachable!("waited for a launch, got {other:?}"),
    };
    let enqueued = wait_for(cx, &seen, &mut log, |e| matches!(e, Seen::Enqueue { .. }));
    assert_eq!(
        enqueued,
        Seen::Enqueue {
            project: PROJECT.to_owned(),
            thread: launched,
            ids: vec!["draft-1".to_owned(), "draft-2".to_owned()],
        }
    );
    assert!(
        mounted
            .app
            .read_with(cx, |app, _| app.draft_annotation_pins_for_test(&draft_id))
            .is_empty(),
        "the draft's pins are spent"
    );
}

// ---------------------------------------------------------------------------------------------
// Rows in the pile.
// ---------------------------------------------------------------------------------------------

/// Annotation rows and message rows share one order: the server's.
#[gpui_kit::test]
fn annotations_and_messages_share_the_piles_order(cx: &mut TestAppContext) {
    let mounted = mount(cx);
    mounted.show(cx, THREAD, queued_thread(THREAD, true, &MIXED));
    assert_eq!(
        mounted.rows(cx),
        vec![
            (queued_run_id(0), true),
            (queued_run_id(1), false),
            (queued_run_id(2), true),
            (queued_run_id(3), false),
        ]
    );
    // Top to bottom: the last in line sits at the top. An annotation row's text is its comment,
    // never the server's prompt.
    assert_eq!(
        mounted.row_labels(cx),
        vec![
            "Queued message 4 of 4: Last message".to_owned(),
            "Annotation 3 of 4: Tighten the padding".to_owned(),
            "Queued message 2 of 4: First message".to_owned(),
            "Annotation 1 of 4: Rename the button".to_owned(),
        ]
    );
    // The same actions on every row.
    cx.update_window(mounted.window, |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(window.find_all_by_label("Steer").len(), 4);
        assert_eq!(window.find_all_by_label("Remove queued message").len(), 4);
        assert_eq!(
            window
                .find_all_by_label("More actions for queued message")
                .len(),
            4
        );
    })
    .expect("mounted window");
}

/// Drag and `Move up` / `Move down` move annotation rows past message rows, and the other way,
/// with `queued-run.reorder` on the server.
#[gpui_kit::test]
fn drag_and_moves_reorder_across_annotations_and_messages(cx: &mut TestAppContext) {
    let (mounted, seen) = mount_with_server(
        cx,
        DispatchReply::Accept,
        CreateMode::Accept(Duration::ZERO),
    );
    mounted.show(cx, THREAD, queued_thread(THREAD, true, &MIXED));
    let kinds = |cx: &mut TestAppContext| -> Vec<bool> {
        mounted
            .rows(cx)
            .into_iter()
            .map(|(_, annotation)| annotation)
            .collect()
    };
    assert_eq!(kinds(cx), [true, false, true, false]);
    let order = |cx: &mut TestAppContext| -> Vec<String> {
        mounted.rows(cx).into_iter().map(|(run, _)| run).collect()
    };
    let run = queued_run_id;
    let row =
        |index: usize, entry: usize| format!("chat-queue-row-{index}-{}", queued_entry_id(entry));
    let mut log = Vec::new();
    let reorder = |command: &Value| {
        (
            command["runId"].as_str().map(str::to_owned),
            command["beforeRunId"].as_str().map(str::to_owned),
        )
    };

    // Move up on annotation #4 (first in line): past the first message.
    mounted.click(cx, format!("chat-queue-more-0-{}", queued_entry_id(0)));
    mounted.click(cx, "chat-queue-menu-1".to_owned());
    assert_eq!(order(cx), [run(1), run(0), run(2), run(3)]);
    assert_eq!(
        kinds(cx),
        [false, true, true, false],
        "the annotation moved past a message"
    );
    let Seen::Dispatch(command) = wait_for(cx, &seen, &mut log, |e| matches!(e, Seen::Dispatch(_)))
    else {
        unreachable!()
    };
    assert_eq!(command["type"], "queued-run.reorder");
    assert_eq!(reorder(&command), (Some(run(0)), Some(run(2))));

    // Move down on the last message (the top row): before annotation #7.
    mounted.click(cx, format!("chat-queue-more-3-{}", queued_entry_id(3)));
    mounted.click(cx, "chat-queue-menu-2".to_owned());
    assert_eq!(order(cx), [run(1), run(0), run(3), run(2)]);
    let Seen::Dispatch(command) = wait_for(cx, &seen, &mut log, |e| matches!(e, Seen::Dispatch(_)))
    else {
        unreachable!()
    };
    assert_eq!(reorder(&command), (Some(run(3)), Some(run(2))));

    // Drag annotation #7 (now last, the top row) onto the middle of the first message (first in
    // line): its upper half is the gap above it, after it in line.
    mounted.open_pile(cx);
    cx.update_window(mounted.window, |_, window, cx| {
        window.render_frame(cx);
        window.drag_to(
            gpui_kit::SharedString::from(row(3, 2)),
            gpui_kit::SharedString::from(row(0, 1)),
            cx,
        );
    })
    .expect("mounted window");
    settle_timeline(cx, mounted.window);
    assert_eq!(order(cx), [run(1), run(2), run(0), run(3)]);
    let Seen::Dispatch(command) = wait_for(cx, &seen, &mut log, |e| matches!(e, Seen::Dispatch(_)))
    else {
        unreachable!()
    };
    assert_eq!(reorder(&command), (Some(run(2)), Some(run(0))));
}

/// The bin on an annotation row removes the annotation (`annotations.remove`), which cancels its
/// run on the server; it never cancels the run alone.
#[gpui_kit::test]
fn the_bin_on_an_annotation_row_removes_the_annotation(cx: &mut TestAppContext) {
    let (mounted, seen) = mount_with_server(
        cx,
        DispatchReply::Accept,
        CreateMode::Accept(Duration::ZERO),
    );
    mounted.show(cx, THREAD, queued_thread(THREAD, true, &MIXED));
    mounted.click(cx, format!("chat-queue-remove-2-{}", queued_entry_id(2)));
    let mut log = Vec::new();
    let removed = wait_for(cx, &seen, &mut log, |e| matches!(e, Seen::Remove { .. }));
    assert_eq!(
        removed,
        Seen::Remove {
            project: PROJECT.to_owned(),
            ids: vec!["ann-7".to_owned()],
        }
    );
    log.extend(quiet(cx, &seen));
    assert!(dispatches(&log).is_empty(), "no queued-run.cancel: {log:?}");

    // A message row's bin still cancels its run.
    mounted.click(cx, format!("chat-queue-remove-1-{}", queued_entry_id(1)));
    let Seen::Dispatch(command) = wait_for(cx, &seen, &mut log, |e| matches!(e, Seen::Dispatch(_)))
    else {
        unreachable!()
    };
    assert_eq!(command["type"], "queued-run.cancel");
    assert_eq!(command["runId"], queued_run_id(1));
}

/// `Edit` on an annotation row opens its comment in the composer; saving sends the new comment
/// with `annotations.update`, not `queued-run.edit`.
#[gpui_kit::test]
fn edit_on_an_annotation_row_updates_its_comment(cx: &mut TestAppContext) {
    let (mounted, seen) = mount_with_server(
        cx,
        DispatchReply::Accept,
        CreateMode::Accept(Duration::ZERO),
    );
    mounted.show(cx, THREAD, queued_thread(THREAD, true, &MIXED));
    mounted.click(cx, format!("chat-queue-more-0-{}", queued_entry_id(0)));
    mounted.click(cx, "chat-queue-menu-0".to_owned());
    assert_eq!(
        mounted
            .chat
            .read_with(cx, |chat, _| chat.editing_queued_run_id_for_test()),
        Some(queued_run_id(0))
    );
    let composer = mounted
        .chat
        .read_with(cx, |chat, _| chat.composer_for_test());
    assert_eq!(
        composer.read_with(cx, |composer, cx| composer.draft_text_for_test(cx)),
        "Rename the button",
        "the comment is in the composer, not the server's prompt"
    );
    cx.update_window(mounted.window, |_, window, cx| {
        composer.update(cx, |composer, cx| {
            composer.set_text_for_test("Rename the button to Save", window, cx);
            composer.submit(window, cx);
        });
    })
    .expect("mounted window");
    settle_timeline(cx, mounted.window);
    let mut log = Vec::new();
    let updated = wait_for(cx, &seen, &mut log, |e| matches!(e, Seen::Update { .. }));
    assert_eq!(
        updated,
        Seen::Update {
            project: PROJECT.to_owned(),
            id: "ann-4".to_owned(),
            comment: "Rename the button to Save".to_owned(),
        }
    );
    log.extend(quiet(cx, &seen));
    assert!(dispatches(&log).is_empty(), "no queued-run.edit: {log:?}");
}

/// ↑ on an annotation row sends that row only: one command naming its run.
#[gpui_kit::test]
fn send_now_on_an_annotation_row_sends_only_that_row(cx: &mut TestAppContext) {
    let (mounted, seen) = mount_with_server(
        cx,
        DispatchReply::Accept,
        CreateMode::Accept(Duration::ZERO),
    );
    // Idle with two annotations waiting (a declined start left them queued).
    mounted.show(
        cx,
        THREAD,
        queued_thread(
            THREAD,
            false,
            &[
                Queued::Annotation("ann-1", 1, "One"),
                Queued::Annotation("ann-2", 2, "Two"),
            ],
        ),
    );
    assert_eq!(
        mounted.rows(cx),
        vec![(queued_run_id(0), true), (queued_run_id(1), true)]
    );
    mounted.click(cx, format!("chat-queue-steer-1-{}", queued_entry_id(1)));
    let mut log = Vec::new();
    wait_for(cx, &seen, &mut log, |e| matches!(e, Seen::Dispatch(_)));
    log.extend(quiet(cx, &seen));
    let sent = dispatches(&log);
    assert_eq!(sent.len(), 1, "one command: {sent:?}");
    assert_eq!(sent[0]["type"], "queued-run.start");
    assert_eq!(sent[0]["runId"], queued_run_id(1));
    assert!(annotation_calls(&log).is_empty());
}

/// A row leaves the pile when its run starts; the rest keep their places.
#[gpui_kit::test]
fn a_row_leaves_the_pile_when_its_run_starts(cx: &mut TestAppContext) {
    let mounted = mount(cx);
    mounted.show(cx, THREAD, queued_thread(THREAD, true, &MIXED));
    assert_eq!(mounted.rows(cx).len(), 4);
    // The first turn ends and annotation #4's run starts: the server's queue is the other three.
    let mut next = queued_thread(THREAD, true, &MIXED[1..]);
    next.revision += 10;
    mounted.show(cx, THREAD, next);
    assert_eq!(
        mounted.rows(cx),
        vec![
            (queued_run_id(0), false),
            (queued_run_id(1), true),
            (queued_run_id(2), false),
        ]
    );
    assert!(
        !mounted
            .row_labels(cx)
            .iter()
            .any(|label| label.contains("Rename the button")),
        "the started annotation's row is gone"
    );
}

// ---------------------------------------------------------------------------------------------
// What is gone.
// ---------------------------------------------------------------------------------------------

/// No annotation strip above the composer and no Watch switch in the Browser popover, however
/// many annotations wait.
#[gpui_kit::test]
fn there_is_no_annotation_strip_and_no_watch_switch(cx: &mut TestAppContext) {
    let mounted = mount(cx);
    mounted.app.update(cx, |app, cx| {
        app.set_annotations_for_test(
            PROJECT,
            vec![
                record("a", AnnotationStatus::Todo, false),
                record("b", AnnotationStatus::Todo, false),
                record("q", AnnotationStatus::Todo, true),
            ],
            cx,
        );
    });
    settle_timeline(cx, mounted.window);
    let (_, page) = open_thread_browser(cx, mounted.window, &mounted.app, THREAD);
    cx.update_window(mounted.window, |_, window, cx| {
        window.click("browser-annotations-queue", cx);
        window.render_frame(cx);
    })
    .expect("mounted window");
    render_frames(cx, mounted.window);
    assert!(
        cx.update(|cx| page
            .upgrade()
            .expect("alive")
            .read(cx)
            .annotations_for_test()
            .queue_open),
        "the popover is open"
    );
    cx.update_window(mounted.window, |_, window, cx| {
        window.render_frame(cx);
        for gone in [
            "chat-annotations-banner",
            "chat-annotations-banner-send",
            "chat-annotations-banner-stop",
            "annotations-watch-row",
            "annotations-watch-switch",
            "ann-queue-send-waiting",
        ] {
            assert!(window.try_find(gone).is_none(), "{gone} is gone");
        }
        for gone in [
            "Send waiting annotations",
            "Stop watching annotations",
            "Watch",
            "Watching annotations",
        ] {
            assert!(window.try_find_by_label(gone).is_none(), "`{gone}` is gone");
        }
        // The Annotate switch stays.
        assert!(window.try_find("annotations-annotate-row").is_some());
    })
    .expect("mounted window");
}

// ---------------------------------------------------------------------------------------------
// A thread only uses its own environment's annotations.
// ---------------------------------------------------------------------------------------------

/// mini's shell: a project with the primary's project id, and its thread `thread-mini`.
fn mini_shell() -> conn_state::ShellState {
    let project: conn_state::ProjectShell = conn_contract::from_json(json!({
        "id": PROJECT, "title": "Parity on mini", "workspaceRoot": "/Users/mini/parity",
        "defaultModelSelection": null, "scripts": [],
        "createdAt": "2026-11-20T09:00:00.000Z", "updatedAt": "2026-11-22T15:00:00.000Z"
    }))
    .expect("project decodes");
    let thread: conn_state::ThreadShell = conn_contract::from_json(json!({
        "createdBy": "user", "creationSource": "web", "id": "thread-mini",
        "projectId": PROJECT, "title": "Mini thread", "providerInstanceId": "claudeAgent",
        "modelSelection": { "instanceId": "claudeAgent", "model": "claude-haiku-5-5" },
        "runtimeMode": "full-access", "interactionMode": "default", "branch": null,
        "worktreePath": null,
        "lineage": { "rootThreadId": "thread-mini", "parentThreadId": null,
                     "relationshipToParent": null },
        "forkedFrom": null, "activeProviderThreadId": null, "latestRunId": null,
        "activeRunId": null, "status": "idle", "pendingRuntimeRequest": null,
        "latestVisibleMessage": null, "latestUserMessageAt": null,
        "hasActionableProposedPlan": false, "itemCount": 0, "visibleItemCount": 0,
        "createdAt": "2026-11-13T09:00:00.000Z", "updatedAt": "2026-11-13T09:00:00.000Z",
        "archivedAt": null, "settledOverride": null, "settledAt": null, "deletedAt": null
    }))
    .expect("thread decodes");
    let mut mini =
        conn_state::ShellState::from_parts(vec![project], vec![thread], Vec::new(), Some(9));
    mini.synchronized = true;
    mini
}

fn select_mini(cx: &mut TestAppContext, mounted: &Mounted) {
    mounted.show(cx, "thread-mini", ThreadState::new("thread-mini"));
}

/// The ids of the annotations a Browser or Device panel shows.
fn panel_annotations(cx: &mut TestAppContext, mounted: &Mounted) -> Vec<String> {
    mounted.app.read_with(cx, |app, cx| {
        app.right_panel_for_test()
            .read(cx)
            .annotations_for_test()
            .into_iter()
            .map(|record| record.id)
            .collect()
    })
}

/// A linked environment's thread shows its own server's annotations, never the primary's, even
/// when both environments have a project with the same id.
#[gpui_kit::test]
fn each_environment_shows_its_own_annotations_for_a_shared_project_id(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let mounted = mount(cx);
    mounted.app.update(cx, |app, cx| {
        app.add_linked_shell_for_test("mini", "mini", mini_shell(), cx);
        app.connect_linked_for_test(
            "mini",
            server_config(url::Url::parse("http://127.0.0.1:9").expect("a URL")),
            cx,
        );
    });
    let snapshot = |records: Vec<AnnotationRecord>| conn_client::ClientEvent::Annotations {
        project_id: PROJECT.to_owned(),
        annotations: records,
    };
    let primary = |cx: &mut TestAppContext, ids: &[&str]| {
        let records = ids
            .iter()
            .map(|id| pinned_at(id, Some("http://localhost:3000/"), false))
            .collect();
        mounted.app.update(cx, |app, cx| {
            app.apply_event_for_test(snapshot(records), cx)
        });
        settle_timeline(cx, mounted.window);
    };
    let linked = |cx: &mut TestAppContext, ids: &[&str]| {
        let records = ids
            .iter()
            .map(|id| pinned_at(id, Some("http://localhost:3000/"), false))
            .collect();
        mounted.app.update(cx, |app, cx| {
            app.apply_linked_event_for_test("mini", snapshot(records), cx);
        });
        settle_timeline(cx, mounted.window);
    };

    // Each thread has the page open: only the environment decides here.
    open_page(cx, &mounted, "http://localhost:3000/");
    primary(cx, &["p1"]);
    assert_eq!(panel_annotations(cx, &mounted), ["p1"]);

    select_mini(cx, &mounted);
    open_page(cx, &mounted, "http://localhost:3000/");
    assert!(
        panel_annotations(cx, &mounted).is_empty(),
        "no stale primary list"
    );
    primary(cx, &["p1", "p2"]);
    assert!(
        panel_annotations(cx, &mounted).is_empty(),
        "the primary's update is not mini's"
    );
    linked(cx, &["m1", "m2"]);
    assert_eq!(panel_annotations(cx, &mounted), ["m1", "m2"]);

    mounted.show(cx, THREAD, kitchen_sink_thread());
    assert!(
        panel_annotations(cx, &mounted).is_empty(),
        "no stale mini list"
    );
    primary(cx, &["p1"]);
    linked(cx, &["m1"]);
    assert_eq!(panel_annotations(cx, &mounted), ["p1"]);
}

/// Two environments with the same project id: pins are created queued, and removed, on the
/// server of the thread that owns the panel only.
#[gpui_kit::test]
fn pins_go_to_the_owning_threads_environment_for_a_shared_project_id(cx: &mut TestAppContext) {
    let (mounted, primary) = mount_with_server(
        cx,
        DispatchReply::Accept,
        CreateMode::Accept(Duration::ZERO),
    );
    let (mini_url, mini) = spawn_mock_server(DispatchReply::Accept);
    mounted.app.update(cx, |app, cx| {
        app.add_linked_shell_for_test("mini", "mini", mini_shell(), cx);
        app.connect_linked_for_test("mini", server_config(mini_url), cx);
    });
    let (mut on_primary, mut on_mini) = (Vec::new(), Vec::new());
    let pin_and_remove =
        |cx: &mut TestAppContext, server: &std::sync::mpsc::Receiver<Seen>, log: &mut Vec<Seen>| {
            mounted.app.update(cx, |app, cx| {
                app.annotation_action_for_test(
                    None,
                    AnnotationAction::Create {
                        capture: capture("capture-1", "Tighten the header"),
                        reply: None,
                    },
                    cx,
                );
            });
            wait_for(cx, server, log, |e| matches!(e, Seen::Create { .. }));
            mounted.app.update(cx, |app, cx| {
                app.annotation_action_for_test(
                    None,
                    AnnotationAction::Remove {
                        ids: vec!["capture-1".to_owned()],
                    },
                    cx,
                );
            });
            wait_for(cx, server, log, |e| matches!(e, Seen::Remove { .. }));
        };

    wait_for(cx, &primary, &mut on_primary, |e| {
        *e == Seen::Subscribe(PROJECT.to_owned())
    });
    pin_and_remove(cx, &primary, &mut on_primary);
    select_mini(cx, &mounted);
    wait_for(cx, &mini, &mut on_mini, |e| {
        *e == Seen::Subscribe(PROJECT.to_owned())
    });
    pin_and_remove(cx, &mini, &mut on_mini);
    on_primary.extend(quiet(cx, &primary));
    on_mini.extend(quiet(cx, &mini));

    let create = |thread: &str| Seen::Create {
        project: PROJECT.to_owned(),
        thread: Some(thread.to_owned()),
    };
    let remove = Seen::Remove {
        project: PROJECT.to_owned(),
        ids: vec!["capture-1".to_owned()],
    };
    assert_eq!(
        annotation_calls(&on_primary),
        vec![create(THREAD), remove.clone()],
        "the primary server hears only its own thread's pin"
    );
    assert_eq!(
        annotation_calls(&on_mini),
        vec![create("thread-mini"), remove],
        "mini hears only its own thread's pin"
    );
}

// ---------------------------------------------------------------------------------------------
// A thread shows only the annotations of what it has open.
// ---------------------------------------------------------------------------------------------

fn pinned_at(id: &str, url: Option<&str>, device: bool) -> AnnotationRecord {
    AnnotationRecord {
        url: url.map(str::to_owned),
        source: Some(if device {
            conn_contract::AnnotationRecordSource::Device
        } else {
            conn_contract::AnnotationRecordSource::Browser
        }),
        ..record(id, AnnotationStatus::Todo, false)
    }
}

fn scoped_records() -> Vec<AnnotationRecord> {
    vec![
        pinned_at("page", Some("http://localhost:3000/settings"), false),
        pinned_at("port", Some("http://localhost:3001/"), false),
        pinned_at("chart", Some("conn-file:docs/flows/sync.mmd"), false),
        pinned_at("screen", None, true),
    ]
}

fn open_page(cx: &mut TestAppContext, mounted: &Mounted, url: &str) -> conn_state::BrowserTabId {
    mounted.app.update(cx, |app, cx| {
        app.open_browser_tab(url.to_owned(), false, cx);
    });
    render_frames(cx, mounted.window);
    mounted.app.read_with(cx, |app, _| {
        app.right_panel_tabs()
            .browser_ids()
            .last()
            .expect("a browser tab is open")
    })
}

fn set_surface(
    cx: &mut TestAppContext,
    mounted: &Mounted,
    surface: conn_state::PanelSurface,
    open: bool,
) {
    mounted.app.update(cx, |app, cx| {
        if open {
            app.select_right_panel_surface(surface, cx);
        } else {
            app.close_right_panel_tab(&surface, cx);
        }
    });
    render_frames(cx, mounted.window);
}

fn select(cx: &mut TestAppContext, mounted: &Mounted, thread: &str) {
    mounted
        .app
        .update(cx, |app, cx| app.select_thread(thread, cx));
    render_frames(cx, mounted.window);
}

/// A thread with nothing open shows nothing. Its browser tabs' origins and its open files show
/// their annotations, appearing and disappearing as tabs open and close. Two threads of one
/// project see disjoint sets.
#[gpui_kit::test]
fn a_thread_shows_only_the_annotations_of_what_it_has_open(cx: &mut TestAppContext) {
    use conn_state::{PanelSurface, RightPanelTab};
    let mounted = mount(cx);
    mounted.app.update(cx, |app, cx| {
        app.set_annotations_for_test(PROJECT, scoped_records(), cx);
    });
    render_frames(cx, mounted.window);
    assert!(panel_annotations(cx, &mounted).is_empty(), "nothing open");

    let tab = open_page(cx, &mounted, "http://localhost:3000/");
    assert_eq!(
        panel_annotations(cx, &mounted),
        ["page"],
        "same origin only"
    );

    let chart = PanelSurface::File("docs/flows/sync.mmd".to_owned());
    set_surface(cx, &mounted, chart.clone(), true);
    assert_eq!(panel_annotations(cx, &mounted), ["page", "chart"]);

    set_surface(cx, &mounted, PanelSurface::Browser(tab), false);
    assert_eq!(
        panel_annotations(cx, &mounted),
        ["chart"],
        "the closed tab's pins leave"
    );

    // The other thread of the project has its own open things.
    select(cx, &mounted, OTHER_THREAD);
    assert!(
        panel_annotations(cx, &mounted).is_empty(),
        "another thread's file is not open here"
    );
    open_page(cx, &mounted, "http://localhost:3001/x");
    assert_eq!(panel_annotations(cx, &mounted), ["port"]);
    set_surface(
        cx,
        &mounted,
        PanelSurface::Kind(RightPanelTab::Device),
        true,
    );
    assert_eq!(panel_annotations(cx, &mounted), ["port", "screen"]);

    select(cx, &mounted, THREAD);
    assert_eq!(panel_annotations(cx, &mounted), ["chart"]);
    // Opening the other thread's file shows its pin here too.
    set_surface(cx, &mounted, chart, false);
    assert!(panel_annotations(cx, &mounted).is_empty());
}

/// Conn Server hears what each thread has open, so its agents list and claim only that: again
/// whenever a tab opens, closes or navigates. A thread left out has nothing open.
#[gpui_kit::test]
fn the_server_hears_what_each_thread_has_open(cx: &mut TestAppContext) {
    let (mounted, seen) = mount_with_server(
        cx,
        DispatchReply::Accept,
        CreateMode::Accept(Duration::ZERO),
    );
    mounted.app.update(cx, |app, cx| {
        app.learn_primary_environment_for_test("env-main", cx);
    });
    let mut log = Vec::new();
    let threads = |event: &Seen| match event {
        Seen::ReportScope(payload) => Some(payload["threads"].clone()),
        _ => None,
    };
    // Nothing open yet: the server hears that at once, so its agents see nothing.
    wait_for(cx, &seen, &mut log, |e| threads(e) == Some(json!([])));
    open_page(cx, &mounted, "http://localhost:3000/settings");
    let heard = wait_for(cx, &seen, &mut log, |e| {
        threads(e).is_some_and(|t| t.as_array().is_some_and(|t| !t.is_empty()))
    });
    assert_eq!(
        threads(&heard).expect("a report"),
        json!([{"threadId": THREAD, "origins": ["http://localhost:3000"], "files": []}])
    );

    mounted.app.update(cx, |app, cx| {
        app.select_right_panel_surface(
            conn_state::PanelSurface::File("docs/flows/sync.mmd".to_owned()),
            cx,
        );
    });
    let heard = wait_for(cx, &seen, &mut log, |e| {
        threads(e).is_some_and(|t| t[0]["files"] == json!(["docs/flows/sync.mmd"]))
    });
    assert_eq!(threads(&heard).expect("a report")[0]["threadId"], THREAD);

    // Everything closed: the server hears that nothing is open.
    mounted.app.update(cx, |app, cx| {
        let tabs: Vec<_> = app.right_panel_tabs().tabs().to_vec();
        for tab in tabs {
            app.close_right_panel_tab(&tab, cx);
        }
    });
    wait_for(cx, &seen, &mut log, |e| threads(e) == Some(json!([])));
}
