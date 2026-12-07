//! The `/goal` tray under the composer card: shell `thread.updated` events with a goal raise it,
//! check updates change it, its icon actions send `/goal …` to the thread, the objective edits in
//! place, and a met or cleared goal settles it to a lone ×.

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

    /// Whether the tray's last render asked its glyph to turn.
    fn glyph_turning(&self, cx: &mut TestAppContext) -> bool {
        cx.update_window(self.window, |_, window, cx| window.render_frame(cx))
            .expect("mounted window");
        self.app.read_with(cx, |app, cx| {
            app.chat_for_test().read(cx).goal_glyph_turning_for_test()
        })
    }

    /// The tray's accessible label in `window` as drawn.
    fn strip_label_now(&self, window: &gpui_kit::Window) -> String {
        window
            .elements()
            .iter()
            .filter_map(|e| e.label().map(|l| l.to_string()))
            .find(|l| l.starts_with("Goal active. "))
            .expect("an active goal tray")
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

    // A failed check counts a check; its reason is not shown, even to assistive tech.
    mounted.push(
        cx,
        "claudeAgent",
        claude_goal(1, Some("Two tests still fail in conn-state")),
    );
    let label = mounted.strip_label(cx).expect("a goal strip");
    assert!(label.contains("1 check"), "{label}");
    assert!(!label.contains("Two tests still fail"), "{label}");
    mounted.push(
        cx,
        "claudeAgent",
        claude_goal(3, Some("One test still fails")),
    );
    let banner = mounted.banner(cx).expect("a goal strip");
    assert_eq!(banner.checks_label().as_deref(), Some("3 checks"));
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
    assert!(mounted.shows(cx, "Edit goal"));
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
    for action in [
        "Clear goal",
        "Edit goal",
        "Pause goal",
        "Resume goal",
        "Save goal",
    ] {
        assert!(
            !mounted.shows(cx, action),
            "a met goal keeps only ×: {action}"
        );
    }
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
    for action in ["Clear goal", "Edit goal", "Pause goal", "Resume goal"] {
        assert!(
            !mounted.shows(cx, action),
            "a cleared goal keeps only ×: {action}"
        );
    }
    assert!(mounted.shows(cx, "Dismiss goal"));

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
async fn the_bin_sends_goal_clear_to_the_goals_thread(cx: &mut TestAppContext) {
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

/// [`shell_update`] with the thread's shell status set to `thread_status`.
fn shell_with_status(
    app: &ConnApp,
    provider: &str,
    goal: Value,
    thread_status: &str,
    sequence: i64,
) -> ClientEvent {
    let thread = app
        .shell()
        .find_thread(THREAD)
        .expect("the kitchen-sink thread");
    let mut thread = conn_contract::to_json(thread);
    thread["providerInstanceId"] = json!(provider);
    thread["goal"] = goal;
    thread["status"] = json!(thread_status);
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

impl Mounted {
    /// [`Self::push`] with the thread's shell status, so a run can be checking the goal.
    fn push_on(&mut self, cx: &mut TestAppContext, provider: &str, goal: Value, status: &str) {
        self.sequence += 1;
        let sequence = self.sequence;
        self.app.update(cx, |app, cx| {
            let event = shell_with_status(app, provider, goal, status, sequence);
            app.apply_event_for_test(event, cx);
        });
        settle_timeline(cx, self.window);
    }
}

/// Every status shows its chip in the tray's one line, and only Checking asks the glyph to turn.
#[gpui_kit::test]
fn each_status_shows_its_chip_and_only_checking_turns(cx: &mut TestAppContext) {
    let mut mounted = mount(cx);
    let cases = [
        (
            "claudeAgent",
            claude_goal(1, None),
            "completed",
            "Active",
            false,
        ),
        (
            "claudeAgent",
            claude_goal(1, None),
            "running",
            "Checking",
            true,
        ),
        (
            "claudeAgent",
            claude_goal(1, None),
            "failed",
            "Error",
            false,
        ),
        ("codex", codex_goal("paused"), "completed", "Paused", false),
        (
            "codex",
            codex_goal("blocked"),
            "completed",
            "Blocked",
            false,
        ),
        (
            "codex",
            codex_goal("usage_limited"),
            "completed",
            "Usage limit",
            false,
        ),
        (
            "codex",
            codex_goal("budget_limited"),
            "completed",
            "Budget limit",
            false,
        ),
        ("codex", codex_goal("complete"), "completed", "Met", false),
    ];
    for (provider, goal, thread_status, chip, turns) in cases {
        mounted.push_on(cx, provider, goal, thread_status);
        let banner = mounted.banner(cx).expect("a goal tray");
        assert_eq!(banner.status.label(), chip, "{provider} on {thread_status}");
        assert!(
            mounted.shows(cx, &banner.a11y_label()),
            "the tray says {chip}"
        );
        assert_eq!(
            mounted.glyph_turning(cx),
            turns,
            "{chip}: the glyph turns only while checking"
        );
    }
}

/// Pause and Resume are Codex's alone: a Claude goal never shows them, in any state.
#[gpui_kit::test]
fn pause_and_resume_show_only_on_codex(cx: &mut TestAppContext) {
    let mut mounted = mount(cx);
    for status in ["completed", "running"] {
        mounted.push_on(cx, "claudeAgent", claude_goal(1, None), status);
        assert!(!mounted.shows(cx, "Pause goal") && !mounted.shows(cx, "Resume goal"));
        mounted.push_on(cx, "codex", codex_goal("active"), status);
        assert!(mounted.shows(cx, "Pause goal"), "Codex on {status}");
    }
}

/// Clicks `id` in the mounted window.
fn click(cx: &mut TestAppContext, mounted: &Mounted, id: &'static str) {
    cx.update_window(mounted.window, |_, window, cx| {
        window.render_frame(cx);
        window.click(id, cx);
    })
    .expect("mounted window");
    settle_timeline(cx, mounted.window);
}

/// Types `text` into the focused field (the objective, all selected) and presses `key`.
fn type_and_press(cx: &mut TestAppContext, mounted: &Mounted, text: &str, key: &str) {
    cx.update_window(mounted.window, |_, window, cx| {
        window.input(text, cx);
        window.render_frame(cx);
        window.press(key, cx);
    })
    .expect("mounted window");
    settle_timeline(cx, mounted.window);
}

/// Waits for the server's next `message.dispatch`.
fn next_dispatch(cx: &mut TestAppContext, dispatched: &std::sync::mpsc::Receiver<Value>) -> Value {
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
            "nothing was sent to the thread"
        );
    }
}

/// No `message.dispatch` reaches the server for a while.
fn assert_no_dispatch(cx: &mut TestAppContext, dispatched: &std::sync::mpsc::Receiver<Value>) {
    let deadline = std::time::Instant::now() + Duration::from_millis(500);
    while std::time::Instant::now() < deadline {
        cx.run_until_parked();
        if let Ok(command) = dispatched.recv_timeout(Duration::from_millis(50)) {
            assert_ne!(
                command["type"], "message.dispatch",
                "nothing is sent: {command}"
            );
        }
    }
}

/// Edit turns the objective into a field; Enter sends `/goal <text>` to the goal's thread, which
/// replaces the goal, and the field closes.
#[gpui_kit::test]
async fn edit_then_enter_sends_the_new_goal_to_its_thread(cx: &mut TestAppContext) {
    let (mounted, dispatched) =
        mount_with_server(cx, "claudeAgent", claude_goal(1, Some("Tests fail")));
    click(cx, &mounted, "chat-goal-banner-edit");
    assert!(mounted.shows(cx, "Save goal") && mounted.shows(cx, "Cancel editing goal"));
    assert!(!mounted.shows(cx, "Edit goal") && !mounted.shows(cx, "Clear goal"));

    type_and_press(cx, &mounted, "Ship the goal tray", "enter");
    let command = next_dispatch(cx, &dispatched);
    assert_eq!(command["threadId"], THREAD);
    assert_eq!(command["text"], "/goal Ship the goal tray");
    assert!(!mounted.shows(cx, "Save goal"), "saving closes the field");
    assert!(mounted.shows(cx, "Edit goal"));
    let draft = mounted.app.read_with(cx, |app, cx| {
        app.chat_for_test()
            .read(cx)
            .composer_for_test()
            .read(cx)
            .draft_text_for_test(cx)
    });
    assert_eq!(draft, "", "the edit leaves the composer draft alone");
}

/// ✓ saves like Enter.
#[gpui_kit::test]
async fn the_save_button_sends_the_new_goal(cx: &mut TestAppContext) {
    let (mounted, dispatched) = mount_with_server(cx, "codex", codex_goal("active"));
    click(cx, &mounted, "chat-goal-banner-edit");
    cx.update_window(mounted.window, |_, window, cx| {
        window.input("Port search", cx)
    })
    .expect("mounted window");
    let command = click_and_dispatch(cx, &mounted, &dispatched, "chat-goal-banner-save");
    assert_eq!(command["threadId"], THREAD);
    assert_eq!(command["text"], "/goal Port search");
}

/// Esc, or ×, leaves the edit and sends nothing; the objective stays as it was.
#[gpui_kit::test]
async fn escape_or_cancel_ends_the_edit_and_sends_nothing(cx: &mut TestAppContext) {
    let (mounted, dispatched) =
        mount_with_server(cx, "claudeAgent", claude_goal(1, Some("Tests fail")));
    click(cx, &mounted, "chat-goal-banner-edit");
    type_and_press(cx, &mounted, "Something else", "escape");
    assert!(!mounted.shows(cx, "Save goal"), "Esc closes the field");
    assert!(mounted.shows(cx, "Edit goal"));

    click(cx, &mounted, "chat-goal-banner-edit");
    cx.update_window(mounted.window, |_, window, cx| window.input("Another", cx))
        .expect("mounted window");
    click(cx, &mounted, "chat-goal-banner-cancel");
    assert!(!mounted.shows(cx, "Save goal"), "× closes the field");
    assert_no_dispatch(cx, &dispatched);
    assert_eq!(
        mounted.banner(cx).map(|b| b.objective),
        Some(OBJECTIVE.to_owned())
    );
}

/// The composer's draft.
fn draft(cx: &mut TestAppContext, mounted: &Mounted) -> String {
    mounted.app.read_with(cx, |app, cx| {
        app.chat_for_test()
            .read(cx)
            .composer_for_test()
            .read(cx)
            .draft_text_for_test(cx)
    })
}

/// Presses `key` in the window.
fn press(cx: &mut TestAppContext, mounted: &Mounted, key: &str) {
    cx.update_window(mounted.window, |_, window, cx| {
        window.render_frame(cx);
        window.press(key, cx);
    })
    .expect("mounted window");
    settle_timeline(cx, mounted.window);
}

/// Focuses the composer's prompt, as a click into it would.
fn focus_composer(cx: &mut TestAppContext, mounted: &Mounted) {
    cx.update_window(mounted.window, |_, window, cx| {
        let chat = mounted.app.read(cx).chat_for_test();
        let composer = chat.read(cx).composer_for_test();
        composer.update(cx, |composer, cx| composer.focus_input(window, cx));
    })
    .expect("mounted window");
    settle_timeline(cx, mounted.window);
}

/// ↑ in the goal's field stays in the field: the empty composer recalls no prompt. In the
/// composer itself, ↑ does recall the last prompt, so the thread has history to recall.
#[gpui_kit::test]
async fn up_in_the_goal_field_leaves_the_composer_history_alone(cx: &mut TestAppContext) {
    let (mounted, _dispatched) = mount_with_server(cx, "claudeAgent", claude_goal(1, None));
    focus_composer(cx, &mounted);
    press(cx, &mounted, "up");
    let recalled = draft(cx, &mounted);
    assert!(!recalled.is_empty(), "the composer recalls a prompt on ↑");
    press(cx, &mounted, "down");
    assert_eq!(draft(cx, &mounted), "", "and ↓ returns to the empty prompt");

    click(cx, &mounted, "chat-goal-banner-edit");
    press(cx, &mounted, "up");
    assert_eq!(
        draft(cx, &mounted),
        "",
        "↑ in the goal field recalls nothing"
    );
    assert!(
        mounted.shows(cx, "Save goal"),
        "the goal field is still open"
    );
    press(cx, &mounted, "down");
    assert_eq!(draft(cx, &mounted), "");
}

/// Enter in the goal's field saves the goal and nothing else: the composer's draft stays and
/// is not sent. The keyboard then goes back to the composer.
#[gpui_kit::test]
async fn enter_in_the_goal_field_saves_the_goal_and_never_sends_the_composer(
    cx: &mut TestAppContext,
) {
    let (mounted, dispatched) = mount_with_server(cx, "claudeAgent", claude_goal(1, None));
    cx.update_window(mounted.window, |_, window, cx| {
        let chat = mounted.app.read(cx).chat_for_test();
        let composer = chat.read(cx).composer_for_test();
        composer.update(cx, |composer, cx| {
            composer.set_text_for_test("a draft that stays", window, cx);
        });
    })
    .expect("mounted window");
    settle_timeline(cx, mounted.window);

    click(cx, &mounted, "chat-goal-banner-edit");
    type_and_press(cx, &mounted, "Ship the tray", "enter");
    let command = next_dispatch(cx, &dispatched);
    assert_eq!(command["text"], "/goal Ship the tray");
    assert_no_dispatch(cx, &dispatched);
    assert_eq!(draft(cx, &mounted), "a draft that stays");

    // Focus is back in the composer: typing lands in its draft (at the caret, which the test's
    // restore left at the start).
    cx.update_window(mounted.window, |_, window, cx| window.input("!", cx))
        .expect("mounted window");
    settle_timeline(cx, mounted.window);
    assert_eq!(draft(cx, &mounted), "!a draft that stays");
}

/// Esc and × also hand the keyboard back to the composer.
#[gpui_kit::test]
async fn cancelling_the_edit_returns_focus_to_the_composer(cx: &mut TestAppContext) {
    let (mounted, _dispatched) = mount_with_server(cx, "claudeAgent", claude_goal(1, None));
    click(cx, &mounted, "chat-goal-banner-edit");
    press(cx, &mounted, "escape");
    cx.update_window(mounted.window, |_, window, cx| window.input("a", cx))
        .expect("mounted window");
    settle_timeline(cx, mounted.window);
    assert_eq!(
        draft(cx, &mounted),
        "a",
        "Esc: the composer has the keyboard"
    );

    click(cx, &mounted, "chat-goal-banner-edit");
    click(cx, &mounted, "chat-goal-banner-cancel");
    cx.update_window(mounted.window, |_, window, cx| window.input("b", cx))
        .expect("mounted window");
    settle_timeline(cx, mounted.window);
    assert_eq!(
        draft(cx, &mounted),
        "ab",
        "×: the composer has the keyboard"
    );
}

/// A tiny PNG on the clipboard.
fn clipboard_png() -> gpui_kit::ClipboardItem {
    let mut bytes = Vec::new();
    image::RgbaImage::from_pixel(2, 2, image::Rgba([255, 0, 0, 255]))
        .write_to(
            &mut std::io::Cursor::new(&mut bytes),
            image::ImageFormat::Png,
        )
        .expect("a PNG");
    gpui_kit::ClipboardItem::new_image(&gpui_kit::Image::from_bytes(
        gpui_kit::ImageFormat::Png,
        bytes,
    ))
}

/// The composer's attachments.
fn attachments(cx: &mut TestAppContext, mounted: &Mounted) -> usize {
    mounted.app.read_with(cx, |app, cx| {
        app.chat_for_test()
            .read(cx)
            .composer_for_test()
            .read(cx)
            .attachment_states_for_test()
            .len()
    })
}

/// An image pasted in the goal's field is not attached to the composer; pasted in the composer,
/// it is.
#[gpui_kit::test]
async fn paste_in_the_goal_field_attaches_nothing_to_the_composer(cx: &mut TestAppContext) {
    let (mounted, _dispatched) = mount_with_server(cx, "claudeAgent", claude_goal(1, None));
    click(cx, &mounted, "chat-goal-banner-edit");
    cx.update(|cx| cx.write_to_clipboard(clipboard_png()));
    press(cx, &mounted, "cmd-v");
    assert_eq!(
        attachments(cx, &mounted),
        0,
        "nothing attached from the goal field"
    );
    assert!(mounted.shows(cx, "Save goal"), "still editing");

    press(cx, &mounted, "escape");
    cx.update(|cx| cx.write_to_clipboard(clipboard_png()));
    press(cx, &mounted, "cmd-v");
    assert_eq!(
        attachments(cx, &mounted),
        1,
        "the composer takes a pasted image"
    );
}

/// Opening another thread ends an edit: its goal field does not follow.
#[gpui_kit::test]
fn opening_another_thread_ends_the_goal_edit(cx: &mut TestAppContext) {
    let mut mounted = mount(cx);
    mounted.push(cx, "claudeAgent", claude_goal(1, None));
    click(cx, &mounted, "chat-goal-banner-edit");
    assert!(mounted.shows(cx, "Save goal"));
    mounted.app.update(cx, |app, cx| {
        app.select_thread("thread-failed".to_owned(), cx);
    });
    settle_timeline(cx, mounted.window);
    assert!(!mounted.shows(cx, "Save goal"), "the edit ended");
}

/// A click on the tray's background, glyph, title or objective leaves the composer's focus
/// alone: only the buttons and the edit field take the keyboard.
#[gpui_kit::test]
fn clicking_the_tray_outside_its_controls_keeps_the_composer_focused(cx: &mut TestAppContext) {
    use gpui_kit::test::TestEventExt as _;
    let mut mounted = mount(cx);
    mounted.push(cx, "claudeAgent", claude_goal(1, None));
    let tray = cx
        .update_window(mounted.window, |_, window, cx| {
            window.render_frame(cx);
            let label = mounted.strip_label_now(window);
            window.find_by_label(&label).bounds()
        })
        .expect("mounted window");
    let row_y = tray.bottom() - gpui_kit::px(18.0);
    let spots = [
        ("the glyph", tray.left() + gpui_kit::px(20.0)),
        ("the title", tray.left() + gpui_kit::px(45.0)),
        ("the objective", tray.left() + gpui_kit::px(200.0)),
        ("the background", tray.right() - gpui_kit::px(90.0)),
    ];
    let mut typed = String::new();
    for (name, x) in spots {
        focus_composer(cx, &mounted);
        let at = gpui_kit::point(x, row_y);
        cx.update_window(mounted.window, |_, window, cx| {
            window.pointer_move(at, None, cx);
            window.pointer_down(at, gpui_kit::MouseButton::Left, cx);
            window.pointer_up(at, gpui_kit::MouseButton::Left, cx);
        })
        .expect("mounted window");
        settle_timeline(cx, mounted.window);
        cx.update_window(mounted.window, |_, window, cx| window.input("x", cx))
            .expect("mounted window");
        settle_timeline(cx, mounted.window);
        typed.push('x');
        assert_eq!(
            draft(cx, &mounted),
            typed,
            "a click on {name} kept the focus"
        );
    }
}
