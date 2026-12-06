//! Composer tests: popups, new threads, attachments, the context strip, pending questions and secrets.

use std::time::Duration;

use conn_client::{ClientEvent, Connection, ConnectionStatus, Credential, ServerConfig};
use conn_state::TimelineEntry;
use futures::{SinkExt as _, StreamExt as _};
use gpui_kit::test::{TestEventExt as _, TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{AppContext as _, MouseButton, TestAppContext, Window};
use serde_json::json;
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

use crate::live::RT;

use super::{
    TEST_WINDOW_HEIGHT, center_by_label_contains, click_row, has_label, kitchen_sink_shell,
    kitchen_sink_thread, kitchen_sink_thread_question_in_front, mount_app, mount_app_with_server,
    mount_with_agent_node, mount_with_right_panel, render_twice, spawn_scratch_server,
    two_project_shell, wait_for_tag,
};

#[gpui_kit::test]
fn composer_popups_model_picker_and_plan_mode_render_cleanly(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.set_thread_for_test("thread-selected".to_owned(), kitchen_sink_thread(), cx);
        });
    });

    let _ = cx.update_window(window, |_, window, cx| {
        let picker_pt = center_by_label_contains(window, cx, "claude-sonnet-4-6");
        window.pointer_move(picker_pt, None, cx);
        window.pointer_down(picker_pt, MouseButton::Left, cx);
        window.pointer_up(picker_pt, MouseButton::Left, cx);
        window.render_frame(cx);
    });
    cx.run_until_parked();
    let _ = cx.update_window(window, |_, window, cx| {
        window.press("escape", cx);
        window.render_frame(cx);
    });
    cx.run_until_parked();
    let _ = cx.update_window(window, |_, window, cx| {
        // Default mode hides the Build/Plan chip in the footer (Conn `ComposerControlsBar`);
        // entering Plan mode surfaces the active Plan badge, and clicking it exits back to default.
        let chat = app.read(cx).chat_for_test();
        let composer = chat.read(cx).composer_for_test();
        composer.update(cx, |c, cx| c.toggle_interaction_mode(cx));
        window.render_frame(cx);
        let plan_pt = center_by_label_contains(window, cx, "plan mode");
        window.pointer_move(plan_pt, None, cx);
        window.pointer_down(plan_pt, MouseButton::Left, cx);
        window.pointer_up(plan_pt, MouseButton::Left, cx);
        window.render_frame(cx);
        assert!(
            !has_label(
                window,
                cx,
                "Plan mode. Click to return to normal build mode"
            ),
            "clicking active Plan badge must return to default mode and hide the chip"
        );
    });
}

/// The launch connection asks for the provider catalog, or the composer's picker stays empty
/// until the user switches servers. With no primary agent Node in the fleet (or Orbit off),
/// General opens on the primary connection.
#[gpui_kit::test]
async fn new_thread_uses_the_primary_scratch_project_and_launches_the_first_message(
    cx: &mut TestAppContext,
) {
    cx.executor().allow_parking();
    let (http_base_url, tags_rx, mut launch_rx) = spawn_scratch_server("primary-scratch");
    let (window, app) = mount_app_with_server(
        cx,
        Some(crate::live::StartupServer {
            config: ServerConfig {
                http_base_url,
                credential: Credential::Bearer("test-token".to_owned()),
            },
            label: None,
            orbit_server_id: None,
        }),
    );

    wait_for_tag(&tags_rx, "subscribeServerConfig");

    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(two_project_shell(), cx);
            app.set_thread_for_test("thread-selected".to_owned(), kitchen_sink_thread(), cx);
        });
    });
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        let filter = window.find_by_label("Filter by project").bounds();
        let new_thread = window.find_by_label("New thread").bounds();
        // One rounded group, 2px apart (`thread_list.rs`, the browser toolbar's gap).
        assert_eq!(filter.right() + gpui_kit::px(2.0), new_thread.left());
    })
    .expect("sidebar actions");
    click_row(cx, window, "New thread", MouseButton::Left);
    cx.condition(&app, |app, _| app.open_draft_for_test().is_some())
        .await;
    assert_eq!(
        cx.read(|cx| app.read(cx).open_draft_for_test().expect("General draft").1),
        "primary-scratch"
    );
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        assert!(
            window
                .try_find_by_label("What should we work on?")
                .is_some()
        );
        assert!(window.try_find_by_label("Thread context").is_none());
        app.update(cx, |app, cx| {
            app.select_model("codex", "test-model", None, cx);
            app.send_prompt("Help with Mini".into(), cx);
        });
    })
    .expect("send in draft");
    let launch = launch_rx.recv().await.expect("launch request");
    assert_eq!(launch["projectId"], "primary-scratch");
    assert_eq!(launch["workspaceStrategy"], json!({"type":"root"}));
    assert_eq!(launch["modelSelection"]["model"], "test-model");
    assert_eq!(launch["initialMessage"]["text"], "Help with Mini");
}

/// The fleet's primary agent Node is connected as a linked environment: New thread opens
/// General there and the first message launches on its connection, while the primary connection
/// (another Node) stays the app's own.
#[gpui_kit::test]
async fn new_thread_starts_general_on_the_primary_agent_node(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let (primary_url, primary_tags, mut primary_launch) = spawn_scratch_server("nick-scratch");
    let (agent_url, agent_tags, mut agent_launch) = spawn_scratch_server("agent-scratch");
    let (window, app) = mount_with_agent_node(cx, primary_url, &primary_tags, agent_url);
    wait_for_tag(&agent_tags, "subscribeServerConfig");
    for _ in 0..200 {
        cx.run_until_parked();
        if cx.read(|cx| app.read(cx).linked_connected_for_test("agent")) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    let start = cx
        .update_window(window, |_, window, cx| {
            app.update(cx, |app, cx| app.start_general_draft(Some(window), cx))
        })
        .expect("test window");
    let draft_id = start.await.expect("opened General draft");
    assert_eq!(
        cx.read(|cx| app.read(cx).open_draft_for_test()),
        Some((draft_id, "agent-scratch".to_owned()))
    );
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.select_model("codex", "test-model", None, cx);
            app.send_prompt("Help with Mini".into(), cx);
        })
    });
    let launch = agent_launch.recv().await.expect("launch on the agent Node");
    assert_eq!(launch["projectId"], "agent-scratch");
    assert_eq!(launch["initialMessage"]["text"], "Help with Mini");
    assert!(primary_launch.try_recv().is_err());
    assert!(
        primary_tags
            .try_iter()
            .all(|tag| tag != "projects.ensureScratch"),
        "the primary connection makes no General project"
    );
    // Before the agent's shell lists the new thread, follow-ups still go to the agent Node.
    let mut owner = None;
    for _ in 0..200 {
        cx.run_until_parked();
        owner = cx.read(|cx| {
            app.read(cx)
                .linked_environment_of_thread("agent-scratch-thread")
                .map(str::to_owned)
        });
        if owner.is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert_eq!(owner.as_deref(), Some("agent"));
}

/// An agent Node that is not connected (here, nothing listens on its port) never takes General:
/// New thread opens it on the primary connection, as it did before agent Nodes.
#[gpui_kit::test]
async fn new_thread_falls_back_to_the_primary_while_the_agent_node_is_unreachable(
    cx: &mut TestAppContext,
) {
    cx.executor().allow_parking();
    let (primary_url, primary_tags, mut primary_launch) = spawn_scratch_server("nick-scratch");
    let closed_port = std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|listener| listener.local_addr())
        .map(|addr| addr.port())
        .expect("free loopback port");
    let agent_url = url::Url::parse(&format!("http://127.0.0.1:{closed_port}")).expect("agent URL");
    let (window, app) = mount_with_agent_node(cx, primary_url, &primary_tags, agent_url);
    cx.run_until_parked();
    assert!(!cx.read(|cx| app.read(cx).linked_connected_for_test("agent")));

    let start = cx
        .update_window(window, |_, window, cx| {
            app.update(cx, |app, cx| app.start_general_draft(Some(window), cx))
        })
        .expect("test window");
    let draft_id = start.await.expect("opened General draft");
    assert_eq!(
        cx.read(|cx| app.read(cx).open_draft_for_test()),
        Some((draft_id, "nick-scratch".to_owned()))
    );
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.select_model("codex", "test-model", None, cx);
            app.send_prompt("Help with Mini".into(), cx);
        })
    });
    let launch = primary_launch.recv().await.expect("launch on the primary");
    assert_eq!(launch["projectId"], "nick-scratch");
}

