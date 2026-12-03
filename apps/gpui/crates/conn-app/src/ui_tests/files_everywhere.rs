//! Files shows on every thread and lists the folder the agent runs in, on the thread's own
//! server: a No project thread on another machine (`agent`'s `/home/orbit`) included. A folder
//! is a path on one server, so no server is ever asked for another server's path.

use std::time::Duration;

use conn_client::{Credential, ServerConfig};
use conn_state::{PanelSurface, RightPanelTab};
use futures::{SinkExt as _, StreamExt as _};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, TestAppContext};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

use super::{
    kitchen_sink_shell, linked_mini_shell, mount_app, mount_app_with_server, panel_request,
    render_frames,
};
use crate::app::ConnApp;

type Requests = std::sync::mpsc::Receiver<(String, Value)>;

/// The folder `agent` runs its No project threads in (`--scratch-dir`).
const AGENT_HOME: &str = "/home/orbit";
const THREAD_TITLE: &str = "Orchestrator-Only Work Routing";
/// What each server's folders hold, so the tree's rows say which server listed them.
const PRIMARY_FILES: &[&str] = &["README.md"];
const AGENT_FILES: &[&str] = &["AGENTS.md", "CLAUDE.md"];

/// A loopback server whose every folder holds `files`. It reports each `projects.*` file
/// request and leaves every other request unanswered.
fn spawn_files_server(files: &'static [&'static str]) -> (url::Url, Requests) {
    let (tx, rx) = std::sync::mpsc::channel();
    let addr = crate::live::RT.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a loopback listener");
        let addr = listener.local_addr().expect("a listener address");
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let tx = tx.clone();
                tokio::spawn(async move {
                    let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
                        return;
                    };
                    while let Some(Ok(Message::Text(text))) = ws.next().await {
                        for frame in conn_ws::decode_client_message(&text).unwrap_or_default() {
                            let conn_ws::FromClient::Request(req) = frame else {
                                continue;
                            };
                            let answer = match req.tag.as_str() {
                                "projects.listEntries" => json!({
                                    "entries": files
                                        .iter()
                                        .map(|path| json!({"path": path, "kind": "file"}))
                                        .collect::<Vec<_>>(),
                                    "truncated": false,
                                }),
                                "projects.readFile" => json!({
                                    "relativePath": req.payload["relativePath"],
                                    "contents": "# Agents\n",
                                    "byteLength": 9,
                                    "truncated": false,
                                }),
                                _ => continue,
                            };
                            let _ = tx.send((req.tag.clone(), req.payload.clone()));
                            let reply = conn_ws::FromServer::Exit {
                                request_id: req.id,
                                exit: conn_ws::Exit::success(answer),
                            };
                            let _ = ws
                                .send(Message::Text(conn_ws::encode_server_frame(&reply).into()))
                                .await;
                        }
                    }
                });
            }
        });
        addr
    });
    (
        url::Url::parse(&format!("http://{addr}")).expect("a loopback URL"),
        rx,
    )
}

fn config(url: url::Url) -> ServerConfig {
    ServerConfig {
        http_base_url: url,
        credential: Credential::Bearer("test-token".to_owned()),
    }
}

/// The Files tree: its folder, its rows and the line it shows while it has nothing to list.
fn tree(
    cx: &mut TestAppContext,
    app: &Entity<ConnApp>,
) -> (Option<String>, Vec<String>, Option<&'static str>) {
    cx.read(|cx| {
        let files = app
            .read(cx)
            .right_panel_for_test()
            .read(cx)
            .files_for_test();
        let (root, rows, status) = files.read(cx).tree_for_test();
        (root.map(str::to_owned), rows, status)
    })
}

