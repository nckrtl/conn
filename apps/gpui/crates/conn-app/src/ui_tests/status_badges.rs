//! The status badges of sidebar rows: goal states, a lost environment's bolt, and the requests
//! the user owes, which never hide each other.

use std::time::Duration;

use conn_client::ConnectionStatus;
use conn_contract::from_json;
use conn_state::{ShellState, TimelineEntry};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AppContext as _, Entity, TestAppContext};
use serde_json::json;

use super::sidebar::{agent_sidebar_shell, goal_sidebar_shell};
use super::{kitchen_sink_shell, kitchen_sink_thread, labelled, linked_mini_shell, mount_app};
use crate::app::ConnApp;

fn render(cx: &mut TestAppContext, window: gpui_kit::AnyWindowHandle) {
    cx.run_until_parked();
    let _ = cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.render_frame(cx);
    });
}

/// A goal's state wins over the run's: over work, a working agent and a wait. A request the user
/// owes beats it.
#[gpui_kit::test]
fn goal_states_beat_work_and_waits_but_not_the_users_requests(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    cx.update(|cx| app.update(cx, |app, cx| app.set_shell(goal_sidebar_shell(), cx)));
    render(cx, window);
    for (title, badge, not) in [
        // A working agent: the goal is being checked.
        ("Write the cache schema migration", "Goal", "Working"),
        // A goal thread keeps its badge while its agents work for it.
        ("Build Conn Server thread cache", "Goal", "Waiting"),
        // A question the user owes beats the goal.
        ("Review cache invalidation", "Question", "Goal"),
        // A paused goal on a working agent.
        ("Foreground sync on resume", "Goal paused", "Working"),
    ] {
        assert!(
            labelled(cx, window, &format!("{badge}: {title}")),
            "{title}: {badge}"
        );
        assert!(
            !labelled(cx, window, &format!("{not}: {title}")),
            "{title}: not {not}"
        );
    }
}

/// The kitchen sink beside a linked machine `mini` whose one thread runs.
fn mount_with_mini(
    cx: &mut TestAppContext,
    mini_is_node: bool,
) -> (gpui_kit::AnyWindowHandle, Entity<ConnApp>) {
    let (window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            let target = if mini_is_node {
                super::linked_environments::node_target("mini")
            } else {
                super::linked_environments::unlinked_instance("mini")
            };
            app.set_fleet_for_test(conn_desktop::orbit::OrbitFleet::from_targets(
                vec![target],
                None,
            ));
            let mut mini = linked_mini_shell("/work/mini", "Mini diagnostics");
            mini.threads[0].status = conn_contract::OrchestrationV2ShellThreadStatus::Running;
            app.add_linked_shell_for_test("mini", "mini", mini, cx);
        });
    });
    render(cx, window);
    (window, app)
}

fn report(cx: &mut TestAppContext, app: &Entity<ConnApp>, status: ConnectionStatus) {
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_linked_status_for_test("mini", status, cx)
        });
    });
}

const MINI: &str = "Mini diagnostics";

/// A machine the user keeps linked that loses its connection: its rows wear the red bolt once the
/// connection failed, or it stayed down for the grace however many retries that took; the other
/// machines' rows keep their own status.
#[gpui_kit::test]
fn a_lost_linked_machine_marks_its_rows_disconnected_after_the_grace(cx: &mut TestAppContext) {
    let (window, app) = mount_with_mini(cx, true);
    report(cx, &app, ConnectionStatus::Connected);
    render(cx, window);
    assert!(labelled(cx, window, &format!("Working: {MINI}")));

    // A server restart: retries in quick succession, and inside the grace nothing changes.
    for attempt in 1..=3 {
        report(cx, &app, ConnectionStatus::Reconnecting { attempt });
        cx.executor().advance_clock(Duration::from_millis(300));
        render(cx, window);
        assert!(
            labelled(cx, window, &format!("Working: {MINI}")),
            "no bolt at attempt {attempt}"
        );
    }
    cx.executor().advance_clock(Duration::from_millis(3_100));
    render(cx, window);
    assert!(
        labelled(cx, window, &format!("Working: {MINI}")),
        "no bolt during the grace"
    );
    cx.executor().advance_clock(Duration::from_secs(1));
    render(cx, window);
    assert!(
        labelled(cx, window, &format!("Disconnected: {MINI}")),
        "the bolt once the grace is over"
    );
    // The primary's rows keep theirs.
    assert!(labelled(cx, window, "Failed: Failed thread card"));
    assert!(labelled(
        cx,
        window,
        "Working: Unselected background working thread"
    ));

    report(cx, &app, ConnectionStatus::Connected);
    render(cx, window);
    assert!(labelled(cx, window, &format!("Working: {MINI}")), "back");

    // A second attempt alone is no bolt; a failure needs no grace.
    report(cx, &app, ConnectionStatus::Reconnecting { attempt: 2 });
    render(cx, window);
    assert!(labelled(cx, window, &format!("Working: {MINI}")));
    report(cx, &app, ConnectionStatus::Failed("refused".to_owned()));
    render(cx, window);
    assert!(labelled(cx, window, &format!("Disconnected: {MINI}")));
}

