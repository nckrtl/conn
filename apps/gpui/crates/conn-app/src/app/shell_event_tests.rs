//! Shell events at fleet scale: a burst of shell items merges the linked shells at most once, and
//! a linked change updates the merged list in place.
//!
//! `shell_event_bench` (ignored) times one batch on a 4,800-thread fleet shaped like Nick's:
//! `cargo test --release -p conn-app --bin conn-app shell_event_bench -- --ignored --nocapture`.

use conn_client::ClientEvent;
use conn_contract::from_json;
use conn_state::{ShellState, ShellStreamItem};
use gpui_kit::{Entity, TestAppContext};
use serde_json::{Value, json};

use super::ConnApp;
use crate::ui_tests::mount_app;

const PRIMARY: &str = "http://primary.test";
const HOUR_MS: i64 = 60 * 60 * 1000;

fn now_ms() -> i64 {
    i64::try_from(crate::drafts::now_ms()).unwrap_or(i64::MAX)
}

/// `ms` since the epoch as an RFC 3339 timestamp.
fn iso(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let (days, rest) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Howard Hinnant's days-to-civil algorithm.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60,
        ms.rem_euclid(1000)
    )
}

/// How a fixture thread stands.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Run {
    Idle,
    Running,
    Completed,
}

/// The wire JSON of a thread. `parent` makes it a subagent; `settled_hours_ago` settles it.
fn thread_json(
    id: &str,
    project: &str,
    parent: Option<&str>,
    run: Run,
    settled_hours_ago: Option<i64>,
    updated_ms: i64,
) -> Value {
    let settled_at = settled_hours_ago.map(|hours| iso(now_ms() - hours * HOUR_MS));
    json!({
        "createdBy": "user",
        "creationSource": "web",
        "id": id,
        "projectId": project,
        "title": format!("Thread {id}"),
        "providerInstanceId": "claude-default",
        "modelSelection": { "provider": "claude", "model": "claude-sonnet-4-6" },
        "runtimeMode": "auto-accept-edits",
        "interactionMode": "default",
        "branch": "main",
        "worktreePath": null,
        "lineage": {
            "parentThreadId": parent,
            "relationshipToParent": parent.map(|_| "subagent"),
            "rootThreadId": parent.unwrap_or(id)
        },
        "forkedFrom": null,
        "activeProviderThreadId": null,
        "latestRunId": "run-1",
        "activeRunId": null,
        "activityRunStatus": null,
        "status": match run {
            Run::Idle => "idle",
            Run::Running => "running",
            Run::Completed => "completed",
        },
        "pendingRuntimeRequest": null,
        "latestVisibleMessage": null,
        "latestUserMessageAt": null,
        "hasActionableProposedPlan": false,
        "itemCount": 2,
        "visibleItemCount": 2,
        "pinnedAt": null,
        "pinOrderKey": null,
        "settledOverride": settled_at.as_ref().map(|_| "settled"),
        "settledAt": settled_at,
        "archivedAt": null,
        "lastVisitedAt": null,
        "createdAt": iso(updated_ms - HOUR_MS),
        "updatedAt": iso(updated_ms),
    })
}

fn project_json(id: &str) -> Value {
    json!({
        "id": id, "title": id, "workspaceRoot": format!("/work/{id}"),
        "defaultModelSelection": null, "scripts": [],
        "createdAt": "2026-11-01T09:00:00.000Z", "updatedAt": "2026-11-01T09:00:00.000Z"
    })
}

fn snapshot(project: &str, threads: Vec<Value>) -> ShellStreamItem {
    from_json(json!({
        "kind": "snapshot",
        "snapshot": {
            "schemaVersion": 1,
            "snapshotSequence": 1,
            "projects": [project_json(project)],
            "threads": threads,
            "archivedThreads": []
        }
    }))
    .expect("snapshot decodes")
}

fn updated(sequence: i64, thread: Value) -> ShellStreamItem {
    from_json(json!({
        "kind": "thread.updated", "sequence": sequence, "location": "active", "thread": thread
    }))
    .expect("update decodes")
}

fn removed(sequence: i64, id: &str) -> ShellStreamItem {
    from_json(json!({
        "kind": "thread.removed", "sequence": sequence, "location": "active", "threadId": id
    }))
    .expect("removal decodes")
}

/// The shape of one environment's shell.
struct EnvShape {
    prefix: &'static str,
    top_level: usize,
    top_level_unsettled: usize,
    children: usize,
    children_running: usize,
    children_completed_unsettled: usize,
}