#[gpui_kit::test]
fn composer_attach_file_uploads_via_background_tokio_runtime(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let (window, app) = mount_app(cx);

    // Start a loopback mock WS + HTTP attachment server on `live::RT`.
    let addr = RT.block_on(async {
        let listener = match TcpListener::bind("127.0.0.1:0").await {
            Ok(l) => l,
            Err(err) => panic!("failed to bind loopback listener: {err}"),
        };
        let addr = match listener.local_addr() {
            Ok(a) => a,
            Err(err) => panic!("failed to read listener addr: {err}"),
        };
        tokio::spawn(async move {
            while let Ok((mut tcp, _)) = listener.accept().await {
                let mut peek = [0u8; 4096];
                let Ok(n) = tcp.peek(&mut peek).await else {
                    continue;
                };
                let head = String::from_utf8_lossy(&peek[..n]);
                if head.starts_with("POST /api/attachments/upload/") {
                    tokio::spawn(async move {
                        let mut raw = Vec::new();
                        let mut buf = [0u8; 4096];
                        let header_end = loop {
                            let Ok(read) = tcp.read(&mut buf).await else {
                                return;
                            };
                            if read == 0 {
                                return;
                            }
                            raw.extend_from_slice(&buf[..read]);
                            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                                break pos + 4;
                            }
                        };
                        let headers = String::from_utf8_lossy(&raw[..header_end]).into_owned();
                        let content_len = headers
                            .lines()
                            .find_map(|line| {
                                let (k, v) = line.split_once(':')?;
                                k.eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        while raw.len() < header_end + content_len {
                            let Ok(read) = tcp.read(&mut buf).await else {
                                break;
                            };
                            if read == 0 {
                                break;
                            }
                            raw.extend_from_slice(&buf[..read]);
                        }
                        let _ = tcp
                            .write_all(
                                b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}",
                            )
                            .await;
                    });
                    continue;
                }
                tokio::spawn(async move {
                    let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
                        return;
                    };
                    while let Some(Ok(Message::Text(text))) = ws.next().await {
                        let Ok(frames) = conn_ws::decode_client_message(&text) else {
                            continue;
                        };
                        for frame in frames {
                            if let conn_ws::FromClient::Request(req) = frame
                                && req.tag == "attachments.createUploadUrl"
                            {
                                let reply = conn_ws::FromServer::Exit {
                                    request_id: req.id,
                                    exit: conn_ws::Exit::success(json!({
                                        "attachmentId": "att-gpui-test-1",
                                        "relativeUrl": "/api/attachments/upload/tok-gpui",
                                        "expiresAt": 1_900_000_000_000_i64
                                    })),
                                };
                                let _ = ws
                                    .send(Message::Text(
                                        conn_ws::encode_server_frame(&reply).into(),
                                    ))
                                    .await;
                            }
                        }
                    }
                });
            }
        });
        addr
    });

    let base_url = match url::Url::parse(&format!("http://{addr}")) {
        Ok(url) => url,
        Err(err) => panic!("invalid loopback URL: {err}"),
    };
    let (conn, mut events) = Connection::start(
        ServerConfig {
            http_base_url: base_url,
            credential: Credential::Bearer("test-token".to_owned()),
        },
        RT.handle(),
    );

    // Wait for the WebSocket client to reach Connected status.
    RT.block_on(async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Some(ClientEvent::Status(ConnectionStatus::Connected))) =
                tokio::time::timeout(Duration::from_secs(1), events.recv()).await
            {
                return;
            }
        }
        panic!("mock connection did not reach Connected status");
    });

    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    let composer = cx.read(|cx| chat.read(cx).composer_for_test());
    cx.update(|cx| {
        chat.update(cx, |chat, cx| chat.set_connection(Some(conn), cx));
    });

    // Write a tiny PNG temp file and attach it from GPUI's main executor (no Tokio runtime entered).
    assert!(
        tokio::runtime::Handle::try_current().is_err(),
        "GPUI test thread must not have an entered Tokio runtime"
    );
    let tmp_png =
        std::env::temp_dir().join(format!("conn-gpui-test-attach-{}.png", std::process::id()));
    let png_bytes = [0x89_u8, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    if let Err(err) = std::fs::write(&tmp_png, png_bytes) {
        panic!("failed to write temp PNG: {err}");
    }

    let _ = cx.update_window(window, |_, window, cx| {
        app.update(cx, |app, cx| {
            app.attach_paths_to_composer(vec![tmp_png.clone()], window, cx);
        });
        window.render_frame(cx);
    });

    // Pump GPUI's async task queue until the background Tokio HTTP upload resolves back to Ready.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut ready = false;
    while std::time::Instant::now() < deadline {
        cx.run_until_parked();
        let states = cx.read(|cx| composer.read(cx).attachment_states_for_test());
        if states.iter().any(|(_, st)| st == "ready:att-gpui-test-1") {
            ready = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let _ = std::fs::remove_file(&tmp_png);

    let final_states = cx.read(|cx| composer.read(cx).attachment_states_for_test());
    assert!(
        ready,
        "expected attached PNG to reach ready:att-gpui-test-1 on GPUI executor, got {final_states:?}"
    );
}

/// A loopback Conn server that hands out `attachment_id` and answers its first `fail_first`
/// uploads with a 500. Returns its address and how many uploads reached it.
fn upload_mock_server(
    attachment_id: &'static str,
    fail_first: usize,
) -> (
    std::net::SocketAddr,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let uploads = std::sync::Arc::new(AtomicUsize::new(0));
    let counter = std::sync::Arc::clone(&uploads);
    let addr = RT.block_on(async move {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback listener");
        let addr = listener.local_addr().expect("listener addr");
        tokio::spawn(async move {
            while let Ok((mut tcp, _)) = listener.accept().await {
                let mut peek = [0u8; 4096];
                let Ok(n) = tcp.peek(&mut peek).await else {
                    continue;
                };
                let head = String::from_utf8_lossy(&peek[..n]);
                if head.starts_with("POST /api/attachments/upload/") {
                    let seen = counter.fetch_add(1, Ordering::SeqCst);
                    tokio::spawn(async move {
                        let mut raw = Vec::new();
                        let mut buf = [0u8; 4096];
                        let header_end = loop {
                            let Ok(read) = tcp.read(&mut buf).await else {
                                return;
                            };
                            if read == 0 {
                                return;
                            }
                            raw.extend_from_slice(&buf[..read]);
                            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                                break pos + 4;
                            }
                        };
                        let headers = String::from_utf8_lossy(&raw[..header_end]).into_owned();
                        let content_len = headers
                            .lines()
                            .find_map(|line| {
                                let (k, v) = line.split_once(':')?;
                                k.eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse::<usize>().ok())
                                    .flatten()
                            })
                            .unwrap_or(0);
                        while raw.len() < header_end + content_len {
                            let Ok(read) = tcp.read(&mut buf).await else {
                                break;
                            };
                            if read == 0 {
                                break;
                            }
                            raw.extend_from_slice(&buf[..read]);
                        }
                        let reply: &[u8] = if seen < fail_first {
                            b"HTTP/1.1 500 Internal Server Error\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}"
                        } else {
                            b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}"
                        };
                        let _ = tcp.write_all(reply).await;
                    });
                    continue;
                }
                tokio::spawn(async move {
                    let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
                        return;
                    };
                    while let Some(Ok(Message::Text(text))) = ws.next().await {
                        let Ok(frames) = conn_ws::decode_client_message(&text) else {
                            continue;
                        };
                        for frame in frames {
                            if let conn_ws::FromClient::Request(req) = frame
                                && req.tag == "attachments.createUploadUrl"
                            {
                                let reply = conn_ws::FromServer::Exit {
                                    request_id: req.id,
                                    exit: conn_ws::Exit::success(json!({
                                        "attachmentId": attachment_id,
                                        "relativeUrl": format!("/api/attachments/upload/tok-{attachment_id}"),
                                        "expiresAt": 1_900_000_000_000_i64
                                    })),
                                };
                                let _ = ws
                                    .send(Message::Text(
                                        conn_ws::encode_server_frame(&reply).into(),
                                    ))
                                    .await;
                            }
                        }
                    }
                });
            }
        });
        addr
    });
    (addr, uploads)
}

/// A connected client for a [`upload_mock_server`].
fn connect_mock(addr: std::net::SocketAddr) -> Connection {
    let base_url = url::Url::parse(&format!("http://{addr}")).expect("loopback URL");
    let (conn, mut events) = Connection::start(
        ServerConfig {
            http_base_url: base_url,
            credential: Credential::Bearer("test-token".to_owned()),
        },
        RT.handle(),
    );
    RT.block_on(async {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Some(ClientEvent::Status(ConnectionStatus::Connected))) =
                tokio::time::timeout(Duration::from_secs(1), events.recv()).await
            {
                return;
            }
        }
        panic!("mock connection did not reach Connected status");
    });
    conn
}