/// Runs the app until the tree lists `rows`.
fn wait_for_rows(cx: &mut TestAppContext, app: &Entity<ConnApp>, rows: &[&str]) {
    for _ in 0..300 {
        cx.run_until_parked();
        if tree(cx, app).1 == rows {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("the tree never listed {rows:?}: {:?}", tree(cx, app));
}

/// Runs the app a while longer, so a request that should not be sent would have arrived.
fn settle(cx: &mut TestAppContext) {
    for _ in 0..25 {
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(10));
    }
    cx.run_until_parked();
}

/// Every file request `requests` heard since the last call.
fn heard(requests: &Requests) -> Vec<(String, Value)> {
    std::iter::from_fn(|| requests.try_recv().ok()).collect()
}

/// The folder of every `projects.listEntries` that `requests` heard since the last call.
fn listed(requests: &Requests) -> Vec<String> {
    heard(requests)
        .into_iter()
        .filter(|(tag, _)| tag == "projects.listEntries")
        .map(|(_, payload)| payload["cwd"].as_str().unwrap_or_default().to_owned())
        .collect()
}

/// The id the merged thread list gives the linked thread.
fn linked_thread(cx: &mut TestAppContext, app: &Entity<ConnApp>) -> String {
    cx.read(|cx| {
        app.read(cx)
            .shell()
            .threads
            .iter()
            .find(|t| t.title == THREAD_TITLE)
            .map(|t| t.id.clone())
            .expect("the linked thread is listed")
    })
}

/// Lists `agent`'s No project thread, which runs in `folder` (no Git repository).
fn list_agents_thread(cx: &mut TestAppContext, app: &Entity<ConnApp>, folder: &str) -> String {
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.add_linked_shell_for_test(
                "agent",
                "agent",
                linked_mini_shell(folder, THREAD_TITLE),
                cx,
            );
            app.set_linked_scratch_root_for_test("agent", folder);
        })
    });
    linked_thread(cx, app)
}

/// Lists `agent`'s No project thread in `/home/orbit` and shows it.
fn show_agents_no_project_thread(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    app: &Entity<ConnApp>,
) -> String {
    let thread = list_agents_thread(cx, app, AGENT_HOME);
    cx.update(|cx| app.update(cx, |app, cx| app.select_thread(&thread, cx)));
    render_frames(cx, window);
    thread
}

/// Mounts the app on this Mac's server (`nick`), with `agent` linked.
fn mount_with_agent(
    cx: &mut TestAppContext,
) -> (AnyWindowHandle, Entity<ConnApp>, Requests, Requests) {
    let (primary_url, primary_requests) = spawn_files_server(PRIMARY_FILES);
    let (agent_url, agent_requests) = spawn_files_server(AGENT_FILES);
    let (window, app) = mount_app_with_server(
        cx,
        Some(crate::live::StartupServer {
            config: config(primary_url),
            label: Some("nick".to_owned()),
            orbit_server_id: Some("nick".to_owned()),
        }),
    );
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.connect_linked_for_test("agent", config(agent_url), cx);
        })
    });
    (window, app, primary_requests, agent_requests)
}

/// Nick's report: a `No project` thread on `agent`, sitting in `/home/orbit`. `Open a surface`
/// lists Files, and Files lists that folder on `agent` itself, so `AGENTS.md` opens. The
/// primary server (this Mac) is never asked for another machine's folder.
#[gpui_kit::test]
fn a_no_project_thread_on_another_server_browses_the_agents_folder_there(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let (window, app, primary_requests, agent_requests) = mount_with_agent(cx);
    let thread = show_agents_no_project_thread(cx, window, &app);
    assert_eq!(
        cx.read(|cx| app.read(cx).thread_environment_for_test(&thread)),
        Some("agent".to_owned())
    );
    cx.read(|cx| {
        let (offered, _) = app.read(cx).offered_and_visible_tabs_for_test();
        assert!(
            offered.contains(&RightPanelTab::Files),
            "a No project thread on another server offers Files"
        );
    });

    // `Open a surface` lists Files; its row opens the tree.
    cx.update(|cx| app.update(cx, |app, cx| app.toggle_right_panel(cx)));
    let _ = cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.click("right-panel-launcher-files", cx);
        window.render_frame(cx);
    });
    cx.read(|cx| {
        assert_eq!(
            app.read(cx).right_panel_tabs().active(),
            Some(&PanelSurface::Kind(RightPanelTab::Files))
        );
    });
    wait_for_rows(cx, &app, AGENT_FILES);
    settle(cx);
    let (root, _, status) = tree(cx, &app);
    assert_eq!(root.as_deref(), Some(AGENT_HOME));
    assert_eq!(status, None);
    assert_eq!(
        listed(&agent_requests),
        [AGENT_HOME],
        "agent lists its own folder, once"
    );

    // `AGENTS.md` opens from the tree, read on `agent`.
    let _ = cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.click("tree-row-AGENTS.md", cx);
        window.render_frame(cx);
    });
    let mut read = Vec::new();
    for _ in 0..300 {
        cx.run_until_parked();
        read.extend(heard(&agent_requests));
        if read.iter().any(|(tag, _)| tag == "projects.readFile") {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        read.iter().any(|(tag, payload)| tag == "projects.readFile"
            && payload["cwd"] == AGENT_HOME
            && payload["relativePath"] == "AGENTS.md"),
        "agent reads the file: {read:?}"
    );
    cx.read(|cx| {
        assert_eq!(
            app.read(cx).right_panel_tabs().active(),
            Some(&PanelSurface::File("AGENTS.md".to_owned()))
        );
    });
    let primary = heard(&primary_requests);
    assert!(
        primary
            .iter()
            .all(|(_, payload)| payload["cwd"] != AGENT_HOME),
        "this Mac's server is never asked for agent's folder: {primary:?}"
    );
}