/// When the `n`th settled fixture thread settled: one in three within the last day, the rest
/// up to two months ago.
fn settled_hours_ago(n: usize) -> i64 {
    let n = i64::try_from(n).unwrap_or(0);
    if n % 3 == 0 {
        1 + n % 20
    } else {
        30 + n % 1400
    }
}

/// One environment's threads: top-level threads (a few unsettled, two of them running) and
/// subagents under the unsettled ones (some running, some finished but unsettled, the rest
/// settled). Settle times spread over two months, so most have passed their 24 hours.
fn env_threads(shape: &EnvShape) -> Vec<Value> {
    let now = now_ms();
    let project = format!("p-{}", shape.prefix);
    let mut threads = Vec::with_capacity(shape.top_level + shape.children);
    for n in 0..shape.top_level {
        let id = format!("{}-top-{n}", shape.prefix);
        let unsettled = n < shape.top_level_unsettled;
        let run = if unsettled && n < 2 {
            Run::Running
        } else {
            Run::Idle
        };
        let settled = (!unsettled).then(|| settled_hours_ago(n));
        threads.push(thread_json(
            &id,
            &project,
            None,
            run,
            settled,
            now - i64::try_from(n).unwrap_or(0) * 60_000,
        ));
    }
    let parents = shape.top_level_unsettled.max(1);
    for n in 0..shape.children {
        let id = format!("{}-child-{n}", shape.prefix);
        let parent = format!("{}-top-{}", shape.prefix, n % parents);
        let (run, settled) = if n < shape.children_running {
            (Run::Running, None)
        } else if n < shape.children_running + shape.children_completed_unsettled {
            (Run::Completed, None)
        } else {
            (Run::Completed, Some(settled_hours_ago(n)))
        };
        threads.push(thread_json(
            &id,
            &project,
            Some(&parent),
            run,
            settled,
            now - i64::try_from(n).unwrap_or(0) * 30_000,
        ));
    }
    threads
}

