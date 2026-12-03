//! The annotation strip above the composer: `N annotations waiting` with `Send` while Watch is
//! off, `Watching annotations` with `Stop` while it is on, hidden otherwise.

use conn_contract::AnnotationStatus;
use conn_contract::support::JsNumber;
use conn_state::AnnotationRecord;
use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, TestAppContext, point, px};

use super::{kitchen_sink_shell, kitchen_sink_thread, mount_app, settle_timeline};
use crate::app::ConnApp;
use crate::chat::{AnnotationBanner, ChatView};

const PROJECT: &str = "proj-parity";
const THREAD: &str = "thread-selected";
const BANNER: &str = "chat-annotations-banner";

fn record(id: &str, status: AnnotationStatus, question: bool) -> AnnotationRecord {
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
    }
}

struct Mounted {
    window: AnyWindowHandle,
    app: Entity<ConnApp>,
    chat: Entity<ChatView>,
}

impl Mounted {
    fn banner(&self, cx: &mut TestAppContext) -> Option<AnnotationBanner> {
        self.chat
            .read_with(cx, |chat, _| chat.annotation_banner_for_test())
    }

    fn set_queue(&self, cx: &mut TestAppContext, records: Vec<AnnotationRecord>) {
        self.app.update(cx, |app, cx| {
            app.set_annotations_for_test(PROJECT, records, cx);
        });
        settle_timeline(cx, self.window);
    }

    fn toggle_watch(&self, cx: &mut TestAppContext) {
        self.app
            .update(cx, |app, cx| app.toggle_annotation_watch_for_test(cx));
        settle_timeline(cx, self.window);
    }

    fn select(&self, cx: &mut TestAppContext, thread_id: &str) {
        self.app.update(cx, |app, cx| {
            app.set_thread_for_test(thread_id.to_owned(), kitchen_sink_thread(), cx);
        });
        settle_timeline(cx, self.window);
    }

    /// Whether the strip is in the rendered tree.
    fn rendered(&self, cx: &mut TestAppContext) -> bool {
        cx.update_window(self.window, |_, window, cx| {
            window.render_frame(cx);
            window
                .try_find_by_label("Send waiting annotations")
                .is_some()
                || window
                    .try_find_by_label("Stop watching annotations")
                    .is_some()
        })
        .expect("mounted window")
    }

    fn click(&self, cx: &mut TestAppContext, id: &'static str) {
        cx.update_window(self.window, |_, window, cx| {
            window.render_frame(cx);
            window.click(id, cx);
        })
        .expect("mounted window");
        settle_timeline(cx, self.window);
    }
}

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

#[gpui_kit::test]
fn the_strip_is_hidden_without_unsent_waiting_annotations(cx: &mut TestAppContext) {
    let mounted = mount(cx);
    assert_eq!(mounted.banner(cx), None);
    assert!(!mounted.rendered(cx));
    mounted.set_queue(
        cx,
        vec![
            record("done", AnnotationStatus::Done, false),
            record("work", AnnotationStatus::InProgress, false),
        ],
    );
    assert_eq!(mounted.banner(cx), None, "nothing waits");
    assert!(!mounted.rendered(cx));
}

#[gpui_kit::test]
fn without_a_connection_send_keeps_the_annotations_waiting(cx: &mut TestAppContext) {
    let mounted = mount(cx);
    mounted.set_queue(cx, vec![record("a", AnnotationStatus::Todo, false)]);
    let banner = mounted.banner(cx).expect("waiting strip");
    assert_eq!(banner.title(), "1 annotation waiting");
    assert!(mounted.rendered(cx));
    cx.update_window(mounted.window, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find_by_label("1 annotation waiting").is_some());
    })
    .expect("mounted window");

    mounted.set_queue(
        cx,
        vec![
            record("a", AnnotationStatus::Todo, false),
            record("b", AnnotationStatus::Todo, false),
        ],
    );
    assert_eq!(
        mounted.banner(cx).map(|b| b.title()).as_deref(),
        Some("2 annotations waiting")
    );

    // No server to send to: nothing is marked sent, and Send stays.
    mounted.click(cx, "chat-annotations-banner-send");
    assert!(
        mounted
            .app
            .read_with(cx, |app, _| app.annotation_last_sent_for_test(THREAD))
            .is_empty()
    );
    assert_eq!(
        mounted.banner(cx),
        Some(AnnotationBanner::Waiting { waiting: 2 })
    );
    assert!(mounted.rendered(cx));
    assert_eq!(
        mounted
            .chat
            .read_with(cx, |chat, _| chat.error_for_test())
            .as_deref(),
        Some("Could not send annotations: not connected.")
    );
}

