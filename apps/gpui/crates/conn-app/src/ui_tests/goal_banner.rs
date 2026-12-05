//! The `/goal` strip above the composer: shell `thread.updated` events with a goal raise it,
//! check updates change it, its actions send `/goal …` to the thread, and a met or cleared goal
//! settles it.

use std::time::Duration;

use conn_client::{ClientEvent, Credential, ServerConfig};
use conn_contract::from_json;
use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, TestAppContext};
use serde_json::{Value, json};

use super::{
    kitchen_sink_shell, kitchen_sink_thread, mount_app, mount_app_with_server, settle_timeline,
};
use crate::app::ConnApp;

const THREAD: &str = "thread-selected";
const OBJECTIVE: &str = "Make every test in the suite pass";

/// The open thread on `provider`, with `goal` as its shell goal, as a `thread.updated` item.
fn shell_update(app: &ConnApp, provider: &str, goal: Value, sequence: i64) -> ClientEvent {
    let thread = app
        .shell()
        .find_thread(THREAD)
        .expect("the kitchen-sink thread");
    let mut thread = conn_contract::to_json(thread);
    thread["providerInstanceId"] = json!(provider);
    thread["goal"] = goal;
    ClientEvent::Shell(
        from_json(json!({
            "kind": "thread.updated",
            "sequence": sequence,
            "location": "active",
            "thread": thread,
        }))
        .expect("a thread.updated item"),
    )
}

/// Claude's goal row (`conn-provider-claude`'s `observe_goal`).
fn claude_goal(checks: u64, last_check: Option<&str>) -> Value {
    let mut goal = json!({"status": "active", "objective": OBJECTIVE, "checks": checks});
    if let Some(check) = last_check {
        goal["lastCheck"] = json!(check);
    }
    goal
}

/// Codex's goal row (`conn-provider-codex`'s `provider_goal`).
fn codex_goal(status: &str) -> Value {
    json!({
        "objective": OBJECTIVE,
        "status": status,
        "tokensUsed": 12_400,
        "tokenBudget": null,
        "timeUsedSeconds": 95,
    })
}

struct Mounted {
    window: AnyWindowHandle,
    app: Entity<ConnApp>,
    sequence: i64,
}

impl Mounted {
    fn push(&mut self, cx: &mut TestAppContext, provider: &str, goal: Value) {
        self.sequence += 1;
        let sequence = self.sequence;
        self.app.update(cx, |app, cx| {
            let event = shell_update(app, provider, goal, sequence);
            app.apply_event_for_test(event, cx);
        });
        settle_timeline(cx, self.window);
    }

    /// [`Self::push`] without the shell stream: edits the app's shell and syncs the chat. The
    /// stream also schedules the app's work-demand timer, which a test that advances the clock
    /// would fire on the client's runtime thread.
    fn set_goal_in_shell(&self, cx: &mut TestAppContext, provider: &str, goal: Value) {
        self.app.update(cx, |app, cx| {
            let mut shell = app.shell().clone();
            let thread = shell
                .threads
                .iter_mut()
                .find(|t| t.id == THREAD)
                .expect("the kitchen-sink thread");
            thread.provider_instance_id = provider.to_owned();
            thread.goal = Some(from_json(goal).expect("a goal row"));
            app.set_shell(shell, cx);
            app.set_thread_for_test(THREAD.to_owned(), kitchen_sink_thread(), cx);
        });
        settle_timeline(cx, self.window);
    }

    fn banner(&self, cx: &mut TestAppContext) -> Option<crate::chat::GoalBanner> {
        self.app.read_with(cx, |app, cx| {
            app.chat_for_test().read(cx).goal_banner_for_test()
        })
    }

    /// Whether the window has an element labelled `label`.
    fn shows(&self, cx: &mut TestAppContext, label: &str) -> bool {
        cx.update_window(self.window, |_, window, cx| {
            window.render_frame(cx);
            window.try_find_by_label(label).is_some()
        })
        .expect("mounted window")
    }

    /// The strip's accessible label, which carries everything it shows.
    fn strip_label(&self, cx: &mut TestAppContext) -> Option<String> {
        self.banner(cx).map(|b| b.a11y_label())
    }
}