/// Nick's fleet as the reviews counted it: a primary shell of 3,074 threads (2,956 subagents,
/// 417 unsettled, 398 of those finished subagents) and linked shells of 1,710, 35 and 10.
fn fleet() -> (EnvShape, Vec<(&'static str, EnvShape)>) {
    (
        EnvShape {
            prefix: "nick",
            top_level: 118,
            top_level_unsettled: 19,
            children: 2956,
            children_running: 23,
            children_completed_unsettled: 375,
        },
        vec![
            (
                "mini",
                EnvShape {
                    prefix: "mini",
                    top_level: 160,
                    top_level_unsettled: 40,
                    children: 1550,
                    children_running: 9,
                    children_completed_unsettled: 70,
                },
            ),
            (
                "vm",
                EnvShape {
                    prefix: "vm",
                    top_level: 20,
                    top_level_unsettled: 12,
                    children: 15,
                    children_running: 2,
                    children_completed_unsettled: 12,
                },
            ),
            (
                "studio",
                EnvShape {
                    prefix: "studio",
                    top_level: 6,
                    top_level_unsettled: 3,
                    children: 4,
                    children_running: 0,
                    children_completed_unsettled: 2,
                },
            ),
        ],
    )
}

/// A small fleet of the same shape, for the behaviour tests.
fn small_fleet() -> (EnvShape, Vec<(&'static str, EnvShape)>) {
    let shape = |prefix| EnvShape {
        prefix,
        top_level: 8,
        top_level_unsettled: 4,
        children: 12,
        children_running: 2,
        children_completed_unsettled: 4,
    };
    (
        shape("nick"),
        vec![("mini", shape("mini")), ("vm", shape("vm"))],
    )
}

/// Mounts the app on `fleet`.
fn mount_fleet(
    cx: &mut TestAppContext,
    (primary, linked): (EnvShape, Vec<(&'static str, EnvShape)>),
) -> Entity<ConnApp> {
    let (_, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.server_url = Some(PRIMARY.to_owned());
            for (env, shape) in &linked {
                let mut shell = ShellState::default();
                shell.apply(snapshot(&format!("p-{env}"), env_threads(shape)));
                app.add_linked_shell_for_test(env, env, shell, cx);
            }
            let primary_snapshot = snapshot("p-nick", env_threads(&primary));
            app.apply_batch_for_test(vec![ClientEvent::Shell(primary_snapshot)], cx);
        });
    });
    app
}

fn counts(cx: &mut TestAppContext, app: &Entity<ConnApp>) -> super::linked::MergeCounts {
    cx.read(|cx| app.read(cx).merge_counts_for_test())
}

fn title(cx: &mut TestAppContext, app: &Entity<ConnApp>, id: &str) -> Option<String> {
    cx.read(|cx| app.read(cx).shell.find_thread(id).map(|t| t.title.clone()))
}

fn renamed(id: &str, project: &str, title: &str) -> Value {
    let mut thread = thread_json(id, project, None, Run::Running, None, now_ms());
    thread["title"] = json!(title);
    thread
}

#[gpui_kit::test]
fn a_burst_of_primary_shell_items_merges_the_linked_shells_at_most_once(cx: &mut TestAppContext) {
    let app = mount_fleet(cx, small_fleet());
    for expanded in [false, true] {
        cx.update(|cx| app.update(cx, |app, _| app.sidebar.settled_expanded = expanded));
        let before = counts(cx, &app);
        // Five updates of threads only the primary holds: the merged shell takes them in place.
        let burst: Vec<ClientEvent> = (0..5)
            .map(|n| {
                let id = format!("nick-top-{n}");
                let mut thread = renamed(&id, "p-nick", &format!("renamed {n}"));
                thread["updatedAt"] = json!(iso(now_ms() + (n + 1) * 60_000));
                ClientEvent::Shell(updated(100 + n, thread))
            })
            .collect();
        cx.update(|cx| app.update(cx, |app, cx| app.apply_batch_for_test(burst, cx)));
        assert_eq!(
            counts(cx, &app).full,
            before.full,
            "no merge for primary-only changes (shelf open: {expanded})"
        );
        assert_eq!(title(cx, &app, "nick-top-3").as_deref(), Some("renamed 3"));
        assert!(
            title(cx, &app, "mini-top-1").is_some(),
            "linked rows stay listed"
        );
        let first = cx.read(|cx| app.read(cx).shell.threads[0].id.clone());
        assert_eq!(first, "nick-top-4", "the latest update sorts first");
    }

    // A snapshot in a burst merges once, however many items follow it.
    let before = counts(cx, &app);
    let (primary, _) = small_fleet();
    let mut burst = vec![ClientEvent::Shell(snapshot(
        "p-nick",
        env_threads(&primary),
    ))];
    burst.extend((0..3).map(|n| {
        ClientEvent::Shell(updated(
            200 + n,
            renamed("nick-top-0", "p-nick", &format!("again {n}")),
        ))
    }));
    cx.update(|cx| app.update(cx, |app, cx| app.apply_batch_for_test(burst, cx)));
    assert_eq!(
        counts(cx, &app).full,
        before.full + 1,
        "one merge per burst"
    );
    assert_eq!(title(cx, &app, "nick-top-0").as_deref(), Some("again 2"));
    assert!(title(cx, &app, "vm-child-3").is_some());

    // A primary change to a thread a linked environment also holds lets the merge decide.
    let before = counts(cx, &app);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.apply_batch_for_test(
                vec![ClientEvent::Shell(updated(
                    300,
                    renamed("mini-top-2", "p-nick", "collides"),
                ))],
                cx,
            );
        });
    });
    assert_eq!(counts(cx, &app).full, before.full + 1);
}

#[gpui_kit::test]
fn a_linked_shell_change_updates_the_merged_list_in_place(cx: &mut TestAppContext) {
    let app = mount_fleet(cx, small_fleet());
    cx.update(|cx| app.update(cx, |app, _| app.sidebar.settled_expanded = true));
    let before = counts(cx, &app);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.apply_linked_shell_batch_for_test(
                "mini",
                vec![
                    updated(10, renamed("mini-top-1", "p-mini", "mini renamed")),
                    updated(11, renamed("mini-new", "p-mini", "mini new")),
                    removed(12, "mini-top-3"),
                ],
                cx,
            );
        });
    });
    let after = counts(cx, &app);
    assert_eq!(after.full, before.full, "no full merge, shelf open or not");
    assert_eq!(
        after.in_place,
        before.in_place + 1,
        "one update for the batch"
    );
    assert_eq!(
        title(cx, &app, "mini-top-1").as_deref(),
        Some("mini renamed")
    );
    assert_eq!(title(cx, &app, "mini-new").as_deref(), Some("mini new"));
    assert!(title(cx, &app, "mini-top-3").is_none(), "the removal shows");
    assert_eq!(
        cx.read(|cx| app.read(cx).thread_environment_for_test("mini-new")),
        Some("mini".to_owned())
    );

    // A linked thread with the id of a primary one stays hidden behind the primary's copy.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.apply_linked_shell_batch_for_test(
                "vm",
                vec![updated(13, renamed("nick-top-1", "p-vm", "vm's copy"))],
                cx,
            );
        });
    });
    assert_eq!(
        title(cx, &app, "nick-top-1").as_deref(),
        Some("Thread nick-top-1")
    );
    assert_eq!(
        cx.read(|cx| app.read(cx).thread_environment_for_test("nick-top-1")),
        None
    );
}