/// Shows a thread on this Mac's server, then `agent`'s thread, then the first again. Each
/// switch lists the shown thread's folder once, on its own server, and neither server hears
/// the other's path. `agent_folder` is `agent`'s folder; `None` gives it the very path the
/// local thread has, which the new server must still list itself.
fn switch_between_servers(cx: &mut TestAppContext, agent_folder: Option<&str>) {
    cx.executor().allow_parking();
    let (window, app, primary_requests, agent_requests) = mount_with_agent(cx);

    cx.update(|cx| app.update(cx, |app, cx| app.select_thread("thread-selected", cx)));
    render_frames(cx, window);
    wait_for_rows(cx, &app, PRIMARY_FILES);
    settle(cx);
    let local_folder = tree(cx, &app).0.expect("the local thread has a folder");
    assert_ne!(local_folder, AGENT_HOME);
    assert_eq!(listed(&primary_requests), [local_folder.as_str()]);
    assert!(listed(&agent_requests).is_empty());

    let agent_folder = agent_folder.unwrap_or(&local_folder).to_owned();
    let agent_thread = list_agents_thread(cx, &app, &agent_folder);
    settle(cx);
    assert!(
        listed(&primary_requests).is_empty() && listed(&agent_requests).is_empty(),
        "listing another server's threads lists no folder"
    );

    for round in 0..2 {
        // To `agent`: its server lists its folder, once. This Mac's server hears nothing.
        cx.update(|cx| app.update(cx, |app, cx| app.select_thread(&agent_thread, cx)));
        render_frames(cx, window);
        wait_for_rows(cx, &app, AGENT_FILES);
        settle(cx);
        assert_eq!(tree(cx, &app).0.as_deref(), Some(agent_folder.as_str()));
        assert_eq!(
            listed(&agent_requests),
            [agent_folder.as_str()],
            "round {round}: agent lists its folder once"
        );
        assert!(
            listed(&primary_requests).is_empty(),
            "round {round}: this Mac's server is not asked while agent's thread shows"
        );

        // Back to this Mac: its server lists the local folder, once. `agent` hears nothing.
        cx.update(|cx| app.update(cx, |app, cx| app.select_thread("thread-selected", cx)));
        render_frames(cx, window);
        wait_for_rows(cx, &app, PRIMARY_FILES);
        settle(cx);
        assert_eq!(tree(cx, &app).0.as_deref(), Some(local_folder.as_str()));
        assert_eq!(
            listed(&primary_requests),
            [local_folder.as_str()],
            "round {round}: this Mac's server lists its folder once"
        );
        assert!(
            listed(&agent_requests).is_empty(),
            "round {round}: agent is not asked while the local thread shows"
        );
    }
}

/// Local thread, then `agent`'s `/home/orbit`, then back: one listing per switch, each on the
/// right server. Before, the connection changed ahead of the folder, so `agent` was asked for
/// this Mac's path and this Mac for `/home/orbit`.
#[gpui_kit::test]
fn switching_servers_never_asks_one_for_the_others_folder(cx: &mut TestAppContext) {
    switch_between_servers(cx, Some(AGENT_HOME));
}

/// Two servers can hold the same path (a checkout at the same place on both machines). The
/// folder does not change on the switch, but its server does, so the tree lists it again on
/// the new server. Before, the tree was cleared and stayed empty.
#[gpui_kit::test]
fn switching_servers_with_the_same_folder_path_lists_it_on_the_new_server(cx: &mut TestAppContext) {
    switch_between_servers(cx, None);
}