/// Pumps GPUI until `done` holds, or five seconds pass.
fn pump_until(cx: &mut TestAppContext, mut done: impl FnMut(&mut TestAppContext) -> bool) -> bool {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        cx.run_until_parked();
        if done(cx) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

/// A draft's files upload only to its own thread's server. Moving the chat to a thread on
/// another linked environment must not re-upload a parked draft's failed file there: that id
/// is unknown to the draft's own server, which then refuses the send.
#[gpui_kit::test]
fn a_parked_draft_never_uploads_to_another_server(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let (window, app) = mount_app(cx);
    let (addr_a, uploads_a) = upload_mock_server("att-on-a", 1);
    let (addr_b, uploads_b) = upload_mock_server("att-on-b", 0);
    let conn_a = connect_mock(addr_a);
    let conn_b = connect_mock(addr_b);
    let server_a = format!("http://{addr_a}/");
    let server_b = format!("http://{addr_b}/");

    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    let composer = cx.read(|cx| chat.read(cx).composer_for_test());
    let show = |cx: &mut TestAppContext, server: &str, conn: &Connection, key: &str| {
        let _ = cx.update_window(window, |_, window, cx| {
            chat.update(cx, |chat, cx| {
                chat.set_environment_key(Some(server.to_owned()));
                chat.set_connection(Some(conn.clone()), cx);
            });
            composer.update(cx, |c, cx| c.sync_draft_key(Some(key), window, cx));
        });
    };

    // A thread on A: the file's first upload fails there.
    show(cx, &server_a, &conn_a, "thread:on-a");
    let tmp = std::env::temp_dir().join(format!("conn-gpui-parked-{}.txt", std::process::id()));
    std::fs::write(&tmp, b"hello").expect("write temp file");
    let _ = cx.update_window(window, |_, window, cx| {
        composer.update(cx, |c, cx| c.attach_paths(vec![tmp.clone()], window, cx));
    });
    let failed = pump_until(cx, |cx| {
        cx.read(|cx| composer.read(cx).attachment_states_for_test())
            .iter()
            .any(|(_, st)| st.starts_with("error:"))
    });
    let _ = std::fs::remove_file(&tmp);
    assert!(failed, "the first upload to A fails");

    // Open a thread on B: A's parked draft keeps its failed file and B gets nothing.
    show(cx, &server_b, &conn_b, "thread:on-b");
    pump_until(cx, |_| false);
    assert_eq!(
        uploads_b.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "a draft of A must never upload to B"
    );
    let parked = cx.read(|cx| {
        composer
            .read(cx)
            .parked_attachment_states_for_test("thread:on-a")
    });
    assert!(
        parked.iter().all(|(_, st)| !st.starts_with("ready:")),
        "A's parked file holds no upload id from B: {parked:?}"
    );

    // Back on A, the file uploads again to A and gets A's id.
    show(cx, &server_a, &conn_a, "thread:on-a");
    let ready = pump_until(cx, |cx| {
        cx.read(|cx| composer.read(cx).attachment_states_for_test())
            .iter()
            .any(|(_, st)| st == "ready:att-on-a")
    });
    let states = cx.read(|cx| composer.read(cx).attachment_states_for_test());
    assert!(
        ready,
        "A's file uploads to A when its thread opens again: {states:?}"
    );
    assert_eq!(uploads_a.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert_eq!(uploads_b.load(std::sync::atomic::Ordering::SeqCst), 0);
}

#[gpui_kit::test]
fn composer_keeps_bottom_breathing_room_and_context_strip_layout(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.set_thread_for_test("thread-selected".to_owned(), kitchen_sink_thread(), cx);
        });
    });

    // 1. Active thread with default `persistComposerContextStrip = false`: the composer card must
    // sit above the 16px bottom spacer (the sidebar's last line bottom) + ~4.5px shell
    // inset/border (never slammed flush against the bottom of the window).
    const SHELL_BOTTOM_CHROME_PX: f32 = 4.5;
    let _ = cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        let card = window.find_by_label("Message input card");
        let bottom_gap = TEST_WINDOW_HEIGHT - f32::from(card.bounds().bottom());
        assert!(
            (19.5..=22.0).contains(&bottom_gap),
            "composer card must keep 16px bottom breathing room + ~4.5px shell inset (got {bottom_gap:.1}px)"
        );
        assert!(
            window.try_find_by_label("Thread context").is_none(),
            "context strip stays hidden on active threads while persist_composer_context_strip is false"
        );
    });

    // 2. Enabling `persist_composer_context_strip` renders the branch/worktree row below the
    // composer card with symmetric 9px margins above and below (not stacked on top of the 20px
    // no-strip spacer).
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_persist_composer_context_strip(true, cx);
        });
    });
    let _ = cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        let card = window.find_by_label("Message input card");
        let strip = window.find_by_label("Thread context");
        let top_gap = f32::from(strip.bounds().top()) - f32::from(card.bounds().bottom());
        let bottom_gap =
            (TEST_WINDOW_HEIGHT - SHELL_BOTTOM_CHROME_PX) - f32::from(strip.bounds().bottom());
        assert!(
            (8.0..=10.5).contains(&top_gap),
            "context strip top margin should be ~9px (got {top_gap:.1}px)"
        );
        assert!(
            (8.0..=10.5).contains(&bottom_gap),
            "context strip bottom margin should be ~9px without excessive padding (got {bottom_gap:.1}px)"
        );
        assert!(
            (top_gap - bottom_gap).abs() <= 1.5,
            "context strip vertical margins must be symmetric (top {top_gap:.1}px vs bottom {bottom_gap:.1}px)"
        );
    });

    // The same setting applies only after the thread has started.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.open_project_draft("proj-parity".to_owned(), None, cx);
        });
    });
    let _ = cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        let hero = window.find("chat-draft-hero");
        let card = window.find_by_label("Message input card");
        assert!(window.try_find_by_label("Thread context").is_none());
        assert!(
            window
                .try_find_by_label("What should we work on?")
                .is_some()
        );
        assert!(window.try_find_by_label("Attach files").is_some());
        assert!(window.try_find_by_label("Project: conn-gpui").is_none());
        let above = f32::from(card.bounds().top()) - f32::from(hero.bounds().top());
        let below = f32::from(hero.bounds().bottom()) - f32::from(card.bounds().bottom());
        assert!(
            (above - below).abs() <= 2.0,
            "draft composer must be vertically centered (above {above:.1}px vs below {below:.1}px)"
        );
    });
}

#[gpui_kit::test]
fn pending_question_card_sits_above_the_composer_and_digits_pick_its_options(
    cx: &mut TestAppContext,
) {
    let (window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.set_thread_for_test(
                "thread-selected".to_owned(),
                kitchen_sink_thread_question_in_front(),
                cx,
            );
        });
    });
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    let selected = |window: &mut Window, cx: &mut gpui_kit::App, label: &str| {
        window.render_frame(cx);
        window.find_by_label(label).selected()
    };
    let _ = cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        // The question is the front card of the request stack, with the pending secret request
        // waiting behind it: two requests, one card showing behind the front one.
        assert_eq!(chat.read(cx).request_stack_for_test(), (2, 1));
        // Its options sit clear of the composer card.
        let card = window.find_by_label("Message input card").bounds();
        let headless = window.find_by_label("Headless").bounds();
        assert!(
            headless.bottom() <= card.top(),
            "the question's options {headless:?} must sit above the composer card {card:?}"
        );
        assert_eq!(selected(window, cx, "VMPal"), Some(false));
        assert_eq!(selected(window, cx, "Headless"), Some(false));

        // With the keyboard in the composer's editor, digits are text, not shortcuts.
        chat.update(cx, |chat, cx| chat.focus_composer(window, cx));
        window.render_frame(cx);
        window.press("2", cx);
        assert_eq!(
            selected(window, cx, "Headless"),
            Some(false),
            "a digit typed in the editor must not pick an option"
        );
        // The typed digit is the answer now, so no option shows as picked until it is removed.
        window.press("backspace", cx);

        // With it on the panel, they pick: the number is the option, and a modified digit,
        // a number past the last option and a shifted digit do nothing.
        let vmpal = window.find_by_label("VMPal").bounds().center();
        window.pointer_move(vmpal, None, cx);
        window.pointer_down(vmpal, MouseButton::Left, cx);
        window.pointer_up(vmpal, MouseButton::Left, cx);
        assert_eq!(selected(window, cx, "VMPal"), Some(true));
        // `⌘3` is the open thread's own jump (the third row), so it opens nothing else.
        window.press("cmd-3", cx);
        window.press("3", cx);
        window.press("shift-2", cx);
        assert_eq!(selected(window, cx, "VMPal"), Some(true));
        assert_eq!(selected(window, cx, "Headless"), Some(false));
        window.press("2", cx);
        assert_eq!(selected(window, cx, "Headless"), Some(true));
        assert_eq!(selected(window, cx, "VMPal"), Some(false));
        window.press("1", cx);
        assert_eq!(selected(window, cx, "VMPal"), Some(true));
        assert_eq!(selected(window, cx, "Headless"), Some(false));
    });
}

#[gpui_kit::test]
fn pending_secret_request_is_answered_in_the_stack_with_decline_and_save_below_the_field(
    cx: &mut TestAppContext,
) {
    let (window, app) = mount_app(cx);
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    let mut thread = kitchen_sink_thread();
    thread
        .entries
        .retain(|entry| !matches!(entry, TimelineEntry::UserInputRequest { .. }));
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.set_thread_for_test("thread-selected".to_owned(), thread, cx);
        });
    });
    let _ = cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        // The secret request is the stack's only card.
        assert_eq!(chat.read(cx).request_stack_for_test(), (1, 0));
        let card = window.find_by_label("Message input card").bounds();
        let decline = window.find_by_label("Decline").bounds();
        let save = window.find_by_label("Save").bounds();
        assert!(
            decline.bottom() <= card.top() && save.bottom() <= card.top(),
            "Decline {decline:?} and Save {save:?} must sit above the composer card {card:?}"
        );
        assert!(
            decline.right() <= save.left(),
            "Decline {decline:?} comes before Save {save:?}"
        );
        assert!(
            (f32::from(decline.center().y) - f32::from(save.center().y)).abs() < 1.0,
            "Decline {decline:?} and Save {save:?} share one row"
        );
    });
}

/// Every right-panel surface exposes its controls to Nick's annotator through the AX tree: each
/// interactive element has a label, and no two elements share one path (a duplicate id).
#[gpui_kit::test]
fn every_right_panel_surface_has_labelled_unique_ax_controls(cx: &mut TestAppContext) {
    use conn_state::RightPanelTab;
    let (window, app) = mount_with_right_panel(cx);
    let interactive = |role: &str| {
        [
            "Button",
            "Tab",
            "MenuItem",
            "Switch",
            "CheckBox",
            "RadioButton",
            "Link",
            "ComboBox",
        ]
        .contains(&role)
    };
    let mut problems: Vec<String> = Vec::new();
    for tab in RightPanelTab::MENU_ORDER {
        cx.update(|cx| app.update(cx, |app, cx| app.select_right_panel_tab(tab.clone(), cx)));
        render_twice(cx, window);
        let elements = cx
            .update_window(window, |_, window, _| window.elements())
            .unwrap_or_default();
        let mut seen = std::collections::HashSet::new();
        for element in &elements {
            let path = format!("{:?}", element.path());
            if !seen.insert(path.clone()) {
                problems.push(format!("{tab:?}: duplicate AX path {path}"));
            }
            let role = element.role().map(|r| format!("{r:?}")).unwrap_or_default();
            let unlabelled = element.label().is_none_or(|l| l.trim().is_empty());
            if interactive(&role) && unlabelled && element.visible() {
                problems.push(format!("{tab:?}: {role} without a label at {path}"));
            }
        }
        eprintln!("AX audit {tab:?}: {} elements", elements.len());
    }
    assert!(problems.is_empty(), "AX problems:\n{}", problems.join("\n"));
}