fn batches(cx: &mut TestAppContext, app: &Entity<ConnApp>) -> super::linked::LinkedBatchCounts {
    cx.read(|cx| app.read(cx).linked_batch_counts_for_test())
}

/// The wire JSON of the merged shell's copy of `id`: an update with it changes nothing.
fn held_copy(cx: &mut TestAppContext, app: &Entity<ConnApp>, id: &str) -> Value {
    cx.read(|cx| {
        let thread = app.read(cx).shell.find_thread(id).cloned();
        conn_contract::to_json(&thread.expect("the thread is listed"))
    })
}

fn select(cx: &mut TestAppContext, app: &Entity<ConnApp>, id: &str) {
    cx.update(|cx| {
        app.update(cx, |app, _| {
            app.layout.selected_thread_id = Some(id.to_owned());
        });
    });
}

fn linked_batch(
    cx: &mut TestAppContext,
    app: &Entity<ConnApp>,
    environment: &str,
    items: Vec<ShellStreamItem>,
) {
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.apply_linked_shell_batch_for_test(environment, items, cx);
        });
    });
}

#[gpui_kit::test]
fn an_unchanged_linked_thread_update_merges_syncs_and_draws_nothing(cx: &mut TestAppContext) {
    let app = mount_fleet(cx, small_fleet());
    select(cx, &app, "nick-top-0");
    let (merges, before) = (counts(cx, &app), batches(cx, &app));
    // What a busy environment sends again and again: its threads as they already are.
    let items = ["mini-top-1", "mini-child-0", "mini-top-2"]
        .iter()
        .enumerate()
        .map(|(n, id)| updated(40 + i64::try_from(n).unwrap_or(0), held_copy(cx, &app, id)))
        .collect();
    linked_batch(cx, &app, "mini", items);
    let after = batches(cx, &app);
    assert_eq!(counts(cx, &app), merges, "no merge, in place or full");
    assert_eq!(after.batches, before.batches + 1);
    assert_eq!(after.chat_syncs, before.chat_syncs, "no chat sync");
    assert_eq!(after.redraws, before.redraws, "no redraw");
}

#[gpui_kit::test]
fn a_background_linked_change_redraws_the_list_without_syncing_the_chat(cx: &mut TestAppContext) {
    let app = mount_fleet(cx, small_fleet());
    select(cx, &app, "nick-top-0");
    let (merges, before) = (counts(cx, &app), batches(cx, &app));
    linked_batch(
        cx,
        &app,
        "mini",
        vec![updated(50, renamed("mini-top-1", "p-mini", "renamed live"))],
    );
    let after = batches(cx, &app);
    assert_eq!(counts(cx, &app).in_place, merges.in_place + 1);
    assert_eq!(counts(cx, &app).full, merges.full);
    assert_eq!(
        title(cx, &app, "mini-top-1").as_deref(),
        Some("renamed live"),
        "the change reaches the list at once"
    );
    assert_eq!(after.redraws, before.redraws + 1, "the list draws again");
    assert_eq!(
        after.chat_syncs, before.chat_syncs,
        "the chat is not synced"
    );
}

#[gpui_kit::test]
fn a_linked_change_to_the_open_thread_or_its_subagents_syncs_the_chat(cx: &mut TestAppContext) {
    let app = mount_fleet(cx, small_fleet());
    select(cx, &app, "mini-top-0");
    let before = batches(cx, &app);
    // A subagent of the open thread: its card and approvals live in the chat.
    let mut child = held_copy(cx, &app, "mini-child-0");
    child["status"] = json!("completed");
    child["updatedAt"] = json!(iso(now_ms() + 60_000));
    linked_batch(cx, &app, "mini", vec![updated(60, child)]);
    let after_child = batches(cx, &app);
    assert_eq!(after_child.chat_syncs, before.chat_syncs + 1);
    assert_eq!(after_child.redraws, before.redraws + 1);

    // The open thread itself.
    linked_batch(
        cx,
        &app,
        "mini",
        vec![updated(
            61,
            renamed("mini-top-0", "p-mini", "open, renamed"),
        )],
    );
    assert_eq!(batches(cx, &app).chat_syncs, after_child.chat_syncs + 1);
    assert_eq!(
        title(cx, &app, "mini-top-0").as_deref(),
        Some("open, renamed")
    );

    // A thread that leaves the list may have been a child: the chat catches up.
    let synced = batches(cx, &app).chat_syncs;
    linked_batch(cx, &app, "mini", vec![removed(62, "mini-top-3")]);
    assert_eq!(batches(cx, &app).chat_syncs, synced + 1);
}

