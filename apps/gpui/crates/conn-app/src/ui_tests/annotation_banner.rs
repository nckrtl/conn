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
        queued_thread_id: None,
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

/// What a loopback server heard from the app.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Seen {
    /// Any request, by tag.
    Tag(String),
    /// An `orchestration.dispatchCommand` payload.
    Dispatch(serde_json::Value),
    /// `annotations.subscribe` for a project.
    Subscribe(String),
    /// An interrupt that ends a project's `annotations.subscribe` stream.
    Cancel(String),
    /// `annotations.create` for a project.
    Create(String),
    /// `annotations.remove` for a project.
    Remove(String),
}

/// How a loopback server answers `orchestration.dispatchCommand`.
#[derive(Clone, Copy)]
pub(super) enum DispatchReply {
    Accept,
    /// A refusal, after `delay`.
    Refuse(std::time::Duration),
}

/// A loopback `conn-server` that reports what it hears and answers commands and annotation
/// calls; annotation streams stay open without items.
pub(super) fn spawn_mock_server(
    reply: DispatchReply,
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
                            let project = req.payload["projectId"]
                                .as_str()
                                .unwrap_or_default()
                                .to_owned();
                            let ok = |request_id, value| conn_ws::FromServer::Exit {
                                request_id,
                                exit: conn_ws::Exit::success(value),
                            };
                            match req.tag.as_str() {
                                "orchestration.dispatchCommand" => {
                                    let _ = seen.send(Seen::Dispatch(req.payload));
                                    match reply {
                                        DispatchReply::Accept => {
                                            let _ = out_tx.send(ok(
                                                req.id,
                                                serde_json::json!({"sequence": 1}),
                                            ));
                                        }
                                        DispatchReply::Refuse(delay) => {
                                            let out_tx = out_tx.clone();
                                            tokio::spawn(async move {
                                                tokio::time::sleep(delay).await;
                                                let _ = out_tx.send(conn_ws::FromServer::Exit {
                                                    request_id: req.id,
                                                    exit: conn_ws::Exit::fail(serde_json::json!({
                                                        "_tag": "OrchestrationDispatchCommandError",
                                                        "message": "thread is archived",
                                                    })),
                                                });
                                            });
                                        }
                                    }
                                }
                                "annotations.subscribe" => {
                                    let _ = seen.send(Seen::Subscribe(project.clone()));
                                    streams.insert(req.id, project);
                                }
                                "annotations.create" => {
                                    let _ = seen.send(Seen::Create(project));
                                    let _ = out_tx.send(ok(req.id, serde_json::json!({})));
                                }
                                "annotations.remove" => {
                                    let _ = seen.send(Seen::Remove(project));
                                    let _ = out_tx.send(ok(req.id, serde_json::json!({})));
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
        match seen.recv_timeout(std::time::Duration::from_millis(25)) {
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

/// Moves whatever the server heard by now into `log`.
fn drain(seen: &std::sync::mpsc::Receiver<Seen>, log: &mut Vec<Seen>) {
    log.extend(seen.try_iter());
}

/// The kitchen sink against a loopback server, with `records` in `thread-selected`'s queue.
fn mount_with_server(
    cx: &mut TestAppContext,
    reply: DispatchReply,
    records: Vec<AnnotationRecord>,
) -> (Mounted, std::sync::mpsc::Receiver<Seen>) {
    cx.executor().allow_parking();
    let (http_base_url, seen) = spawn_mock_server(reply);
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
    let mounted = Mounted { window, app, chat };
    mounted.set_queue(cx, records);
    (mounted, seen)
}

/// The next `orchestration.dispatchCommand` payload the server heard.
fn next_dispatch(
    cx: &mut TestAppContext,
    seen: &std::sync::mpsc::Receiver<Seen>,
) -> serde_json::Value {
    match wait_for(cx, seen, &mut Vec::new(), |event| {
        matches!(event, Seen::Dispatch(_))
    }) {
        Seen::Dispatch(command) => command,
        other => unreachable!("waited for a dispatch, got {other:?}"),
    }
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
        DispatchReply::Accept,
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
    let (mounted, dispatched) = mount_with_server(
        cx,
        DispatchReply::Refuse(std::time::Duration::ZERO),
        vec![record("a", AnnotationStatus::Todo, false)],
    );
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

/// A second Send while the first waits for the server (the Browser popover still offers it)
/// starts no second prompt, so a refusal of the first puts the annotations back for good.
#[gpui_kit::test]
fn a_second_send_while_the_first_waits_does_not_lose_a_refusal(cx: &mut TestAppContext) {
    let (mounted, seen) = mount_with_server(
        cx,
        DispatchReply::Refuse(std::time::Duration::from_millis(400)),
        vec![record("a", AnnotationStatus::Todo, false)],
    );
    mounted.click(cx, "chat-annotations-banner-send");
    assert_eq!(mounted.banner(cx), None, "the strip waits for the server");
    let mut log = Vec::new();
    wait_for(cx, &seen, &mut log, |event| {
        matches!(event, Seen::Dispatch(_))
    });
    // The popover's Send, while the first prompt is still unanswered.
    mounted.app.update(cx, |app, cx| {
        app.annotation_action_for_test(
            crate::panels::annotations::AnnotationAction::SendWaiting,
            cx,
        );
    });
    assert!(
        settle_until(cx, &mounted, |cx| mounted.banner(cx).is_some()),
        "Send comes back once the server refuses"
    );
    // Long enough for a second refusal, had a second prompt gone out.
    for _ in 0..60 {
        settle_timeline(cx, mounted.window);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    drain(&seen, &mut log);
    let dispatches = log
        .iter()
        .filter(|event| matches!(event, Seen::Dispatch(_)))
        .count();
    assert_eq!(dispatches, 1, "one prompt at a time: {log:?}");
    assert_eq!(
        mounted.banner(cx),
        Some(AnnotationBanner::Waiting { waiting: 1 })
    );
    assert!(mounted.rendered(cx), "Send stays after the refusal");
    assert!(
        mounted
            .app
            .read_with(cx, |app, _| app.annotation_last_sent_for_test(THREAD))
            .is_empty()
    );
}

/// A refused annotation prompt puts Send back and nothing in a composer: the original thread's
/// draft survives as typed, even when the user moved to another thread before the refusal.
#[gpui_kit::test]
fn a_refused_send_after_switching_threads_leaves_the_draft_alone(cx: &mut TestAppContext) {
    const DRAFT: &str = "half-typed reply";
    let (mounted, seen) = mount_with_server(
        cx,
        DispatchReply::Refuse(std::time::Duration::from_millis(400)),
        vec![record("a", AnnotationStatus::Todo, false)],
    );
    let composer = mounted
        .chat
        .read_with(cx, |chat, _| chat.composer_for_test());
    let draft = |cx: &mut TestAppContext| {
        composer.read_with(cx, |composer, cx| composer.draft_text_for_test(cx))
    };
    cx.update_window(mounted.window, |_, window, cx| {
        composer.update(cx, |composer, cx| {
            composer.set_text_for_test(DRAFT, window, cx);
        });
    })
    .expect("mounted window");
    settle_timeline(cx, mounted.window);

    mounted.click(cx, "chat-annotations-banner-send");
    wait_for(cx, &seen, &mut Vec::new(), |event| {
        matches!(event, Seen::Dispatch(_))
    });
    // Away to another thread before the server refuses.
    let open = |cx: &mut TestAppContext, thread_id: &str| {
        mounted
            .app
            .update(cx, |app, cx| app.select_thread(thread_id, cx));
        settle_timeline(cx, mounted.window);
    };
    open(cx, "thread-pinned");
    for _ in 0..60 {
        settle_timeline(cx, mounted.window);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(
        mounted
            .app
            .read_with(cx, |app, _| !app.annotation_sends_pending_for_test()),
        "the refusal arrived"
    );
    assert_eq!(draft(cx), "", "the other thread's composer stays empty");
    // The original thread's parked composer draft holds no generated prompt.
    let parked = composer.read_with(cx, |composer, _| {
        composer.parked_text_for_test(&format!("thread:{THREAD}"))
    });
    assert!(
        parked.as_deref().is_none_or(|text| text == DRAFT),
        "the parked draft is untouched: {parked:?}"
    );

    open(cx, THREAD);
    assert_eq!(draft(cx), DRAFT, "the original draft survives unchanged");
    assert_eq!(
        mounted.banner(cx),
        Some(AnnotationBanner::Waiting { waiting: 1 }),
        "Send is back"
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

/// mini's shell: a project with the primary's project id, and its thread `thread-mini`.
fn mini_shell() -> conn_state::ShellState {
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
    mini
}

/// A linked environment's thread shows its own server's queue, never the primary's, even when
/// both environments have a project with the same id.
#[gpui_kit::test]
fn each_environment_shows_its_own_queue_for_a_shared_project_id(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let mounted = mount(cx);
    let mini = mini_shell();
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

    // A snapshot of a connection to mini that was since replaced changes nothing.
    mounted.app.update(cx, |app, cx| {
        let current = app
            .linked_generation_for_test("mini")
            .expect("mini is held");
        let stale = conn_client::environments::EnvironmentEvent {
            environment_id: "mini".to_owned(),
            generation: current.wrapping_sub(1),
            event: primary_snapshot(vec![record("m9", AnnotationStatus::Todo, false)]),
        };
        app.apply_linked_batch(vec![stale], cx);
    });
    settle_timeline(cx, mounted.window);
    assert_eq!(
        mounted.banner(cx),
        waiting(2),
        "a stale connection's queue is dropped"
    );

    // Back on the primary thread: its own queue again, and mini's updates stay out.
    mounted.select(cx, THREAD);
    assert_eq!(mounted.banner(cx), None, "no stale mini queue");
    primary(cx, vec![record("p1", AnnotationStatus::Todo, false)]);
    assert_eq!(mounted.banner(cx), waiting(1));
    linked(cx, vec![record("m1", AnnotationStatus::Todo, false)]);
    assert_eq!(mounted.banner(cx), waiting(1));
}

fn select_mini(cx: &mut TestAppContext, mounted: &Mounted) {
    mounted.app.update(cx, |app, cx| {
        app.set_thread_for_test(
            "thread-mini".to_owned(),
            conn_state::ThreadState::new("thread-mini"),
            cx,
        );
    });
    settle_timeline(cx, mounted.window);
}

/// Annotates, and then removes the annotation, as the Browser overlay and popover do. Each call
/// is waited for on `server`, so their order on the wire is fixed.
fn create_and_remove(
    cx: &mut TestAppContext,
    mounted: &Mounted,
    server: &std::sync::mpsc::Receiver<Seen>,
    log: &mut Vec<Seen>,
) {
    use crate::panels::annotations::AnnotationAction;
    let capture: conn_contract::AnnotationCapture = conn_contract::from_json(serde_json::json!({
        "id": "capture-1", "comment": "Tighten the header", "timestamp": 1.0
    }))
    .expect("a capture decodes");
    mounted.app.update(cx, |app, cx| {
        app.annotation_action_for_test(AnnotationAction::Create(capture), cx);
    });
    wait_for(cx, server, log, |e| *e == Seen::Create(PROJECT.to_owned()));
    mounted.app.update(cx, |app, cx| {
        app.annotation_action_for_test(
            AnnotationAction::Remove {
                ids: vec!["capture-1".to_owned()],
            },
            cx,
        );
    });
    wait_for(cx, server, log, |e| *e == Seen::Remove(PROJECT.to_owned()));
}

/// The annotation traffic among what a server heard.
fn annotation_traffic(log: &[Seen]) -> Vec<Seen> {
    log.iter()
        .filter(|event| !matches!(event, Seen::Tag(_) | Seen::Dispatch(_)))
        .cloned()
        .collect()
}

/// Two environments with the same project id: the queue follows, and annotations are created and
/// removed on, the server of the open thread's environment only.
#[gpui_kit::test]
fn annotation_calls_go_to_the_open_threads_environment_for_a_shared_project_id(
    cx: &mut TestAppContext,
) {
    let (mounted, primary) = mount_with_server(cx, DispatchReply::Accept, Vec::new());
    let (mini_url, mini) = spawn_mock_server(DispatchReply::Accept);
    mounted.app.update(cx, |app, cx| {
        app.add_linked_shell_for_test("mini", "mini", mini_shell(), cx);
        app.connect_linked_for_test("mini", server_config(mini_url), cx);
    });
    let (mut on_primary, mut on_mini) = (Vec::new(), Vec::new());
    let project = PROJECT.to_owned();

    // The primary thread follows, and writes to, the primary server.
    wait_for(cx, &primary, &mut on_primary, |e| {
        *e == Seen::Subscribe(project.clone())
    });
    on_primary.clear();
    create_and_remove(cx, &mounted, &primary, &mut on_primary);

    // mini's thread: the primary stream ends, mini's starts, and the calls go to mini.
    select_mini(cx, &mounted);
    wait_for(cx, &primary, &mut on_primary, |e| {
        *e == Seen::Cancel(project.clone())
    });
    wait_for(cx, &mini, &mut on_mini, |e| {
        *e == Seen::Subscribe(project.clone())
    });
    create_and_remove(cx, &mounted, &mini, &mut on_mini);

    // Back on the primary thread.
    mounted.select(cx, THREAD);
    wait_for(cx, &mini, &mut on_mini, |e| {
        *e == Seen::Cancel(project.clone())
    });
    wait_for(cx, &primary, &mut on_primary, |e| {
        *e == Seen::Subscribe(project.clone())
    });
    create_and_remove(cx, &mounted, &primary, &mut on_primary);

    for _ in 0..20 {
        cx.run_until_parked();
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    drain(&primary, &mut on_primary);
    drain(&mini, &mut on_mini);
    let p = |make: fn(String) -> Seen| make(PROJECT.to_owned());
    assert_eq!(
        annotation_traffic(&on_primary),
        vec![
            p(Seen::Create),
            p(Seen::Remove),
            p(Seen::Cancel),
            p(Seen::Subscribe),
            p(Seen::Create),
            p(Seen::Remove),
        ],
        "the primary server hears only its own thread's annotation calls"
    );
    assert_eq!(
        annotation_traffic(&on_mini),
        vec![
            p(Seen::Subscribe),
            p(Seen::Create),
            p(Seen::Remove),
            p(Seen::Cancel),
        ],
        "mini hears only its own thread's annotation calls"
    );
}