/// Mounts the app on a thread without pending requests, with the composer focused. A macro, as
/// the composer's type is private to `chat`.
macro_rules! mount_with_focused_composer {
    ($cx:expr) => {{
        let cx: &mut TestAppContext = $cx;
        let (window, app) = mount_app(cx);
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                let mut thread = conn_state::ThreadState::new("thread-selected");
                thread.synchronized = true;
                app.set_shell(kitchen_sink_shell(), cx);
                app.set_thread_for_test("thread-selected".to_owned(), thread, cx);
            });
        });
        let chat = cx.read(|cx| app.read(cx).chat_for_test());
        let composer = cx.read(|cx| chat.read(cx).composer_for_test());
        let _ = cx.update_window(window, |_, window, cx| {
            window.render_frame(cx);
            chat.update(cx, |chat, cx| chat.focus_composer(window, cx));
            window.render_frame(cx);
        });
        (window, composer)
    }};
}

const PASTED_THREAD_LINK: &str = "conn://thread/env-1/thr-1";

/// Runs one step in its own window update, so the textarea's events are handled before the next.
fn step(
    cx: &mut TestAppContext,
    window: gpui_kit::AnyWindowHandle,
    f: impl FnOnce(&mut Window, &mut gpui_kit::App),
) {
    cx.update_window(window, |_, window, cx| f(window, cx))
        .expect("mounted window");
}

/// Undo steps through a link that became a chip as it did before chips: the first Undo takes the
/// chip off, the next one takes the paste back, and Redo still has both steps.
#[gpui_kit::test]
fn undo_steps_through_a_pasted_link_chip_without_re_chipping(cx: &mut TestAppContext) {
    let (window, composer) = mount_with_focused_composer!(cx);
    let pasted = format!("see {PASTED_THREAD_LINK}");
    let state = |cx: &mut TestAppContext| {
        composer.read_with(cx, |composer, cx| {
            (
                composer.draft_text_for_test(cx),
                composer.inline_token_count_for_test(cx),
            )
        })
    };

    step(cx, window, |window, cx| window.input("see ", cx));
    step(cx, window, |window, cx| {
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(
            PASTED_THREAD_LINK.to_owned(),
        ));
        window.press("cmd-v", cx);
    });
    step(cx, window, |window, cx| window.render_frame(cx));
    assert_eq!(state(cx), (pasted.clone(), 1), "the pasted link is a chip");

    step(cx, window, |window, cx| window.press("cmd-z", cx));
    for _ in 0..2 {
        step(cx, window, |window, cx| window.render_frame(cx));
    }
    assert_eq!(
        state(cx),
        (pasted.clone(), 0),
        "Undo takes the chip off and the link stays plain"
    );

    step(cx, window, |window, cx| window.press("cmd-z", cx));
    assert_eq!(
        state(cx),
        ("see ".to_owned(), 0),
        "the next Undo takes the paste back"
    );

    // Redo replays both steps, so Undo pushed no new step that cleared them.
    step(cx, window, |window, cx| window.press("cmd-shift-z", cx));
    assert_eq!(state(cx), (pasted.clone(), 0), "Redo puts the paste back");
    step(cx, window, |window, cx| window.press("cmd-shift-z", cx));
    assert_eq!(state(cx), (pasted, 1), "Redo puts the chip back");
}

/// A link left plain does not keep scheduling a conversion: a context change after the user
/// edited is taken once and leaves the link (and its undo history) alone.
#[gpui_kit::test]
fn a_plain_link_does_not_reschedule_chip_conversion_on_every_render(cx: &mut TestAppContext) {
    let (window, composer) = mount_with_focused_composer!(cx);
    step(cx, window, |window, cx| {
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(
            PASTED_THREAD_LINK.to_owned(),
        ));
        window.press("cmd-v", cx);
    });
    step(cx, window, |window, cx| window.press("cmd-z", cx));
    assert_eq!(
        composer.read_with(cx, |composer, cx| composer.inline_token_count_for_test(cx)),
        0
    );

    composer.update(cx, |composer, cx| {
        composer.set_thread_directory(
            Some(std::rc::Rc::new(
                crate::chat::thread_links::ThreadDirectory::new(
                    vec!["env-1".to_owned()],
                    [("thr-1", None, "Check for Stalled Orbit Tasks")],
                ),
            )),
            cx,
        );
        // Read it before the update ends: in tests gpui draws dirty windows when effects flush,
        // so the render takes the change as soon as this update returns.
        assert!(
            composer.token_context_dirty_for_test(),
            "a thread-list change marks the token context dirty"
        );
    });
    for _ in 0..3 {
        step(cx, window, |window, cx| window.render_frame(cx));
    }
    composer.read_with(cx, |composer, cx| {
        assert!(
            !composer.token_context_dirty_for_test(),
            "the render took the context change once and nothing marked it again"
        );
        assert_eq!(
            composer.inline_token_count_for_test(cx),
            0,
            "an edited draft keeps its plain link and its undo history"
        );
    });
    step(cx, window, |window, cx| window.press("cmd-z", cx));
    assert_eq!(
        composer.read_with(cx, |composer, cx| composer.draft_text_for_test(cx)),
        ""
    );
}

// ---------------------------------------------------------------------------------------------
// Drag selection in the composer. The timeline runs under the floating composer, so a press in
// the prompt box must stay the prompt box's: when the timeline also took it as the start of a
// transcript selection, its edge auto-scroll re-sent a synthetic drag move just above the
// composer every 16ms, and the composer's selection jumped between the dragged range and the
// start of the text on every tick.
// ---------------------------------------------------------------------------------------------

/// Mounts the app on a thread with a few messages (so the timeline sits under the composer),
/// puts `text` in the focused composer and returns its visible text box. A macro, as the
/// composer's type is private to `chat`.
macro_rules! mount_composer_with_text {
    ($cx:expr, $text:expr) => {{
        let cx: &mut TestAppContext = $cx;
        let text: &str = $text;
        let (window, app) = mount_app(cx);
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.set_shell(kitchen_sink_shell(), cx);
                app.set_thread_for_test("thread-selected".to_owned(), chatty_thread(), cx);
            });
        });
        let chat = cx.read(|cx| app.read(cx).chat_for_test());
        let composer = cx.read(|cx| chat.read(cx).composer_for_test());
        step(cx, window, |window, cx| {
            window.render_frame(cx);
            chat.update(cx, |chat, cx| chat.focus_composer(window, cx));
            composer.update(cx, |c, cx| c.set_text_for_test(text, window, cx));
            window.render_frame(cx);
            window.render_frame(cx);
        });
        cx.run_until_parked();
        step(cx, window, |window, cx| window.render_frame(cx));
        let (_, visible) = composer.read_with(cx, |c, cx| c.textarea_bounds_for_test(cx));
        (window, app, composer, visible)
    }};
}

/// A thread whose messages fill the timeline behind the composer.
fn chatty_thread() -> conn_state::ThreadState {
    let mut thread = conn_state::ThreadState::new("thread-selected");
    thread.synchronized = true;
    for n in 0..12 {
        thread.entries.push(TimelineEntry::User {
            id: format!("u-{n}"),
            text: format!("Question {n}: what does the selection code do here?"),
            created_by_agent: false,
            sender: None,
            created_at: Some("2026-12-03T10:00:00.000Z".to_owned()),
            attachments: Vec::new(),
            is_steer: false,
            review_comments: Vec::new(),
            run_id: Some(format!("run-{n}")),
        });
        thread.entries.push(TimelineEntry::Assistant {
            id: format!("a-{n}"),
            markdown: format!("Answer {n}. It keeps one selection per window."),
            streaming: false,
            created_at: Some("2026-12-03T10:01:00.000Z".to_owned()),
            run_id: Some(format!("run-{n}")),
            status: conn_state::ItemStatus::Completed,
        });
    }
    thread
}

/// Line height of the composer text (`render.rs`, `.line_height(px(22.0))`).
const COMPOSER_LINE_PX: f32 = 22.0;

/// The centre of visual row `row` of the composer's visible text box, `dx` from its left edge.
fn composer_row(
    visible: gpui_kit::Bounds<gpui_kit::Pixels>,
    row: usize,
    dx: f32,
) -> gpui_kit::Point<gpui_kit::Pixels> {
    gpui_kit::point(
        visible.origin.x + gpui_kit::px(dx),
        visible.origin.y + gpui_kit::px(COMPOSER_LINE_PX * (row as f32 + 0.5)),
    )
}

/// Presses the left button at `position` with `click_count` and `modifiers`.
fn press_at(
    cx: &mut TestAppContext,
    window: gpui_kit::AnyWindowHandle,
    position: gpui_kit::Point<gpui_kit::Pixels>,
    click_count: usize,
    modifiers: gpui_kit::Modifiers,
) {
    use gpui_kit::InputEvent as _;
    step(cx, window, |window, cx| {
        window.pointer_move(position, None, cx);
        window.dispatch_event(
            gpui_kit::MouseDownEvent {
                button: MouseButton::Left,
                position,
                modifiers,
                click_count,
                first_mouse: false,
            }
            .to_platform_input(),
            cx,
        );
        window.render_frame(cx);
    });
}