#[gpui_kit::test]
fn repeated_pairing_failures_back_off_exponentially_without_merging_or_drawing(
    cx: &mut TestAppContext,
) {
    let app = mount_fleet(cx, small_fleet());
    let (merges, before) = (counts(cx, &app), batches(cx, &app));
    let mut waits = Vec::new();
    for _ in 0..9 {
        let started = now_ms();
        let retry_at = cx
            .update(|cx| {
                app.update(cx, |app, cx| {
                    app.pairing_failed_for_test("nick-vm", "conn.pairing_outcome_unknown", cx)
                })
            })
            .expect("the failure is recorded");
        // Whole seconds: the clock moves a little between the two reads.
        waits.push((retry_at - started + 500) / 1000);
        let planner_wait = cx.read(|cx| app.read(cx).pair_wait_for_test("nick-vm"));
        assert_eq!(
            planner_wait,
            Some(retry_at - conn_desktop::orbit::linked::LINKED_PAIRING_RETRY_MS),
            "the planner holds the pairing back until the backoff ends"
        );
    }
    assert_eq!(
        waits,
        vec![30, 60, 120, 240, 480, 960, 1800, 1800, 1800],
        "doubling from 30 seconds, capped at 30 minutes"
    );
    assert_eq!(counts(cx, &app), merges, "a failure merges nothing");
    assert_eq!(batches(cx, &app), before, "nor syncs or draws");

    // The user's retry (a subagent click, the Settings switch) starts over.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_linked_instance("nick-vm", true, cx);
        });
    });
    let started = now_ms();
    let retry_at = cx
        .update(|cx| {
            app.update(cx, |app, cx| {
                app.pairing_failed_for_test("nick-vm", "conn.pairing_outcome_unknown", cx)
            })
        })
        .expect("the failure is recorded");
    assert_eq!((retry_at - started + 500) / 1000, 30);
}

#[gpui_kit::test]
fn a_grandchild_that_starts_asking_subscribes_from_the_open_root(cx: &mut TestAppContext) {
    let app = mount_fleet(cx, small_fleet());
    // root mini-top-0 -> child mini-child-0 (running) -> grandchild, all on mini.
    let grandchild = |pending: bool| {
        let mut thread = thread_json(
            "mini-grand",
            "p-mini",
            Some("mini-child-0"),
            Run::Running,
            None,
            now_ms(),
        );
        // Its run is live, so the question waits on the user.
        thread["activeRunId"] = json!("run-grand");
        thread["activityRunStatus"] = json!("running");
        if pending {
            thread["pendingRuntimeRequest"] = json!({
                "id": "req-grand", "kind": "command",
                "createdAt": "2026-11-22T15:00:00.000Z", "blocking": true,
            });
        }
        thread
    };
    linked_batch(cx, &app, "mini", vec![updated(70, grandchild(false))]);
    select(cx, &app, "mini-top-0");
    cx.update(|cx| app.update(cx, |app, cx| app.sync_chat(cx)));
    let holds =
        |cx: &mut TestAppContext| cx.read(|cx| app.read(cx).child_approvals.holds("mini-grand"));
    assert!(!holds(cx), "nothing asks yet");

    // Only the grandchild's row changes: it asks for an approval.
    let before = batches(cx, &app);
    linked_batch(cx, &app, "mini", vec![updated(71, grandchild(true))]);
    assert_eq!(batches(cx, &app).chat_syncs, before.chat_syncs + 1);
    assert!(
        holds(cx),
        "the open root subscribes to the grandchild's approval"
    );
}

/// A Node the planner pairs with: registered, no saved session.
fn unpaired_node(server_id: &str) -> conn_desktop::orbit::OrbitServerTarget {
    use conn_desktop::orbit::{OrbitServerTarget, OrbitTargetKind, OrbitTargetStatus};
    OrbitServerTarget {
        server_id: server_id.to_owned(),
        label: server_id.to_owned(),
        url: format!("https://{server_id}.example.test"),
        server_version: None,
        registered_by: None,
        status: OrbitTargetStatus::Registered,
        cleanup_pending: false,
        kind: OrbitTargetKind::Node {
            node_name: server_id.to_owned(),
            roles: Vec::new(),
            is_primary_agent: false,
        },
    }
}