fn open(cx: &mut TestAppContext, window: AnyWindowHandle, app: Entity<ConnApp>) -> Mounted {
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.set_thread_for_test(THREAD.to_owned(), kitchen_sink_thread(), cx);
        });
    });
    settle_timeline(cx, window);
    Mounted {
        window,
        app,
        sequence: 100,
    }
}

fn mount(cx: &mut TestAppContext) -> Mounted {
    let (window, app) = mount_app(cx);
    open(cx, window, app)
}

#[gpui_kit::test]
fn a_claude_goal_shows_its_objective_status_and_checks(cx: &mut TestAppContext) {
    let mut mounted = mount(cx);
    assert_eq!(mounted.banner(cx), None, "no goal, no strip");
    assert!(!mounted.shows(cx, "Clear goal"));

    mounted.push(cx, "claudeAgent", claude_goal(0, None));
    let banner = mounted.banner(cx).expect("a goal strip");
    assert_eq!(banner.objective, OBJECTIVE);
    assert_eq!(banner.status.label(), "Active");
    assert_eq!(banner.checks_label(), None, "not evaluated yet");
    assert!(mounted.shows(cx, &banner.a11y_label()));
    assert!(mounted.shows(cx, "Clear goal"));
    assert!(
        !mounted.shows(cx, "Pause goal") && !mounted.shows(cx, "Resume goal"),
        "Claude goals never pause"
    );

    // A failed check: the stop hook's feedback counts a check and says why.
    mounted.push(
        cx,
        "claudeAgent",
        claude_goal(1, Some("Two tests still fail in conn-state")),
    );
    let label = mounted.strip_label(cx).expect("a goal strip");
    assert!(label.contains("1 check"), "{label}");
    assert!(
        label.contains("Last check: Two tests still fail in conn-state"),
        "{label}"
    );
    mounted.push(
        cx,
        "claudeAgent",
        claude_goal(3, Some("One test still fails")),
    );
    let banner = mounted.banner(cx).expect("a goal strip");
    assert_eq!(banner.checks_label().as_deref(), Some("3 checks"));
    assert_eq!(banner.last_check.as_deref(), Some("One test still fails"));
    assert!(mounted.shows(cx, &banner.a11y_label()));
    assert!(!mounted.shows(cx, "Pause goal"));
}

#[gpui_kit::test]
fn a_codex_goal_shows_usage_and_pauses_or_resumes(cx: &mut TestAppContext) {
    let mut mounted = mount(cx);
    mounted.push(cx, "codex", codex_goal("active"));
    let banner = mounted.banner(cx).expect("a goal strip");
    assert_eq!(banner.status.label(), "Active");
    assert_eq!(banner.usage.as_deref(), Some("12.4k tokens · 1m 35s"));
    assert!(mounted.shows(cx, "Pause goal"));
    assert!(mounted.shows(cx, "Clear goal"));

    mounted.push(cx, "codex", codex_goal("paused"));
    assert_eq!(mounted.banner(cx).map(|b| b.status.label()), Some("Paused"));
    assert!(mounted.shows(cx, "Resume goal"));
    assert!(!mounted.shows(cx, "Pause goal"));

    mounted.push(cx, "codex", codex_goal("budget_limited"));
    assert_eq!(
        mounted.banner(cx).map(|b| b.status.label()),
        Some("Budget limit")
    );
}

#[gpui_kit::test]
fn a_met_goal_settles_and_a_dismissal_hides_it(cx: &mut TestAppContext) {
    let mut mounted = mount(cx);
    mounted.push(cx, "claudeAgent", claude_goal(2, Some("Lint fails")));
    let mut met = claude_goal(2, Some("Lint fails"));
    met["status"] = json!("complete");
    mounted.push(cx, "claudeAgent", met.clone());
    let banner = mounted.banner(cx).expect("a settled strip");
    assert_eq!(banner.status.label(), "Met");
    assert!(
        !mounted.shows(cx, "Clear goal"),
        "a met goal is not active: no Clear"
    );
    assert!(mounted.shows(cx, "Dismiss goal"));

    cx.update_window(mounted.window, |_, window, cx| {
        window.render_frame(cx);
        window.click("chat-goal-banner-dismiss", cx);
    })
    .expect("mounted window");
    settle_timeline(cx, mounted.window);
    assert_eq!(mounted.banner(cx), None);
    // The same met goal on the next shell update stays dismissed.
    mounted.push(cx, "claudeAgent", met);
    assert_eq!(mounted.banner(cx), None);
}