/// Releases the left button at `position`.
fn release_at(
    cx: &mut TestAppContext,
    window: gpui_kit::AnyWindowHandle,
    position: gpui_kit::Point<gpui_kit::Pixels>,
    click_count: usize,
) {
    use gpui_kit::InputEvent as _;
    step(cx, window, |window, cx| {
        window.dispatch_event(
            gpui_kit::MouseUpEvent {
                button: MouseButton::Left,
                position,
                modifiers: gpui_kit::Modifiers::default(),
                click_count,
            }
            .to_platform_input(),
            cx,
        );
        window.render_frame(cx);
    });
    cx.run_until_parked();
}

/// Moves the held pointer to `position`, then lets 100ms of frames and timers run with the
/// pointer still. Panics when the selection changes while the pointer rests: that is the flicker.
macro_rules! drag_frame {
    ($cx:expr, $window:expr, $composer:expr, $position:expr) => {{
        let cx: &mut TestAppContext = $cx;
        let position = $position;
        step(cx, $window, |window, cx| {
            window.pointer_move(position, Some(MouseButton::Left), cx);
        });
        let moved = $composer.read_with(cx, |c, cx| c.selected_range_for_test(cx));
        for tick in 0..6 {
            cx.executor().advance_clock(Duration::from_millis(17));
            cx.run_until_parked();
            step(cx, $window, |window, cx| window.render_frame(cx));
            let now = $composer.read_with(cx, |c, cx| c.selected_range_for_test(cx));
            assert_eq!(
                now,
                moved,
                "the selection changed {}ms after the pointer stopped at {position:?}",
                (tick + 1) * 17
            );
        }
        moved
    }};
}

const WRAPPED_DRAFT: &str = "The quick brown fox jumps over the lazy dog and keeps running \
across the wide open field until the sun goes down behind the hills, then it walks back home \
slowly through the quiet forest while the stars come out one by one above the old oak trees \
and the river.\nSecond paragraph sits here.\nThird one is short.";

/// A forward drag over wrapped rows, the gaps between rows and the right margin selects from the
/// press to the pointer, every frame, and never the whole draft.
#[gpui_kit::test]
fn a_forward_drag_in_the_composer_selects_only_the_dragged_text(cx: &mut TestAppContext) {
    let (window, _app, composer, visible) = mount_composer_with_text!(cx, WRAPPED_DRAFT);
    let len = WRAPPED_DRAFT.len();
    let width = f32::from(visible.size.width);

    let start = composer_row(visible, 0, 60.0);
    press_at(cx, window, start, 1, gpui_kit::Modifiers::default());
    let anchor = composer.read_with(cx, |c, cx| c.selected_range_for_test(cx));
    assert!(
        anchor.is_empty() && anchor.start > 0,
        "a press places a caret: {anchor:?}"
    );
    let anchor = anchor.start;

    let path = [
        composer_row(visible, 0, 140.0),
        composer_row(visible, 0, 320.0),
        // Past the end of the row, in the right margin.
        composer_row(visible, 0, width - 2.0),
        // The boundary between rows 0 and 1.
        gpui_kit::point(
            visible.origin.x + gpui_kit::px(200.0),
            visible.origin.y + gpui_kit::px(COMPOSER_LINE_PX),
        ),
        composer_row(visible, 1, 40.0),
        composer_row(visible, 1, 260.0),
        composer_row(visible, 2, 12.0),
        composer_row(visible, 2, 180.0),
    ];
    for position in path {
        let range = drag_frame!(cx, window, composer, position);
        assert_eq!(
            range.start, anchor,
            "a forward drag keeps its start at {position:?}"
        );
        assert!(
            range.end > anchor && range.end < len,
            "a forward drag ends under the pointer, short of the end: {range:?} of {len}"
        );
    }
    let row_two = composer.read_with(cx, |c, cx| c.selected_range_for_test(cx));
    assert!(
        row_two.end > 100,
        "the last move, on the third row, selects past the first row: {row_two:?}"
    );
    release_at(cx, window, path[path.len() - 1], 1);
    assert_eq!(
        composer.read_with(cx, |c, cx| c.selected_range_for_test(cx)),
        row_two,
        "releasing keeps the dragged range"
    );
}

/// A backward drag (from the third row up to the first) keeps its end at the press.
#[gpui_kit::test]
fn a_backward_drag_in_the_composer_selects_only_the_dragged_text(cx: &mut TestAppContext) {
    let (window, _app, composer, visible) = mount_composer_with_text!(cx, WRAPPED_DRAFT);
    let len = WRAPPED_DRAFT.len();

    let start = composer_row(visible, 2, 200.0);
    press_at(cx, window, start, 1, gpui_kit::Modifiers::default());
    let anchor = composer
        .read_with(cx, |c, cx| c.selected_range_for_test(cx))
        .start;
    assert!(anchor > 0 && anchor < len);

    let path = [
        composer_row(visible, 2, 60.0),
        composer_row(visible, 1, 300.0),
        // Left of the text, in the padding.
        gpui_kit::point(
            visible.origin.x - gpui_kit::px(4.0),
            composer_row(visible, 1, 0.0).y,
        ),
        composer_row(visible, 0, 200.0),
        composer_row(visible, 0, 80.0),
    ];
    let mut last_start = anchor;
    for position in path {
        let range = drag_frame!(cx, window, composer, position);
        assert_eq!(
            range.end, anchor,
            "a backward drag keeps its end at {position:?}"
        );
        assert!(
            range.start <= last_start,
            "a backward drag only grows: {range:?}"
        );
        assert!(
            range.start > 0,
            "the drag never reaches the start: {range:?}"
        );
        last_start = range.start;
    }
    release_at(cx, window, path[path.len() - 1], 1);
}

/// A single-row draft: dragging right and back left stays on the row and on the press.
#[gpui_kit::test]
fn a_drag_on_a_single_row_draft_follows_the_pointer(cx: &mut TestAppContext) {
    let text = "fix the drag selection in the prompt box";
    let (window, _app, composer, visible) = mount_composer_with_text!(cx, text);

    press_at(
        cx,
        window,
        composer_row(visible, 0, 30.0),
        1,
        gpui_kit::Modifiers::default(),
    );
    let anchor = composer
        .read_with(cx, |c, cx| c.selected_range_for_test(cx))
        .start;
    let right = drag_frame!(cx, window, composer, composer_row(visible, 0, 160.0));
    assert_eq!(right.start, anchor);
    assert!(right.end > anchor && right.end < text.len(), "{right:?}");
    // Below the last row (the empty second row of the two-line minimum).
    let below = drag_frame!(cx, window, composer, composer_row(visible, 1, 100.0));
    assert_eq!(
        below,
        anchor..text.len(),
        "below the text extends to its end"
    );
    let left = drag_frame!(cx, window, composer, composer_row(visible, 0, 4.0));
    assert_eq!(
        left,
        0..anchor,
        "back to the left edge selects from the start to the press"
    );
    release_at(cx, window, composer_row(visible, 0, 4.0), 1);
}

/// A draft taller than the composer's eight rows scrolls; a drag inside its visible middle
/// selects the rows under the pointer, not the start of the draft or all of it.
#[gpui_kit::test]
fn a_drag_in_scrolled_composer_text_selects_the_visible_rows(cx: &mut TestAppContext) {
    let text = (1..=16)
        .map(|n| format!("line number {n:02} of the draft"))
        .collect::<Vec<_>>()
        .join("\n");
    let (window, _app, composer, visible) = mount_composer_with_text!(cx, &text);
    step(cx, window, |window, cx| {
        window.press("cmd-down", cx);
        window.render_frame(cx);
        window.render_frame(cx);
    });
    let (scrolled, visible_now) = composer.read_with(cx, |c, cx| c.textarea_bounds_for_test(cx));
    assert_eq!(visible_now, visible, "the box keeps its eight rows");
    let scrolled = scrolled.expect("laid out");
    assert!(
        scrolled.origin.y < visible.origin.y,
        "the caret at the end scrolled the draft: {scrolled:?} in {visible:?}"
    );
    // Rows 2..5 of the visible box stay clear of the input's own edge auto-scroll zones.
    press_at(
        cx,
        window,
        composer_row(visible, 5, 120.0),
        1,
        gpui_kit::Modifiers::default(),
    );
    let anchor = composer
        .read_with(cx, |c, cx| c.selected_range_for_test(cx))
        .start;
    let first_visible_line = text.find("line number 09").expect("line 9");
    assert!(
        anchor > first_visible_line,
        "the press lands on a scrolled row: {anchor}"
    );
    let mut last_start = anchor;
    for position in [
        composer_row(visible, 4, 80.0),
        composer_row(visible, 3, 160.0),
        composer_row(visible, 2, 40.0),
    ] {
        let range = drag_frame!(cx, window, composer, position);
        assert_eq!(range.end, anchor);
        assert!(
            range.start <= last_start && range.start > first_visible_line,
            "{range:?}"
        );
        last_start = range.start;
    }
    release_at(cx, window, composer_row(visible, 2, 40.0), 1);
}