#[gpui_kit::test]
fn a_manual_retry_or_a_new_primary_pairs_at_once_after_a_failure(cx: &mut TestAppContext) {
    let (_window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, _| {
            app.set_fleet_for_test(conn_desktop::orbit::OrbitFleet::from_targets(
                vec![unpaired_node("nick-vm")],
                None,
            ));
        });
    });
    let planned = |cx: &mut TestAppContext| cx.read(|cx| app.read(cx).planned_pairings_for_test());
    let fail = |cx: &mut TestAppContext| {
        cx.update(|cx| {
            app.update(cx, |app, cx| {
                app.pairing_failed_for_test("nick-vm", "conn.pairing_outcome_unknown", cx);
            });
        });
    };
    assert_eq!(planned(cx), vec!["nick-vm".to_owned()]);
    fail(cx);
    assert!(planned(cx).is_empty(), "a failure waits out its backoff");

    // The Settings switch, off and on again, is a retry: it pairs now, not in five minutes.
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_linked_environment_enabled("nick-vm", false, cx);
            app.set_linked_environment_enabled("nick-vm", true, cx);
        });
    });
    assert_eq!(planned(cx), vec!["nick-vm".to_owned()]);

    // So does a new primary connection.
    fail(cx);
    assert!(planned(cx).is_empty());
    cx.update(|cx| app.update(cx, |app, _| app.reset_linked_environments()));
    assert_eq!(planned(cx), vec!["nick-vm".to_owned()]);
}

/// A linked connection that never answers: the test hands its events in itself.
fn silent_config() -> conn_client::ServerConfig {
    conn_client::ServerConfig {
        http_base_url: url::Url::parse("http://127.0.0.1:9").expect("a url"),
        credential: conn_client::Credential::Bearer("test-token".to_owned()),
    }
}

#[gpui_kit::test]
fn an_event_of_a_replaced_connection_is_dropped_when_its_batch_applies(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let (_window, app) = mount_app(cx);
    let generation =
        |cx: &mut TestAppContext| cx.read(|cx| app.read(cx).linked_generation_for_test("env-x"));
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.connect_linked_for_test("env-x", silent_config(), cx)
        });
    });
    let old = generation(cx).expect("env-x is held");
    // The old connection's auth failure waits in a batch while env-x reconnects with a new
    // bearer.
    let stale = conn_client::environments::EnvironmentEvent {
        environment_id: "env-x".to_owned(),
        generation: old,
        event: ClientEvent::Status(conn_client::ConnectionStatus::Failed(
            "401 Unauthorized".to_owned(),
        )),
    };
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.connect_linked_for_test("env-x", silent_config(), cx);
            app.orbit.sessions.record_linked_bearer(
                "env-x",
                "http://127.0.0.1:9",
                "env-x",
                "new-token",
            );
        });
    });
    let new = generation(cx).expect("env-x is held");
    assert_ne!(old, new);

    cx.update(|cx| app.update(cx, |app, cx| app.apply_linked_batch(vec![stale], cx)));
    assert_eq!(generation(cx), Some(new), "the new connection stays");
    assert_eq!(
        cx.read(|cx| app
            .read(cx)
            .orbit
            .sessions
            .bearer_for("env-x")
            .map(str::to_owned)),
        Some("new-token".to_owned()),
        "and keeps its bearer"
    );

    // The new connection's own events apply.
    let connected = conn_client::environments::EnvironmentEvent {
        environment_id: "env-x".to_owned(),
        generation: new,
        event: ClientEvent::Status(conn_client::ConnectionStatus::Connected),
    };
    cx.update(|cx| app.update(cx, |app, cx| app.apply_linked_batch(vec![connected], cx)));
    assert!(cx.read(|cx| app.read(cx).linked_connected_for_test("env-x")));

    // A primary switch drops the whole set while the old pump holds a batch: the new set
    // connects env-x again, and the old 401 arrives after.
    let old_owner = cx.read(|cx| app.read(cx).linked_pump_owner_for_test());
    let old_generation = generation(cx).expect("env-x is held");
    let stale = || conn_client::environments::EnvironmentEvent {
        environment_id: "env-x".to_owned(),
        generation: old_generation,
        event: ClientEvent::Status(conn_client::ConnectionStatus::Failed(
            "401 Unauthorized".to_owned(),
        )),
    };
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.connection_gen = app.connection_gen.wrapping_add(1);
            app.reset_linked_environments();
            app.connect_linked_for_test("env-x", silent_config(), cx);
            app.orbit.sessions.record_linked_bearer(
                "env-x",
                "http://127.0.0.1:9",
                "env-x",
                "switched-token",
            );
        });
    });
    let switched = generation(cx).expect("env-x is held again");
    assert_ne!(
        switched, old_generation,
        "a new set never reuses a generation"
    );
    assert_ne!(
        cx.read(|cx| app.read(cx).linked_pump_owner_for_test()),
        old_owner
    );
    let goes_on = cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.apply_pumped_linked_batch(old_owner, vec![stale()], cx)
        })
    });
    assert!(!goes_on, "the old pump stops without applying its batch");
    // Even straight to the new set, the old connection's generation is not current.
    cx.update(|cx| app.update(cx, |app, cx| app.apply_linked_batch(vec![stale()], cx)));
    assert_eq!(generation(cx), Some(switched), "the new connection stays");
    assert_eq!(
        cx.read(|cx| {
            app.read(cx)
                .orbit
                .sessions
                .bearer_for("env-x")
                .map(str::to_owned)
        }),
        Some("switched-token".to_owned()),
        "and keeps its bearer"
    );
}