#[gpui_kit::test]
fn a_cleared_goal_shows_cleared_then_goes_away(cx: &mut TestAppContext) {
    let mounted = mount(cx);
    mounted.set_goal_in_shell(cx, "codex", codex_goal("active"));
    mounted.set_goal_in_shell(cx, "codex", Value::Null);
    let banner = mounted.banner(cx).expect("a cleared marker");
    assert_eq!(banner.status.label(), "Cleared");
    assert!(!mounted.shows(cx, "Clear goal"));
    assert!(!mounted.shows(cx, "Pause goal"));

    cx.executor()
        .advance_clock(crate::chat::GOAL_CLEARED_MARKER_FOR + Duration::from_millis(100));
    settle_timeline(cx, mounted.window);
    assert_eq!(mounted.banner(cx), None, "the marker expires");
    assert!(!mounted.shows(cx, "Dismiss goal"));
}

#[gpui_kit::test]
fn other_providers_show_no_goal_strip(cx: &mut TestAppContext) {
    let mut mounted = mount(cx);
    mounted.push(cx, "grok", claude_goal(1, None));
    assert_eq!(mounted.banner(cx), None);
}

/// A loopback server that records dispatches, with the open thread's goal pushed on `provider`.
fn mount_with_server(
    cx: &mut TestAppContext,
    provider: &str,
    goal: Value,
) -> (Mounted, std::sync::mpsc::Receiver<Value>) {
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
    super::wait_for_tag(&tags, "subscribeServerConfig");
    let mut mounted = open(cx, window, app);
    mounted.push(cx, provider, goal);
    (mounted, dispatched)
}

/// Clicks `id` and returns the `message.dispatch` the server then hears.
fn click_and_dispatch(
    cx: &mut TestAppContext,
    mounted: &Mounted,
    dispatched: &std::sync::mpsc::Receiver<Value>,
    id: &'static str,
) -> Value {
    cx.update_window(mounted.window, |_, window, cx| {
        window.render_frame(cx);
        window.click(id, cx);
    })
    .expect("mounted window");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        cx.run_until_parked();
        match dispatched.recv_timeout(Duration::from_millis(50)) {
            Ok(command) if command["type"] == "message.dispatch" => return command,
            Ok(_) | Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(err) => panic!("the server stopped hearing commands: {err}"),
        }
        assert!(
            std::time::Instant::now() < deadline,
            "{id} sent no message to the thread"
        );
    }
}

#[gpui_kit::test]
async fn clear_sends_goal_clear_to_the_goals_thread(cx: &mut TestAppContext) {
    let (mounted, dispatched) =
        mount_with_server(cx, "claudeAgent", claude_goal(1, Some("Tests fail")));
    assert!(!mounted.shows(cx, "Pause goal"));
    let command = click_and_dispatch(cx, &mounted, &dispatched, "chat-goal-banner-clear");
    assert_eq!(command["threadId"], THREAD);
    assert_eq!(command["text"], "/goal clear");
    assert_eq!(command["attachments"], json!([]));
    let draft = mounted.app.read_with(cx, |app, cx| {
        app.chat_for_test()
            .read(cx)
            .composer_for_test()
            .read(cx)
            .draft_text_for_test(cx)
    });
    assert_eq!(draft, "", "the button leaves the composer draft alone");
}

#[gpui_kit::test]
async fn pause_and_resume_send_their_goal_commands_on_codex(cx: &mut TestAppContext) {
    let (mut mounted, dispatched) = mount_with_server(cx, "codex", codex_goal("active"));
    let command = click_and_dispatch(cx, &mounted, &dispatched, "chat-goal-banner-pause");
    assert_eq!(command["threadId"], THREAD);
    assert_eq!(command["text"], "/goal pause");

    mounted.push(cx, "codex", codex_goal("paused"));
    let command = click_and_dispatch(cx, &mounted, &dispatched, "chat-goal-banner-resume");
    assert_eq!(command["text"], "/goal resume");

    mounted.push(cx, "codex", codex_goal("active"));
    let command = click_and_dispatch(cx, &mounted, &dispatched, "chat-goal-banner-clear");
    assert_eq!(command["text"], "/goal clear");
}