/// A drag in the composer neither scrolls the timeline under it nor starts a transcript
/// selection, and a press in the transcript still selects transcript text.
#[gpui_kit::test]
fn a_composer_drag_leaves_the_transcript_alone(cx: &mut TestAppContext) {
    let (window, app, composer, visible) = mount_composer_with_text!(cx, WRAPPED_DRAFT);
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    let scroll_before = cx.read(|cx| chat.read(cx).timeline_scroll_for_test());

    press_at(
        cx,
        window,
        composer_row(visible, 0, 60.0),
        1,
        gpui_kit::Modifiers::default(),
    );
    let _ = drag_frame!(cx, window, composer, composer_row(visible, 1, 200.0));
    assert!(
        !cx.read(|cx| chat.read(cx).selection_drag_active_for_test()),
        "a press in the composer is not a transcript selection drag"
    );
    release_at(cx, window, composer_row(visible, 1, 200.0), 1);
    assert_eq!(
        cx.read(|cx| chat.read(cx).timeline_scroll_for_test()),
        scroll_before,
        "dragging in the composer does not scroll the timeline"
    );
    let transcript = cx
        .update_window(window, |_, window, cx| {
            gpui_kit::base::TextSelection::selected_text(window, cx)
        })
        .expect("window");
    assert!(
        transcript.is_empty(),
        "no transcript text selected: {transcript:?}"
    );

    // A press on the transcript above the composer still arms the transcript's drag.
    let above = gpui_kit::point(
        visible.origin.x + gpui_kit::px(40.0),
        visible.origin.y - gpui_kit::px(200.0),
    );
    press_at(cx, window, above, 1, gpui_kit::Modifiers::default());
    assert!(
        cx.read(|cx| chat.read(cx).selection_drag_active_for_test()),
        "a press on the transcript arms its selection drag"
    );
    release_at(cx, window, above, 1);
}

/// Double-click selects a word, triple-click a paragraph, Shift+click extends, Cmd+A selects all.
#[gpui_kit::test]
fn composer_word_line_shift_click_and_select_all_still_work(cx: &mut TestAppContext) {
    let text = "alpha beta gamma\nsecond paragraph";
    let (window, _app, composer, visible) = mount_composer_with_text!(cx, text);
    let selection = |cx: &mut TestAppContext| {
        composer.read_with(cx, |c, cx| {
            let range = c.selected_range_for_test(cx);
            c.draft_text_for_test(cx)[range].to_owned()
        })
    };
    // Measure where "beta" sits: a caret press, then read the offset back.
    let on_beta = composer_row(visible, 0, 60.0);
    press_at(cx, window, on_beta, 1, gpui_kit::Modifiers::default());
    release_at(cx, window, on_beta, 1);
    let caret = composer
        .read_with(cx, |c, cx| c.selected_range_for_test(cx))
        .start;
    assert!(
        (6..10).contains(&caret),
        "the press lands inside `beta`: {caret}"
    );

    press_at(cx, window, on_beta, 2, gpui_kit::Modifiers::default());
    release_at(cx, window, on_beta, 2);
    assert_eq!(selection(cx), "beta", "a double click selects the word");

    press_at(cx, window, on_beta, 3, gpui_kit::Modifiers::default());
    release_at(cx, window, on_beta, 3);
    assert_eq!(
        selection(cx),
        "alpha beta gamma",
        "a triple click selects the paragraph"
    );

    let first = composer_row(visible, 0, 4.0);
    press_at(cx, window, first, 1, gpui_kit::Modifiers::default());
    release_at(cx, window, first, 1);
    let second = composer_row(visible, 1, 60.0);
    press_at(
        cx,
        window,
        second,
        1,
        gpui_kit::Modifiers {
            shift: true,
            ..Default::default()
        },
    );
    release_at(cx, window, second, 1);
    let extended = selection(cx);
    assert!(
        extended.starts_with("alpha beta gamma\nsec") && extended.len() < text.len(),
        "Shift+click extends from the caret to the press: {extended:?}"
    );

    step(cx, window, |window, cx| window.press("cmd-a", cx));
    assert_eq!(selection(cx), text, "Cmd+A selects the whole draft");
}

// ---------------------------------------------------------------------------------------------
// The composer and the other surfaces floating over the timeline own their presses without
// hiding from hit-testing: drops, wheel scrolling, the shell's click-outside handlers and the
// timeline's selection drag all still see the pointer over them.
// ---------------------------------------------------------------------------------------------

/// The composer card's bounds in the last frame.
fn composer_card(
    cx: &mut TestAppContext,
    window: gpui_kit::AnyWindowHandle,
) -> gpui_kit::Bounds<gpui_kit::Pixels> {
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.find("chat-composer-card").bounds()
    })
    .expect("mounted window")
}

/// Sends a platform file drag of `path` over `position` and drops it there.
fn drop_file_at(
    cx: &mut TestAppContext,
    window: gpui_kit::AnyWindowHandle,
    position: gpui_kit::Point<gpui_kit::Pixels>,
    path: std::path::PathBuf,
) {
    use gpui_kit::{ExternalPaths, FileDropEvent, PlatformInput};
    for event in [
        FileDropEvent::Entered {
            position,
            paths: ExternalPaths(vec![path].into()),
        },
        FileDropEvent::Pending { position },
        FileDropEvent::Submit { position },
    ] {
        step(cx, window, |window, cx| {
            window.dispatch_event(PlatformInput::FileDrop(event), cx);
            window.render_frame(cx);
        });
    }
    cx.run_until_parked();
}

/// A file dragged in from Finder and dropped on the prompt card is attached.
#[gpui_kit::test]
fn a_file_dropped_on_the_composer_card_is_attached(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let (window, app, composer, _) = mount_composer_with_text!(cx, "see the attached file");
    let (addr, _uploads) = upload_mock_server("att-dropped", 0);
    let conn = connect_mock(addr);
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    step(cx, window, |window, cx| {
        chat.update(cx, |chat, cx| {
            chat.set_environment_key(Some(format!("http://{addr}/")));
            chat.set_connection(Some(conn.clone()), cx);
        });
        composer.update(cx, |c, cx| {
            c.sync_draft_key(Some("thread:drop"), window, cx)
        });
    });
    let tmp = std::env::temp_dir().join(format!("conn-gpui-drop-{}.txt", std::process::id()));
    std::fs::write(&tmp, b"hello").expect("write temp file");

    let card = composer_card(cx, window);
    drop_file_at(cx, window, card.center(), tmp.clone());
    let attached = pump_until(cx, |cx| {
        !cx.read(|cx| composer.read(cx).attachment_states_for_test())
            .is_empty()
    });
    let _ = std::fs::remove_file(&tmp);
    assert!(attached, "the file dropped on the card is staged");
}

/// A drag source for a Files-tree row, in a window of its own.
struct MentionSource;

impl gpui_kit::Render for MentionSource {
    fn render(
        &mut self,
        _: &mut Window,
        _: &mut gpui_kit::Context<'_, Self>,
    ) -> impl gpui_kit::IntoElement {
        use gpui_kit::{InteractiveElement as _, StatefulInteractiveElement as _, Styled as _};
        gpui_kit::div().id("mention-source").size_full().on_drag(
            crate::panels::file_path::FileMentionDrag {
                path: "src/main.rs".to_owned(),
            },
            |_, _, _, cx| cx.new(|_| MentionPreview),
        )
    }
}

struct MentionPreview;

impl gpui_kit::Render for MentionPreview {
    fn render(
        &mut self,
        _: &mut Window,
        _: &mut gpui_kit::Context<'_, Self>,
    ) -> impl gpui_kit::IntoElement {
        gpui_kit::div()
    }
}

/// Drags a Files-tree row from a window of its own and drops it on the composer card. Returns
/// the draft afterwards.
fn drop_mention_on_card<V: 'static>(
    cx: &mut TestAppContext,
    window: gpui_kit::AnyWindowHandle,
    composer: &gpui_kit::Entity<V>,
    draft: impl Fn(&V, &gpui_kit::App) -> String,
) -> String {
    let source = cx.add_window(|_, _| MentionSource);
    let source: gpui_kit::AnyWindowHandle = source.into();
    step(cx, source, |window, cx| {
        let from = gpui_kit::point(gpui_kit::px(20.0), gpui_kit::px(20.0));
        window.pointer_down(from, MouseButton::Left, cx);
        window.pointer_move(
            gpui_kit::point(gpui_kit::px(60.0), gpui_kit::px(60.0)),
            Some(MouseButton::Left),
            cx,
        );
    });
    assert!(cx.update(|cx| cx.has_active_drag()), "the row drag started");

    let card = composer_card(cx, window);
    step(cx, window, |window, cx| {
        window.pointer_move(card.center(), Some(MouseButton::Left), cx);
        window.pointer_up(card.center(), MouseButton::Left, cx);
    });
    cx.run_until_parked();
    composer.read_with(cx, |c, cx| draft(c, cx))
}

/// A Files-tree row dropped on the prompt card of an open thread becomes a mention.
#[gpui_kit::test]
fn a_file_row_dropped_on_the_composer_card_becomes_a_mention(cx: &mut TestAppContext) {
    let (window, _app, composer, _) = mount_composer_with_text!(cx, "look at");
    let draft = drop_mention_on_card(cx, window, &composer, |c, cx| c.draft_text_for_test(cx));
    let mention = crate::panels::file_path::mention("src/main.rs");
    assert!(
        draft.contains(mention.trim()),
        "the dropped row is a mention: {draft:?} (wanted {mention:?})"
    );
}

/// The same drop works on a new thread's draft composer.
#[gpui_kit::test]
fn a_file_row_dropped_on_a_new_thread_composer_becomes_a_mention(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(two_project_shell(), cx);
            app.set_thread_for_test("thread-selected".to_owned(), kitchen_sink_thread(), cx);
        });
    });
    step(cx, window, |window, cx| {
        app.update(cx, |app, cx| {
            app.open_project_draft("proj-other".to_owned(), Some(window), cx);
        });
        window.render_frame(cx);
    });
    cx.run_until_parked();
    assert!(
        cx.read(|cx| app.read(cx).open_draft_for_test().is_some()),
        "a draft is open"
    );
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    let composer = cx.read(|cx| chat.read(cx).composer_for_test());
    let draft = drop_mention_on_card(cx, window, &composer, |c, cx| c.draft_text_for_test(cx));
    let mention = crate::panels::file_path::mention("src/main.rs");
    assert!(
        draft.contains(mention.trim()),
        "the dropped row is a mention in the draft: {draft:?} (wanted {mention:?})"
    );
}