/// A server config snapshot that reports `environment_id` for its server.
fn config_event(environment_id: &str) -> ClientEvent {
    let mut snapshot: Value = serde_json::from_str(include_str!(
        "../../../../../../crates/conn-state/tests/fixtures/server-config-snapshot.json"
    ))
    .expect("the server config fixture is JSON");
    snapshot["config"]["environment"]["environmentId"] = json!(environment_id);
    ClientEvent::ServerConfig(Box::new(
        from_json(snapshot).expect("the server config fixture decodes"),
    ))
}

#[gpui_kit::test]
fn a_config_that_names_a_waiting_tasks_parent_syncs_the_open_parent(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let (_window, app) = mount_app(cx);
    // The parent lives on `a`. Its task on `c` already waits for an approval and names the
    // parent's server by the id `a`'s config reports, which has not arrived yet. Meanwhile `b`
    // (a copied state home) reports that id too, so it names `b` until `a` reports it: two
    // environments with one id resolve to the first by id.
    let parent = |cx: &mut TestAppContext| {
        let mut shell = ShellState::default();
        shell.apply(snapshot(
            "p-a",
            vec![thread_json(
                "thread-a",
                "p-a",
                None,
                Run::Running,
                None,
                now_ms(),
            )],
        ));
        let _ = cx;
        shell
    };
    let mut task = thread_json("thread-task", "p-c", None, Run::Running, None, now_ms());
    task["activeRunId"] = json!("run-task");
    task["activityRunStatus"] = json!("running");
    task["delegatedFrom"] = json!({
        "environmentId": "a-config", "threadId": "thread-a", "title": "Parent"
    });
    task["pendingRuntimeRequest"] = json!({
        "id": "req-task", "kind": "command",
        "createdAt": "2026-11-22T15:00:00.000Z", "blocking": true,
    });
    let mut tasks = ShellState::default();
    tasks.apply(snapshot("p-c", vec![task]));
    let a_shell = parent(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.server_url = Some(PRIMARY.to_owned());
            app.set_linked_config_for_test("b", crate::ui_tests::server_config_of("a-config"));
            let mut b_shell = ShellState::default();
            b_shell.apply(snapshot("p-b", Vec::new()));
            app.add_linked_shell_for_test("b", "b", b_shell, cx);
            app.connect_linked_for_test("a", silent_config(), cx);
            app.add_linked_shell_for_test("a", "a", a_shell, cx);
            app.add_linked_shell_for_test("c", "c", tasks, cx);
            app.layout.selected_thread_id = Some("thread-a".to_owned());
            app.sync_chat(cx);
        });
    });
    let holds =
        |cx: &mut TestAppContext| cx.read(|cx| app.read(cx).child_approvals.holds("thread-task"));
    assert!(!holds(cx), "the id the task names is `b`'s for now");

    // Only `a`'s config arrives: it names the id, the merge ties the task to the open parent.
    let generation = cx
        .read(|cx| app.read(cx).linked_generation_for_test("a"))
        .expect("a is held");
    let config = conn_client::environments::EnvironmentEvent {
        environment_id: "a".to_owned(),
        generation,
        event: config_event("a-config"),
    };
    let before = batches(cx, &app);
    cx.update(|cx| app.update(cx, |app, cx| app.apply_linked_batch(vec![config], cx)));
    assert_eq!(batches(cx, &app).chat_syncs, before.chat_syncs + 1);
    assert!(
        holds(cx),
        "the open parent subscribes to its task's approval"
    );
}

