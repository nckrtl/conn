//! Opening a subagent from its parent's Subagents: on the server its row came from, and only
//! while that server is connected.

use super::details_agents::{mount, parent_thread};
use super::*;

const PARENT: &str = "thread-selected";

#[gpui_kit::test]
fn a_cached_child_on_an_unconnected_server_shows_the_notice(cx: &mut TestAppContext) {
    let (window, app) = mount(cx, true, false);
    assert!(!cx.read(|cx| app.read(cx).linked_connected_for_test("mini")));
    click_row(cx, window, "Toggle thread details panel", MouseButton::Left);
    click_row(
        cx,
        window,
        "Open thread Set up executor v2 + Orbit MCP for conn machine",
        MouseButton::Left,
    );
    let notice = cx.read(|cx| app.read(cx).unconnected_notice_for_test(cx));
    assert!(
        notice.is_some(),
        "no notice; opened {:?}",
        open_thread(cx, &app)
    );
}

#[gpui_kit::test]
fn a_child_named_by_its_servers_own_id_opens_on_the_connected_target(cx: &mut TestAppContext) {
    let (window, app) = mount(cx, false, false);
    let _requests = connect_mini(cx, &app);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_linked_config_for_test("mini", server_config_of("mini-reported-id"));
            let mut mini = linked_mini_shell("/work/mini", "Mini diagnostics");
            mini.threads[0].delegated_from = Some(
                from_json(json!({
                    "environmentId":"agent","threadId":PARENT,"title":"Parent"
                }))
                .unwrap(),
            );
            app.add_linked_shell_for_test("mini", "Mini", mini, cx);
            let mut parent = parent_thread(true, false);
            let TimelineEntry::Subagent {
                remote_child: Some(remote),
                ..
            } = &mut parent.entries[0]
            else {
                unreachable!()
            };
            remote.environment_id = "mini-reported-id".to_owned();
            app.set_thread_for_test(PARENT.to_owned(), parent, cx);
        })
    });
    click_row(cx, window, "Toggle thread details panel", MouseButton::Left);
    click_row(
        cx,
        window,
        "Open thread Set up executor v2 + Orbit MCP for conn machine",
        MouseButton::Left,
    );
    assert_eq!(
        open_thread(cx, &app).as_deref(),
        Some("thread-mini"),
        "click on connected mini's alias"
    );
}

#[gpui_kit::test]
fn a_paged_in_child_subscribes_on_the_server_that_paged_it_in(cx: &mut TestAppContext) {
    let (window, app) = mount(cx, false, false);
    let rx = connect_mini(cx, &app);
    let base = linked_mini_shell("/work/mini", "Mini diagnostics");
    let mut task = base.threads[0].clone();
    task.id = "thread-old-task".to_owned();
    task.title = "Old mini task".to_owned();
    task.settled_at = Some("2026-11-09T09:00:00.000Z".to_owned());
    task.delegated_from = Some(
        from_json(json!({"environmentId": "agent", "threadId": PARENT, "title": "Parent"}))
            .unwrap(),
    );
    let mut mini = ShellState::default();
    mini.apply(
        from_json(json!({"kind": "snapshot", "snapshot": {
            "schemaVersion": 1, "snapshotSequence": 5,
            "projects": [serde_json::to_value(&base.projects[0]).unwrap()],
            "threads": [], "archivedThreads": [],
            "olderSettled": {"before": "2026-11-12T00:00:00.000Z", "asOfSequence": 5,
                "counts": [{"projectId": "proj-mini", "count": 1}]}
        }}))
        .unwrap(),
    );
    let request = mini.next_older_page(0, 5).expect("a page to read");
    mini.older_page_started(&request);
    mini.apply_older_page(
        &request,
        from_json(json!({"snapshotSequence": 5, "counts": [],
            "threads": [serde_json::to_value(&task).unwrap()]}))
        .unwrap(),
    );
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.add_linked_shell_for_test("mini", "nick", mini, cx);
        });
    });

    click_row(cx, window, "Toggle thread details panel", MouseButton::Left);
    click_row(cx, window, "Previous agents", MouseButton::Left);
    click_row(cx, window, "Open thread Old mini task", MouseButton::Left);
    loop {
        let id = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("no mini subscribeThread");
        if id == "thread-old-task" {
            break;
        }
    }
}

#[gpui_kit::test]
fn a_server_switch_clears_the_notice(cx: &mut TestAppContext) {
    let (_window, app) = mount(cx, false, false);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.open_remote_child("unconnected", "absent", cx)
        })
    });
    assert_eq!(
        cx.read(|cx| app.read(cx).unconnected_notice_for_test(cx))
            .as_deref(),
        Some("unconnected")
    );
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.switch_server_state_for_test(cx);
            let shell = linked_mini_shell("/work/new", "New server thread");
            app.apply_batch_for_test(
                vec![
                    ClientEvent::Shell(
                        from_json(json!({"kind":"snapshot","snapshot":{
                "schemaVersion":1,"snapshotSequence":5,"projects":shell.projects,
                "threads":shell.threads,"archivedThreads":[]}}))
                        .unwrap(),
                    ),
                    ClientEvent::Shell(from_json(json!({"kind":"synchronized"})).unwrap()),
                ],
                cx,
            );
        })
    });
    assert_eq!(open_thread(cx, &app).as_deref(), Some("thread-mini"));
    assert!(
        cx.read(|cx| app.read(cx).unconnected_notice_for_test(cx))
            .is_none(),
        "a different selected thread is still hidden by the old notice"
    );
}

#[gpui_kit::test]
fn an_opened_child_stays_open_through_an_unrelated_update(cx: &mut TestAppContext) {
    let (_window, app) = mount(cx, false, false);
    let rx = connect_mini(cx, &app);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.apply_event_for_test(
                ClientEvent::Shell(from_json(json!({"kind":"synchronized"})).unwrap()),
                cx,
            );
            app.select_thread("thread-mini", cx);
            app.open_local_child("idle-child", cx);
        })
    });
    assert_eq!(
        open_thread(cx, &app).as_deref(),
        Some("idle-child"),
        "initial click"
    );
    loop {
        let id = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("no mini subscribeThread");
        if id == "idle-child" {
            break;
        }
    }
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            let updated = app.shell().find_thread(PARENT).unwrap().clone();
            app.apply_batch_for_test(
                vec![ClientEvent::Shell(from_json(json!({
            "kind":"thread.updated","location":"active","sequence":10000,"thread":updated
        })).unwrap())],
                cx,
            );
        })
    });
    assert_eq!(
        open_thread(cx, &app).as_deref(),
        Some("idle-child"),
        "after unrelated primary update"
    );
}