/// A transcript selection dragged down onto the composer card starts the timeline's bottom
/// auto-scroll, which speeds up as the pointer goes deeper; the auto-scroll's own pointer moves
/// do not take the speed back to theirs.
#[gpui_kit::test]
fn a_transcript_drag_onto_the_composer_scrolls_the_timeline_down(cx: &mut TestAppContext) {
    let (window, app, _composer, visible) = mount_composer_with_text!(cx, "draft");
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    // Scroll up so there is timeline below to reveal.
    chat.update(cx, |chat, cx| chat.scroll_timeline_by_for_test(-600.0, cx));
    settle_frames(cx, window);
    let card = composer_card(cx, window);

    let on_transcript = gpui_kit::point(
        visible.origin.x + gpui_kit::px(40.0),
        visible.origin.y - gpui_kit::px(260.0),
    );
    press_at(cx, window, on_transcript, 1, gpui_kit::Modifiers::default());
    assert!(cx.read(|cx| chat.read(cx).selection_drag_active_for_test()));

    // Just above the card: the edge zone's shallow end.
    let near_edge = gpui_kit::point(card.center().x, card.top() - gpui_kit::px(20.0));
    step(cx, window, |window, cx| {
        window.pointer_move(near_edge, Some(MouseButton::Left), cx);
    });
    let slow = cx
        .read(|cx| chat.read(cx).selection_autoscroll_delta_for_test())
        .expect("the bottom edge scrolls");
    assert!(slow > 0.0, "it scrolls down: {slow}");

    // On the card, well past the edge: faster, and it stays that fast between moves.
    let on_card = gpui_kit::point(card.center().x, card.top() + gpui_kit::px(40.0));
    step(cx, window, |window, cx| {
        window.pointer_move(on_card, Some(MouseButton::Left), cx);
    });
    let fast = cx
        .read(|cx| chat.read(cx).selection_autoscroll_delta_for_test())
        .expect("the composer counts as past the bottom edge");
    assert!(fast > slow, "deeper is faster: {fast} after {slow}");
    let before = cx.read(|cx| chat.read(cx).timeline_scroll_for_test());
    for _ in 0..6 {
        cx.executor().advance_clock(Duration::from_millis(17));
        cx.run_until_parked();
        step(cx, window, |window, cx| window.render_frame(cx));
    }
    assert_eq!(
        cx.read(|cx| chat.read(cx).selection_autoscroll_delta_for_test()),
        Some(fast),
        "the auto-scroll's own moves keep the user's speed"
    );
    let after = cx.read(|cx| chat.read(cx).timeline_scroll_for_test());
    // The offset runs negative as the timeline scrolls toward its end.
    assert!(
        after.y < before.y,
        "the timeline scrolled down: {before:?} -> {after:?}"
    );

    release_at(cx, window, on_card, 1);
    assert!(!cx.read(|cx| chat.read(cx).selection_drag_active_for_test()));
    assert_eq!(
        cx.read(|cx| chat.read(cx).selection_autoscroll_delta_for_test()),
        None
    );
}

/// Renders a few frames with timers run in between.
fn settle_frames(cx: &mut TestAppContext, window: gpui_kit::AnyWindowHandle) {
    for _ in 0..4 {
        step(cx, window, |window, cx| window.render_frame(cx));
        cx.run_until_parked();
    }
}

/// A click in the prompt still closes the shell's open menus, as a click anywhere else does.
#[gpui_kit::test]
fn a_click_in_the_composer_closes_an_open_shell_menu(cx: &mut TestAppContext) {
    let (window, app, _composer, visible) = mount_composer_with_text!(cx, "draft");
    app.update(cx, |app, cx| app.open_right_panel_add_menu_for_test(cx));
    settle_frames(cx, window);
    assert!(cx.read(|cx| app.read(cx).right_panel_add_menu_open_for_test()));

    let in_prompt = composer_row(visible, 0, 120.0);
    press_at(cx, window, in_prompt, 1, gpui_kit::Modifiers::default());
    release_at(cx, window, in_prompt, 1);
    assert!(
        !cx.read(|cx| app.read(cx).right_panel_add_menu_open_for_test()),
        "the click in the composer closed the menu"
    );
}

/// The wheel over the card scrolls an overflowing draft, and the timeline when the draft fits.
#[gpui_kit::test]
fn the_wheel_over_the_composer_scrolls_the_draft_or_the_timeline(cx: &mut TestAppContext) {
    use gpui_kit::{ScrollDelta, point, px};
    // A short draft: the wheel scrolls the timeline under the card.
    let (window, app, _composer, _) = mount_composer_with_text!(cx, "short draft");
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    let before = cx.read(|cx| chat.read(cx).timeline_scroll_for_test());
    step(cx, window, |window, cx| {
        window.scroll(
            "chat-composer-card",
            ScrollDelta::Pixels(point(px(0.0), px(120.0))),
            cx,
        );
    });
    settle_frames(cx, window);
    let after = cx.read(|cx| chat.read(cx).timeline_scroll_for_test());
    // The offset runs toward zero as the timeline scrolls toward its start.
    assert!(
        after.y > before.y,
        "the timeline scrolled up under a short draft: {before:?} -> {after:?}"
    );

    // A long draft scrolled to its end: the wheel scrolls the draft back up.
    let text = (1..=16)
        .map(|n| format!("line number {n:02} of the draft"))
        .collect::<Vec<_>>()
        .join("\n");
    let (window, _app, composer, visible) = mount_composer_with_text!(cx, &text);
    step(cx, window, |window, cx| {
        window.press("cmd-down", cx);
        window.render_frame(cx);
    });
    let top = |cx: &mut TestAppContext| {
        composer
            .read_with(cx, |c, cx| c.textarea_bounds_for_test(cx))
            .0
            .expect("laid out")
            .origin
            .y
    };
    let scrolled = top(cx);
    assert!(
        scrolled < visible.origin.y,
        "the long draft is scrolled to its end"
    );
    step(cx, window, |window, cx| {
        window.scroll(
            "chat-composer-card",
            ScrollDelta::Pixels(point(px(0.0), px(66.0))),
            cx,
        );
    });
    settle_frames(cx, window);
    assert!(top(cx) > scrolled, "the wheel scrolled the draft up");
}

/// A press and drag on the request stack is the stack's: it arms no transcript selection drag.
#[gpui_kit::test]
fn a_drag_on_the_request_stack_is_not_a_transcript_selection(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.set_thread_for_test(
                "thread-selected".to_owned(),
                kitchen_sink_thread_question_in_front(),
                cx,
            );
        });
    });
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    settle_frames(cx, window);
    let stack = cx
        .update_window(window, |_, window, cx| {
            window.render_frame(cx);
            // The front card: the pending question.
            window.find("question-banner-input-1").bounds()
        })
        .expect("mounted window");
    let at = gpui_kit::point(
        stack.left() + gpui_kit::px(24.0),
        stack.top() + gpui_kit::px(24.0),
    );
    press_at(cx, window, at, 1, gpui_kit::Modifiers::default());
    step(cx, window, |window, cx| {
        window.pointer_move(
            gpui_kit::point(
                at.x + gpui_kit::px(80.0),
                stack.bottom() + gpui_kit::px(60.0),
            ),
            Some(MouseButton::Left),
            cx,
        );
    });
    assert!(
        !cx.read(|cx| chat.read(cx).selection_drag_active_for_test()),
        "a press on the request stack is the stack's"
    );
    assert_eq!(
        cx.read(|cx| chat.read(cx).selection_autoscroll_delta_for_test()),
        None
    );
    release_at(cx, window, at, 1);
}

/// A drag that starts on the composer's footer and runs up over the transcript selects none of
/// the transcript behind the card.
#[gpui_kit::test]
fn a_drag_from_the_composer_footer_selects_no_transcript_text(cx: &mut TestAppContext) {
    let (window, app, _composer, visible) = mount_composer_with_text!(cx, "draft");
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    let card = composer_card(cx, window);
    // The footer's bottom padding, between the attach button and the right-hand controls.
    let footer = gpui_kit::point(
        card.left() + gpui_kit::px(160.0),
        card.bottom() - gpui_kit::px(4.0),
    );
    press_at(cx, window, footer, 1, gpui_kit::Modifiers::default());
    for dy in [40.0, 120.0, 240.0, 320.0] {
        step(cx, window, |window, cx| {
            window.pointer_move(
                gpui_kit::point(footer.x, visible.origin.y - gpui_kit::px(dy)),
                Some(MouseButton::Left),
                cx,
            );
        });
    }
    let selected = cx
        .update_window(window, |_, window, cx| {
            gpui_kit::base::TextSelection::selected_text(window, cx)
        })
        .expect("window");
    assert!(
        selected.is_empty(),
        "no transcript text selected: {selected:?}"
    );
    assert!(!cx.read(|cx| chat.read(cx).selection_drag_active_for_test()));
    release_at(cx, window, footer, 1);
}