/// The title the chat's thread link chips show for `id`.
fn chip_title(cx: &mut TestAppContext, app: &Entity<ConnApp>, id: &str) -> Option<String> {
    cx.read(|cx| {
        let directory = app
            .read(cx)
            .chat_for_test()
            .read(cx)
            .thread_directory_for_test()?;
        let link = crate::chat::thread_links::ThreadLink {
            environment_id: None,
            thread_id: id.to_owned(),
        };
        directory.resolve(&link).map(|resolved| resolved.title)
    })
}

#[gpui_kit::test]
fn streaming_the_open_thread_skips_the_title_scan_until_a_title_changes(cx: &mut TestAppContext) {
    let app = mount_fleet(cx, small_fleet());
    select(cx, &app, "mini-top-0");
    cx.update(|cx| app.update(cx, |app, cx| app.sync_chat(cx)));
    let scans = |cx: &mut TestAppContext| cx.read(|cx| app.read(cx).directory_scans_for_test());
    let before = scans(cx);
    assert_eq!(
        chip_title(cx, &app, "mini-top-0").as_deref(),
        Some("Thread mini-top-0")
    );

    // Activity on the open thread: it moves to the top, its id, owner and title stay.
    let mut active = held_copy(cx, &app, "mini-top-0");
    active["updatedAt"] = json!(iso(now_ms() + 10 * 60_000));
    let synced = batches(cx, &app).chat_syncs;
    linked_batch(cx, &app, "mini", vec![updated(80, active)]);
    assert_eq!(batches(cx, &app).chat_syncs, synced + 1, "the chat syncs");
    assert_eq!(scans(cx), before, "but the titles are not scanned");

    // A rename scans once and the chip reads the new title.
    linked_batch(
        cx,
        &app,
        "mini",
        vec![updated(81, renamed("mini-top-0", "p-mini", "renamed chip"))],
    );
    assert_eq!(scans(cx), before + 1);
    assert_eq!(
        chip_title(cx, &app, "mini-top-0").as_deref(),
        Some("renamed chip")
    );
}

/// One batch on Nick's fleet: how often it merges and how long it takes.
#[gpui_kit::test]
#[ignore = "bench: run with --release --ignored --nocapture"]
fn shell_event_bench(cx: &mut TestAppContext) {
    let app = mount_fleet(cx, fleet());
    cx.update(|cx| app.update(cx, |app, _| app.sidebar.settled_expanded = true));
    let threads = cx.read(|cx| app.read(cx).shell.threads.len());
    println!("merged threads: {threads}");
    const ROUNDS: i64 = 50;
    let start = std::time::Instant::now();
    let listed = cx.read(|cx| {
        let app = app.read(cx);
        let mut listed = 0;
        for _ in 0..ROUNDS {
            listed =
                crate::sidebar::thread_list::sidebar_lists(&app.shell, &[], None, "", &[], None)
                    .listed_settled
                    .len();
        }
        listed
    });
    println!(
        "{:<40} {:>8.3} ms/call  ({listed} settled rows listed)",
        "sidebar_lists",
        start.elapsed().as_secs_f64() * 1000.0 / ROUNDS as f64
    );
    let mut time_batch = |label: &str, linked: Option<&str>| {
        let before = counts(cx, &app);
        let start = std::time::Instant::now();
        for round in 0..ROUNDS {
            cx.update(|cx| {
                app.update(cx, |app, cx| match linked {
                    None => {
                        let thread = renamed("nick-top-0", "p-nick", &format!("round {round}"));
                        app.apply_batch_for_test(
                            vec![ClientEvent::Shell(updated(1000 + round, thread))],
                            cx,
                        );
                    }
                    Some(env) => {
                        let id = format!("{env}-top-0");
                        let thread = renamed(&id, &format!("p-{env}"), &format!("round {round}"));
                        app.apply_linked_shell_batch_for_test(
                            env,
                            vec![updated(1000 + round, thread)],
                            cx,
                        );
                    }
                });
            });
        }
        let per = start.elapsed().as_secs_f64() * 1000.0 / ROUNDS as f64;
        let after = counts(cx, &app);
        println!(
            "{label:<40} {per:>8.3} ms/batch  full merges/batch {:.2}  in-place/batch {:.2}",
            (after.full - before.full) as f64 / ROUNDS as f64,
            (after.in_place - before.in_place) as f64 / ROUNDS as f64,
        );
    };
    time_batch("primary: one thread.updated", None);
    time_batch("linked (1,710 threads): one thread.updated", Some("mini"));
    time_batch("linked (35 threads): one thread.updated", Some("vm"));
}