/// A loopback `conn-server` that reports every `orchestration.dispatchCommand` payload and
/// answers it with success, or with a refusal when `refuse` is set. It also reports request tags.
fn spawn_dispatch_server(
    refuse: bool,
) -> (
    url::Url,
    std::sync::mpsc::Receiver<String>,
    std::sync::mpsc::Receiver<serde_json::Value>,
) {
    use futures::{SinkExt as _, StreamExt as _};
    use tokio_tungstenite::tungstenite::Message;

    let (tags_tx, tags_rx) = std::sync::mpsc::channel::<String>();
    let (dispatch_tx, dispatch_rx) = std::sync::mpsc::channel::<serde_json::Value>();
    let addr = crate::live::RT.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a loopback listener");
        let addr = listener.local_addr().expect("a listener address");
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let tags_tx = tags_tx.clone();
                let dispatch_tx = dispatch_tx.clone();
                tokio::spawn(async move {
                    let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
                        return;
                    };
                    while let Some(Ok(Message::Text(text))) = ws.next().await {
                        for frame in conn_ws::decode_client_message(&text).unwrap_or_default() {
                            let conn_ws::FromClient::Request(req) = frame else {
                                continue;
                            };
                            if req.tag == "orchestration.dispatchCommand" {
                                let _ = dispatch_tx.send(req.payload);
                                let exit = if refuse {
                                    conn_ws::Exit::fail(serde_json::json!({
                                        "_tag": "OrchestrationDispatchCommandError",
                                        "message": "thread is archived",
                                    }))
                                } else {
                                    conn_ws::Exit::success(serde_json::json!({"sequence": 1}))
                                };
                                let reply = conn_ws::FromServer::Exit {
                                    request_id: req.id,
                                    exit,
                                };
                                ws.send(Message::Text(conn_ws::encode_server_frame(&reply).into()))
                                    .await
                                    .expect("answer the command");
                            }
                            let _ = tags_tx.send(req.tag);
                        }
                    }
                });
            }
        });
        addr
    });
    (
        url::Url::parse(&format!("http://{addr}")).expect("a loopback URL"),
        tags_rx,
        dispatch_rx,
    )
}

/// The kitchen sink against a loopback server, with `records` in `thread-selected`'s queue.
fn mount_with_server(
    cx: &mut TestAppContext,
    refuse: bool,
    records: Vec<AnnotationRecord>,
) -> (Mounted, std::sync::mpsc::Receiver<serde_json::Value>) {
    cx.executor().allow_parking();
    let (http_base_url, tags, dispatched) = spawn_dispatch_server(refuse);
    let (window, app) = super::mount_app_with_server(
        cx,
        Some(crate::live::StartupServer {
            config: conn_client::ServerConfig {
                http_base_url,
                credential: conn_client::Credential::Bearer("test-token".to_owned()),
            },
            label: None,
            orbit_server_id: None,
        }),
    );
    while tags
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("a request from the app")
        != "subscribeServerConfig"
    {}
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.set_thread_for_test(THREAD.to_owned(), kitchen_sink_thread(), cx);
        });
    });
    let chat = app.read_with(cx, |app, _| app.chat_for_test());
    settle_timeline(cx, window);
    let mounted = Mounted { window, app, chat };
    mounted.set_queue(cx, records);
    (mounted, dispatched)
}

/// The next `orchestration.dispatchCommand` payload the server heard.
fn next_dispatch(
    cx: &mut TestAppContext,
    dispatched: &std::sync::mpsc::Receiver<serde_json::Value>,
) -> serde_json::Value {
    for _ in 0..200 {
        cx.run_until_parked();
        match dispatched.recv_timeout(std::time::Duration::from_millis(25)) {
            Ok(command) => return command,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(err) => panic!("the server stopped hearing commands: {err}"),
        }
    }
    panic!("no command reached the server");
}