/// `Compact context` in the context meter's popover sends `/compact` to the selected thread as
/// its own message, which the provider runs as a compaction turn. The button used to emit the
/// `/compact` menu command, which only leaves text in the draft, so a click sent nothing.
#[gpui_kit::test]
async fn compact_context_in_the_context_meter_sends_compact_to_the_thread(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let (http_base_url, tags, dispatched) = super::queue_tray::spawn_dispatch_server();
    let (window, app) = mount_app_with_server(
        cx,
        Some(crate::live::StartupServer {
            config: ServerConfig {
                http_base_url,
                credential: Credential::Bearer("test-token".to_owned()),
            },
            label: None,
            orbit_server_id: None,
        }),
    );
    wait_for_tag(&tags, "subscribeServerConfig");
    // A Claude thread: the fixture's `claudeAgent` advertises `/compact`.
    let mut shell = kitchen_sink_shell();
    for thread in &mut shell.threads {
        if thread.id.as_str() == "thread-selected" {
            thread.provider_instance_id = "claudeAgent".to_owned();
            thread.model_selection.model = serde_json::Value::String("claude-opus-5-5".to_owned());
        }
    }
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(shell, cx);
            app.set_server_config_for_test(super::fixture_server_config(), cx);
            let mut thread = conn_state::ThreadState::new("thread-selected");
            thread.synchronized = true;
            app.set_thread_for_test("thread-selected".to_owned(), thread, cx);
        });
    });
    cx.run_until_parked();
    let composer = cx.update(|cx| app.read(cx).chat_for_test().read(cx).composer_for_test());
    // The thread reports no usage, and a thread sync clears the meter: show it, open its
    // popover and click in one frame.
    cx.update_window(window, |_, window, cx| {
        composer.update(cx, |composer, cx| {
            composer.set_context_window(Some(Default::default()), cx);
            composer.meter_click(cx);
        });
        window.render_frame(cx);
        window.click("composer-context-compact", cx);
    })
    .expect("mounted window");

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let command = loop {
        cx.run_until_parked();
        match dispatched.recv_timeout(Duration::from_millis(50)) {
            Ok(command) if command["type"] == "message.dispatch" => break command,
            Ok(_) | Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(err) => panic!("the server stopped hearing commands: {err}"),
        }
        assert!(
            std::time::Instant::now() < deadline,
            "Compact context sent no message to the thread"
        );
    };
    assert_eq!(command["threadId"], "thread-selected");
    assert_eq!(command["text"], "/compact");
    assert_eq!(command["attachments"], json!([]));
    assert_eq!(command["dispatchMode"]["type"], "start_immediately");
}

/// A Claude thread against a loopback server that refuses each command after 400ms, with
/// `draft` typed in its composer and `Compact context` clicked. Returns once the server has
/// the `/compact`, before its refusal.
fn compact_against_a_refusing_server(
    cx: &mut TestAppContext,
    draft: &str,
) -> (
    gpui_kit::AnyWindowHandle,
    gpui_kit::Entity<crate::app::ConnApp>,
) {
    use super::annotation_banner::{DispatchReply, Seen, spawn_mock_server};

    cx.executor().allow_parking();
    let (http_base_url, seen) =
        spawn_mock_server(DispatchReply::Refuse(Duration::from_millis(400)));
    let (window, app) = mount_app_with_server(
        cx,
        Some(crate::live::StartupServer {
            config: ServerConfig {
                http_base_url,
                credential: Credential::Bearer("test-token".to_owned()),
            },
            label: None,
            orbit_server_id: None,
        }),
    );
    let next = |cx: &mut TestAppContext, matches: &dyn Fn(&Seen) -> bool| -> Seen {
        for _ in 0..400 {
            cx.run_until_parked();
            if let Ok(event) = seen.recv_timeout(Duration::from_millis(25))
                && matches(&event)
            {
                return event;
            }
        }
        panic!("the server never heard the expected request");
    };
    next(cx, &|event| {
        *event == Seen::Tag("subscribeServerConfig".to_owned())
    });
    let mut shell = kitchen_sink_shell();
    for thread in &mut shell.threads {
        if thread.id.as_str() == "thread-selected" {
            thread.provider_instance_id = "claudeAgent".to_owned();
            thread.model_selection.model = serde_json::Value::String("claude-opus-5-5".to_owned());
        }
    }
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(shell, cx);
            app.set_server_config_for_test(super::fixture_server_config(), cx);
            let mut thread = conn_state::ThreadState::new("thread-selected");
            thread.synchronized = true;
            app.set_thread_for_test("thread-selected".to_owned(), thread, cx);
        });
    });
    cx.run_until_parked();
    let composer = cx.update(|cx| app.read(cx).chat_for_test().read(cx).composer_for_test());
    cx.update_window(window, |_, window, cx| {
        composer.update(cx, |composer, cx| {
            composer.set_text_for_test(draft, window, cx)
        });
    })
    .expect("mounted window");
    cx.run_until_parked();
    cx.update_window(window, |_, window, cx| {
        composer.update(cx, |composer, cx| {
            composer.set_context_window(Some(Default::default()), cx);
            composer.meter_click(cx);
        });
        window.render_frame(cx);
        window.click("composer-context-compact", cx);
    })
    .expect("mounted window");
    let Seen::Dispatch(command) = next(cx, &|event| matches!(event, Seen::Dispatch(_))) else {
        unreachable!("waited for a dispatch");
    };
    assert_eq!(command["text"], "/compact");
    (window, app)
}

/// Lets the app take the server's answer until no send waits for one.
fn settle_sends(cx: &mut TestAppContext, app: &gpui_kit::Entity<crate::app::ConnApp>) {
    for _ in 0..200 {
        cx.run_until_parked();
        if app.read_with(cx, |app, _| app.sends_in_flight_for_test()) == 0 {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("the send never got an answer");
}

/// A `Compact context` refused after the user moved to another thread leaves the original
/// thread's parked draft exactly as typed, and the other thread's composer empty.
#[gpui_kit::test]
fn a_refused_compact_after_switching_threads_leaves_the_parked_draft(cx: &mut TestAppContext) {
    const DRAFT: &str = "half-typed reply";
    let (window, app) = compact_against_a_refusing_server(cx, DRAFT);
    let composer = cx.update(|cx| app.read(cx).chat_for_test().read(cx).composer_for_test());
    app.update(cx, |app, cx| app.select_thread("thread-pinned", cx));
    super::settle_timeline(cx, window);
    settle_sends(cx, &app);
    assert_eq!(
        composer.read_with(cx, |composer, cx| composer.draft_text_for_test(cx)),
        "",
        "the other thread's composer stays empty"
    );
    let parked = composer.read_with(cx, |composer, _| {
        composer.parked_text_for_test("thread:thread-selected")
    });
    assert_eq!(
        parked.as_deref(),
        Some(DRAFT),
        "the parked draft is exactly what was typed"
    );

    app.update(cx, |app, cx| app.select_thread("thread-selected", cx));
    super::settle_timeline(cx, window);
    assert_eq!(
        composer.read_with(cx, |composer, cx| composer.draft_text_for_test(cx)),
        DRAFT
    );
}

/// Selects `instance_id` in a mounted composer, types `/goal` and picks the highlighted entry.
/// Returns the draft afterwards.
fn pick_goal_from_slash_menu(
    instance_id: &str,
    driver: Option<&str>,
) -> impl FnOnce(&mut TestAppContext) -> String {
    let instance_id = instance_id.to_owned();
    let driver = driver.map(str::to_owned);
    move |cx: &mut TestAppContext| {
        let (window, app) = mount_app(cx);
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                let mut thread = conn_state::ThreadState::new("thread-selected");
                thread.synchronized = true;
                app.set_shell(kitchen_sink_shell(), cx);
                app.set_server_config_for_test(super::fixture_server_config(), cx);
                app.set_thread_for_test("thread-selected".to_owned(), thread, cx);
            });
        });
        let chat = cx.read(|cx| app.read(cx).chat_for_test());
        let composer = cx.read(|cx| chat.read(cx).composer_for_test());
        step(cx, window, |window, cx| {
            window.render_frame(cx);
            chat.update(cx, |chat, cx| chat.focus_composer(window, cx));
            composer.update(cx, |composer, cx| {
                composer.set_model_selection(
                    Some(instance_id),
                    driver,
                    "model".to_owned(),
                    None,
                    cx,
                );
            });
            window.render_frame(cx);
        });
        step(cx, window, |window, cx| window.input("/goal", cx));
        step(cx, window, |window, cx| window.render_frame(cx));
        step(cx, window, |window, cx| window.press("enter", cx));
        step(cx, window, |window, cx| window.render_frame(cx));
        composer.read_with(cx, |composer, cx| composer.draft_text_for_test(cx))
    }
}

/// `/goal` is offered for Claude and Codex threads, and picking it fills `/goal ` like the
/// other `/` entries.
#[gpui_kit::test]
fn picking_goal_in_the_slash_menu_fills_the_draft_for_claude(cx: &mut TestAppContext) {
    let draft = pick_goal_from_slash_menu("claudeAgent", None)(cx);
    assert_eq!(draft, "/goal ");
}

#[gpui_kit::test]
fn picking_goal_in_the_slash_menu_fills_the_draft_for_codex(cx: &mut TestAppContext) {
    let draft = pick_goal_from_slash_menu("codex", None)(cx);
    assert_eq!(draft, "/goal ");
}

/// Grok and Antigravity have no native goals: the menu has no `/goal`, so Enter picks nothing.
#[gpui_kit::test]
fn the_slash_menu_has_no_goal_for_antigravity(cx: &mut TestAppContext) {
    let draft = pick_goal_from_slash_menu("antigravity", None)(cx);
    assert_eq!(draft, "/goal", "nothing was picked");
}

#[gpui_kit::test]
fn the_slash_menu_has_no_goal_for_grok(cx: &mut TestAppContext) {
    let draft = pick_goal_from_slash_menu("grok", Some("grok"))(cx);
    assert_eq!(draft, "/goal", "nothing was picked");
}