/// A thread on another server shows before that server is connected. Files says it is
/// connecting, then lists the folder once the connection is there, through the connection's
/// own events: nobody selects the thread again. Before, the tree stayed empty.
#[gpui_kit::test]
fn files_lists_the_folder_once_the_threads_server_connects(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let (agent_url, agent_requests) = spawn_files_server(AGENT_FILES);
    let (window, app) = mount_app(cx);
    cx.update(|cx| app.update(cx, |app, cx| app.set_shell(kitchen_sink_shell(), cx)));
    show_agents_no_project_thread(cx, window, &app);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.select_right_panel_tab(RightPanelTab::Files, cx)
        })
    });
    render_frames(cx, window);
    let (root, rows, status) = tree(cx, &app);
    assert_eq!(root.as_deref(), Some(AGENT_HOME), "the folder is known");
    assert!(rows.is_empty());
    assert!(
        status.is_some_and(|line| line.starts_with("Connecting")),
        "{status:?}"
    );
    assert!(heard(&agent_requests).is_empty());

    // Only the connection starts. Its status events reach the app and sync the panel.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.connect_linked_for_test("agent", config(agent_url), cx);
        })
    });
    wait_for_rows(cx, &app, AGENT_FILES);
    settle(cx);
    assert!(cx.read(|cx| app.read(cx).linked_connected_for_test("agent")));
    assert_eq!(tree(cx, &app).2, None);
    assert_eq!(
        listed(&agent_requests),
        [AGENT_HOME],
        "the folder is listed once, when the connection arrives"
    );
}

/// An agent's `files_reveal` on a connected No project thread succeeds end to end: Files
/// opens the file on the thread's server, finds the lines and answers `ok`.
#[gpui_kit::test]
fn an_agents_files_reveal_succeeds_on_a_connected_no_project_thread(cx: &mut TestAppContext) {
    use conn_contract::source::{FilesAction, SourceLines};
    cx.executor().allow_parking();
    let (window, app, primary_requests, agent_requests) = mount_with_agent(cx);
    let thread = show_agents_no_project_thread(cx, window, &app);
    wait_for_rows(cx, &app, AGENT_FILES);

    let request = panel_request(json!({
        "requestId": "req-reveal",
        "threadId": thread,
        "panel": "files",
        "focusWindow": false,
    }));
    let mut answer = cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.dispatch_files_action_for_test(
                request,
                Some(FilesAction::Reveal {
                    path: "AGENTS.md".to_owned(),
                    lines: SourceLines {
                        start_line: 1,
                        end_line: 1,
                    },
                    excerpt: "# Agents".to_owned(),
                }),
                Some("agent"),
                cx,
            )
        })
    });
    let mut response = None;
    for _ in 0..300 {
        render_frames(cx, window);
        if let Ok(reply) = answer.try_recv() {
            response = Some(reply);
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let response = response.expect("the reveal is answered");
    assert!(response.panel.ok, "{:?}", response.panel.error);
    assert_eq!(response.panel.error, None);
    cx.read(|cx| {
        assert_eq!(
            app.read(cx).right_panel_tabs().active(),
            Some(&PanelSurface::File("AGENTS.md".to_owned()))
        );
    });
    let read = heard(&agent_requests);
    assert!(
        read.iter().any(|(tag, payload)| tag == "projects.readFile"
            && payload["cwd"] == AGENT_HOME
            && payload["relativePath"] == "AGENTS.md"),
        "agent reads the file: {read:?}"
    );
    let primary = heard(&primary_requests);
    assert!(
        primary
            .iter()
            .all(|(_, payload)| payload["cwd"] != AGENT_HOME),
        "this Mac's server is never asked for agent's folder: {primary:?}"
    );
}

/// A new No project thread is a draft on the server's scratch project, which the shell lists
/// only later. Files already has its folder: the server's scratch folder.
#[gpui_kit::test]
fn a_no_project_draft_browses_the_scratch_folder_before_the_shell_lists_it(
    cx: &mut TestAppContext,
) {
    let (window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.set_scratch_project_for_test(Some("proj-scratch"));
            app.set_scratch_root_for_test("/Users/nick/.conn/scratch");
            app.open_project_draft("proj-scratch".to_owned(), None, cx);
            app.select_right_panel_tab(RightPanelTab::Files, cx);
        })
    });
    render_frames(cx, window);
    cx.read(|cx| {
        assert_eq!(
            app.read(cx).right_panel_tabs().active(),
            Some(&PanelSurface::Kind(RightPanelTab::Files))
        );
    });
    assert_eq!(
        tree(cx, &app).0.as_deref(),
        Some("/Users/nick/.conn/scratch")
    );
}