/// Lets the app take the server's answer, until `done` holds.
fn settle_until(
    cx: &mut TestAppContext,
    mounted: &Mounted,
    mut done: impl FnMut(&mut TestAppContext) -> bool,
) -> bool {
    for _ in 0..200 {
        settle_timeline(cx, mounted.window);
        if done(cx) {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    false
}

fn message_text(command: &serde_json::Value) -> String {
    command.to_string()
}

#[gpui_kit::test]
fn send_dispatches_the_annotation_prompt_and_hides_the_strip(cx: &mut TestAppContext) {
    let (mounted, dispatched) = mount_with_server(
        cx,
        false,
        vec![
            record("a", AnnotationStatus::Todo, false),
            record("b", AnnotationStatus::Todo, false),
        ],
    );
    assert_eq!(
        mounted.banner(cx),
        Some(AnnotationBanner::Waiting { waiting: 2 })
    );
    mounted.click(cx, "chat-annotations-banner-send");
    let command = next_dispatch(cx, &dispatched);
    assert_eq!(command["threadId"], THREAD, "sent to the open thread");
    assert!(
        message_text(&command).contains("2 annotations are waiting"),
        "the orchestrator prompt went out: {command}"
    );
    assert!(settle_until(cx, &mounted, |cx| {
        mounted
            .app
            .read_with(cx, |app, _| !app.annotation_sends_pending_for_test())
    }));
    assert_eq!(
        mounted
            .app
            .read_with(cx, |app, _| app.annotation_last_sent_for_test(THREAD)),
        vec!["a".to_owned(), "b".to_owned()]
    );
    assert_eq!(mounted.banner(cx), None, "nothing unsent remains");
    assert!(!mounted.rendered(cx));
}

#[gpui_kit::test]
fn a_refused_send_keeps_the_annotations_waiting(cx: &mut TestAppContext) {
    let (mounted, dispatched) =
        mount_with_server(cx, true, vec![record("a", AnnotationStatus::Todo, false)]);
    mounted.click(cx, "chat-annotations-banner-send");
    let command = next_dispatch(cx, &dispatched);
    assert!(message_text(&command).contains("1 annotation is waiting"));
    assert!(
        settle_until(cx, &mounted, |cx| mounted.banner(cx).is_some()),
        "Send comes back once the server refuses"
    );
    assert_eq!(
        mounted.banner(cx),
        Some(AnnotationBanner::Waiting { waiting: 1 })
    );
    assert!(
        mounted
            .app
            .read_with(cx, |app, _| app.annotation_last_sent_for_test(THREAD))
            .is_empty()
    );
    assert!(mounted.rendered(cx));
}

/// Tabs until the strip's `id` button has keyboard focus.
fn tab_to(cx: &mut TestAppContext, window: AnyWindowHandle, id: &'static str) {
    // Start outside the composer's text field, which keeps Tab for itself.
    cx.update_window(window, |_, window, cx| {
        window.blur(cx);
        window.focus_next(cx);
    })
    .expect("mounted window");
    for _ in 0..80 {
        let focused = cx
            .update_window(window, |_, window, cx| {
                window.render_frame(cx);
                window.find(id).focused() == Some(true)
            })
            .expect("mounted window");
        if focused {
            return;
        }
        cx.update_window(window, |_, window, cx| window.press("tab", cx))
            .expect("mounted window");
        cx.run_until_parked();
    }
    panic!("Tab never reached {id}");
}

/// Presses `key` on the focused element and lets the view settle.
fn press_key(cx: &mut TestAppContext, window: AnyWindowHandle, key: &str) {
    use gpui_kit::test::TestEventExt as _;
    cx.update_window(window, |_, window, cx| {
        window.press(key, cx);
        window.key_up(key, cx);
        window.render_frame(cx);
    })
    .expect("mounted window");
    settle_timeline(cx, window);
}

#[gpui_kit::test]
fn tab_reaches_send_and_stop_and_enter_or_space_presses_them(cx: &mut TestAppContext) {
    let mounted = mount(cx);
    let events = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
    cx.update(|cx| {
        let events = std::rc::Rc::clone(&events);
        cx.subscribe(
            &mounted.chat,
            move |_, event: &crate::chat::ChatEvent, _| {
                events.borrow_mut().push(event.clone());
            },
        )
        .detach();
    });
    // Exactly one press per key: a keyboard click, not a click and a key handler both.
    let pressed = |events: &std::rc::Rc<std::cell::RefCell<Vec<crate::chat::ChatEvent>>>,
                   want: crate::chat::ChatEvent| {
        let events: Vec<_> = events.borrow_mut().drain(..).collect();
        events.iter().filter(|event| **event == want).count() == 1
    };

    mounted.set_queue(cx, vec![record("a", AnnotationStatus::Todo, false)]);
    tab_to(cx, mounted.window, "chat-annotations-banner-send");
    press_key(cx, mounted.window, "enter");
    assert!(
        pressed(&events, crate::chat::ChatEvent::SendWaitingAnnotations),
        "Enter on Send sends"
    );

    mounted.toggle_watch(cx);
    assert!(matches!(
        mounted.banner(cx),
        Some(AnnotationBanner::Watching { .. })
    ));
    tab_to(cx, mounted.window, "chat-annotations-banner-stop");
    press_key(cx, mounted.window, "space");
    assert!(
        pressed(&events, crate::chat::ChatEvent::StopWatchingAnnotations),
        "Space on Stop stops"
    );
    assert!(
        !mounted
            .app
            .read_with(cx, |app, _| app.annotation_watching_for_test(THREAD)),
        "Stop turned Watch off"
    );
}

#[gpui_kit::test]
fn the_watching_strip_summarizes_the_queue_and_stop_turns_watch_off(cx: &mut TestAppContext) {
    let mounted = mount(cx);
    mounted.set_queue(cx, Vec::new());
    mounted.toggle_watch(cx);
    assert_eq!(
        mounted.banner(cx),
        Some(AnnotationBanner::Watching {
            description: "Queue empty".to_owned()
        })
    );
    assert!(mounted.rendered(cx));

    mounted.set_queue(
        cx,
        vec![
            record("work", AnnotationStatus::InProgress, false),
            record("ask", AnnotationStatus::Todo, true),
            record("done", AnnotationStatus::Done, false),
        ],
    );
    let banner = mounted.banner(cx).expect("watching strip");
    assert_eq!(banner.title(), "Watching annotations");
    assert_eq!(
        banner,
        AnnotationBanner::Watching {
            description: "1 working · 1 question".to_owned()
        }
    );

    mounted.click(cx, "chat-annotations-banner-stop");
    assert!(
        !mounted
            .app
            .read_with(cx, |app, _| app.annotation_watching_for_test(THREAD)),
        "Stop turned Watch off"
    );
    assert_eq!(mounted.banner(cx), None);
    assert!(!mounted.rendered(cx));
}

#[gpui_kit::test]
fn switching_threads_leaves_no_stale_strip(cx: &mut TestAppContext) {
    let mounted = mount(cx);
    mounted.set_queue(
        cx,
        vec![record("work", AnnotationStatus::InProgress, false)],
    );
    mounted.toggle_watch(cx);
    assert!(matches!(
        mounted.banner(cx),
        Some(AnnotationBanner::Watching { .. })
    ));

    // Watch belongs to the thread: another thread of the same project shows no strip.
    mounted.select(cx, "thread-pinned");
    assert_eq!(mounted.banner(cx), None);
    assert!(!mounted.rendered(cx));

    mounted.select(cx, THREAD);
    assert!(matches!(
        mounted.banner(cx),
        Some(AnnotationBanner::Watching { .. })
    ));
}

/// A press and drag on the strip is the strip's: it arms no transcript selection drag (#640).
#[gpui_kit::test]
fn a_press_on_the_strip_is_not_a_transcript_selection(cx: &mut TestAppContext) {
    use gpui_kit::test::TestEventExt as _;
    let mounted = mount(cx);
    mounted.set_queue(cx, vec![record("a", AnnotationStatus::Todo, false)]);
    let at = cx
        .update_window(mounted.window, |_, window, cx| {
            window.render_frame(cx);
            let bounds = window.find(BANNER).bounds();
            point(bounds.left() + px(40.0), bounds.center().y)
        })
        .expect("mounted window");
    cx.update_window(mounted.window, |_, window, cx| {
        window.pointer_move(at, None, cx);
        window.pointer_down(at, gpui_kit::MouseButton::Left, cx);
        window.pointer_move(
            point(at.x + px(60.0), at.y - px(120.0)),
            Some(gpui_kit::MouseButton::Left),
            cx,
        );
    })
    .expect("mounted window");
    assert!(
        !mounted
            .chat
            .read_with(cx, |chat, _| chat.selection_drag_active_for_test()),
        "a press on the annotation strip is the strip's"
    );
    cx.update_window(mounted.window, |_, window, cx| {
        window.pointer_up(at, gpui_kit::MouseButton::Left, cx);
    })
    .expect("mounted window");
}

/// A linked environment's thread shows its own server's queue, never the primary's, even when
/// both environments have a project with the same id.
#[gpui_kit::test]
fn each_environment_shows_its_own_queue_for_a_shared_project_id(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let mounted = mount(cx);
    let project: conn_state::ProjectShell = conn_contract::from_json(serde_json::json!({
        "id": PROJECT, "title": "Parity on mini", "workspaceRoot": "/Users/mini/parity",
        "defaultModelSelection": null, "scripts": [],
        "createdAt": "2026-11-20T09:00:00.000Z", "updatedAt": "2026-11-22T15:00:00.000Z"
    }))
    .expect("project decodes");
    let thread: conn_state::ThreadShell = conn_contract::from_json(serde_json::json!({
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
    mounted.app.update(cx, |app, cx| {
        app.add_linked_shell_for_test("mini", "mini", mini, cx);
        app.connect_linked_for_test(
            "mini",
            conn_client::ServerConfig {
                http_base_url: url::Url::parse("http://127.0.0.1:9").expect("a URL"),
                credential: conn_client::Credential::Bearer("test-token".to_owned()),
            },
            cx,
        );
    });
    let primary_snapshot = |records: Vec<AnnotationRecord>| conn_client::ClientEvent::Annotations {
        project_id: PROJECT.to_owned(),
        annotations: records,
    };
    let primary = |cx: &mut TestAppContext, records| {
        mounted.app.update(cx, |app, cx| {
            app.apply_event_for_test(primary_snapshot(records), cx);
        });
        settle_timeline(cx, mounted.window);
    };
    let linked = |cx: &mut TestAppContext, records| {
        mounted.app.update(cx, |app, cx| {
            app.apply_linked_event_for_test("mini", primary_snapshot(records), cx);
        });
        settle_timeline(cx, mounted.window);
    };
    let waiting = |n| Some(AnnotationBanner::Waiting { waiting: n });

    // The primary thread: the primary server's queue.
    primary(cx, vec![record("p1", AnnotationStatus::Todo, false)]);
    assert_eq!(mounted.banner(cx), waiting(1));

    // mini's thread of the same project id: none of the primary's queue.
    mounted.app.update(cx, |app, cx| {
        app.set_thread_for_test(
            "thread-mini".to_owned(),
            conn_state::ThreadState::new("thread-mini"),
            cx,
        );
    });
    settle_timeline(cx, mounted.window);
    assert_eq!(mounted.banner(cx), None, "no stale primary queue");
    primary(
        cx,
        vec![
            record("p1", AnnotationStatus::Todo, false),
            record("p2", AnnotationStatus::Todo, false),
            record("p3", AnnotationStatus::Todo, false),
        ],
    );
    assert_eq!(
        mounted.banner(cx),
        None,
        "the primary's update is not mini's"
    );
    linked(
        cx,
        vec![
            record("m1", AnnotationStatus::Todo, false),
            record("m2", AnnotationStatus::Todo, false),
        ],
    );
    assert_eq!(mounted.banner(cx), waiting(2), "mini's own queue");

    // Back on the primary thread: its own queue again, and mini's updates stay out.
    mounted.select(cx, THREAD);
    assert_eq!(mounted.banner(cx), None, "no stale mini queue");
    primary(cx, vec![record("p1", AnnotationStatus::Todo, false)]);
    assert_eq!(mounted.banner(cx), waiting(1));
    linked(cx, vec![record("m1", AnnotationStatus::Todo, false)]);
    assert_eq!(mounted.banner(cx), waiting(1));
}