/// An Instance work connects only on demand never wears the bolt; once the user links it, it
/// does. A machine switched off never does.
#[gpui_kit::test]
fn no_bolt_for_an_on_demand_instance_or_a_switched_off_machine(cx: &mut TestAppContext) {
    let (window, app) = mount_with_mini(cx, false);
    let lost = |cx: &mut TestAppContext| {
        cx.read(|cx| {
            let mut ids: Vec<String> = app
                .read(cx)
                .offline_environments()
                .linked
                .into_iter()
                .collect();
            ids.sort();
            ids
        })
    };
    // Work on it holds it connected.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.apply_work_demand_for_test(
                &[conn_cache::RemoteChildWork {
                    parent_thread_id: "thread-selected".to_owned(),
                    environment_id: "mini".to_owned(),
                    thread_id: "thread-mini".to_owned(),
                }],
                cx,
            );
        });
    });
    report(cx, &app, ConnectionStatus::Failed("refused".to_owned()));
    render(cx, window);
    assert!(
        lost(cx).is_empty(),
        "an on-demand Instance is no link of the user's"
    );

    cx.update(|cx| app.update(cx, |app, cx| app.set_linked_instance("mini", true, cx)));
    report(cx, &app, ConnectionStatus::Failed("refused".to_owned()));
    assert_eq!(lost(cx), ["mini"], "a linked Instance is");

    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_linked_environment_enabled("mini", false, cx)
        });
    });
    render(cx, window);
    assert!(lost(cx).is_empty(), "switched off");
    assert!(!labelled(cx, window, &format!("Disconnected: {MINI}")));
}

/// A task delegated to a machine that is lost: its row wears the bolt, and the thread it works
/// for no longer reads Waiting on it.
#[gpui_kit::test]
fn a_child_on_a_lost_machine_wears_the_bolt_and_holds_no_parent_at_waiting(
    cx: &mut TestAppContext,
) {
    let (window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.set_fleet_for_test(conn_desktop::orbit::OrbitFleet::from_targets(
                vec![super::linked_environments::node_target("mini")],
                None,
            ));
            let primary = app.primary_environment_id_for_test();
            let mut mini = linked_mini_shell("/work/mini", MINI);
            mini.threads[0].status = conn_contract::OrchestrationV2ShellThreadStatus::Running;
            mini.threads[0].activity_run_status =
                Some(Some(from_json(json!("running")).expect("a run status")));
            mini.threads[0].delegated_from = Some(
                from_json(json!({
                    "environmentId": primary,
                    "threadId": "thread-selected",
                    "title": "Selected kitchen-sink thread",
                }))
                .expect("a delegation"),
            );
            app.add_linked_shell_for_test("mini", "mini", mini, cx);
            app.set_linked_status_for_test("mini", ConnectionStatus::Connected, cx);
        });
    });
    render(cx, window);
    assert!(labelled(cx, window, &format!("Working: {MINI}")));
    assert!(labelled(
        cx,
        window,
        "Waiting: Selected kitchen-sink thread"
    ));

    report(cx, &app, ConnectionStatus::Failed("refused".to_owned()));
    render(cx, window);
    assert!(labelled(cx, window, &format!("Disconnected: {MINI}")));
    assert!(
        !labelled(cx, window, "Waiting: Selected kitchen-sink thread"),
        "a child on a lost machine holds no parent at Waiting"
    );
}

/// The open thread waits on an approval and a question at once. The request stack shows both,
/// one after the other: answering either one leaves the other, and the row follows.
#[gpui_kit::test]
fn answering_an_approval_or_a_question_never_drops_the_other(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    // The kitchen-sink timeline asks a question; add an approval, and leave its secret request
    // out.
    let mut thread = kitchen_sink_thread();
    for entry in &mut thread.entries {
        if let TimelineEntry::SecretRequest { pending, .. } = entry {
            *pending = false;
        }
    }
    thread.entries.push(TimelineEntry::Approval {
        id: "approval-1".to_owned(),
        title: "cargo test --workspace".to_owned(),
        detail: None,
    });
    thread
        .approval_requests
        .insert("approval-1".to_owned(), "req-approval-1".to_owned());
    thread.pending_requests.insert(
        "req-approval-1".to_owned(),
        conn_state::PendingRequest {
            answerable: true,
            supports_feedback: false,
        },
    );
    let summary = |kind: Option<&str>| -> ShellState {
        let mut shell = kitchen_sink_shell();
        let row = shell
            .threads
            .iter_mut()
            .find(|t| t.id == "thread-selected")
            .expect("the open thread");
        row.status = conn_contract::OrchestrationV2ShellThreadStatus::Waiting;
        row.pending_runtime_request = kind.map(|kind| {
            from_json(json!({"id": "req", "kind": kind, "createdAt": "2026-11-22T15:00:00.000Z"}))
                .expect("a summary")
        });
        shell
    };
    let set = |cx: &mut TestAppContext, shell: ShellState, thread: conn_state::ThreadState| {
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.set_shell(shell, cx);
                app.set_thread_for_test("thread-selected".to_owned(), thread, cx);
            });
        });
        render(cx, window);
    };
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    let stack = |cx: &mut TestAppContext| cx.read(|cx| chat.read(cx).request_stack_for_test().0);
    let row = "Selected kitchen-sink thread";

    set(cx, summary(Some("permission")), thread.clone());
    assert_eq!(stack(cx), 2, "the question and the approval");
    assert!(
        labelled(cx, window, &format!("Waiting: {row}")),
        "approval first"
    );

    // The approval is answered: the question is still there, and the row shows it.
    let mut answered = thread.clone();
    answered.revision = thread.revision.wrapping_add(1_000_000);
    answered.pending_requests.remove("req-approval-1");
    set(cx, summary(Some("user_input")), answered);
    assert_eq!(stack(cx), 1);
    assert!(labelled(cx, window, "VMPal"), "the question shows");
    assert!(!labelled(cx, window, "Approve"), "the approval is gone");
    assert!(labelled(cx, window, &format!("Question: {row}")));

    // The other way round: the question is answered first, and the approval stays.
    let mut answered = thread.clone();
    answered.revision = thread.revision.wrapping_add(2_000_000);
    for entry in &mut answered.entries {
        if let TimelineEntry::UserInputRequest { pending, .. } = entry {
            *pending = false;
        }
    }
    set(cx, summary(Some("permission")), answered);
    assert_eq!(stack(cx), 1);
    assert!(labelled(cx, window, "Approve"), "the approval shows");
    assert!(!labelled(cx, window, "VMPal"));
    assert!(labelled(cx, window, &format!("Waiting: {row}")));
}

/// Rows of a quiet sidebar never wear the bolt when no environment is lost.
#[gpui_kit::test]
fn a_connected_sidebar_has_no_bolt(cx: &mut TestAppContext) {
    let (window, app) = mount_app(cx);
    cx.update(|cx| app.update(cx, |app, cx| app.set_shell(agent_sidebar_shell(), cx)));
    render(cx, window);
    assert!(!labelled(
        cx,
        window,
        "Disconnected: Build Conn Server thread cache"
    ));
}
