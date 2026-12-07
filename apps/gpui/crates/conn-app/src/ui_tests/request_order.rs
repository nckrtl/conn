//! The request stack of the open thread puts an approval before a question, whatever came first.
//! Within a kind the oldest request stays on top, so a new approval never replaces the approval
//! card about to be clicked. Answering the approval shows the next request, and no waiting
//! request is ever dropped. While the user types an answer to the question on top, an approval
//! that arrives waits behind it, so the answer and the card stay put.

use conn_state::{PendingRequest, ThreadState, TimelineEntry};
use gpui_kit::test::TestWindowExt as _;
use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, TestAppContext};

use super::{kitchen_sink_shell, kitchen_sink_thread, mount_app, press};
use crate::app::ConnApp;

const THREAD: &str = "thread-selected";
const APPROVAL_ENTRY: &str = "approval-1";
const APPROVAL_REQUEST: &str = "req-approval-1";
const LATER_ENTRY: &str = "approval-2";
const LATER_REQUEST: &str = "req-approval-2";
/// The kitchen sink's pending question, and its one sub-question.
const QUESTION_ENTRY: &str = "input-1";
const SUB_QUESTION: &str = "q1";
const CHILD_THREAD: &str = "thread-child";
const CHILD_REQUEST: &str = "req-child-1";

/// The kitchen sink thread with its pending question only.
fn with_question() -> ThreadState {
    let mut thread = kitchen_sink_thread();
    thread
        .entries
        .retain(|entry| !matches!(entry, TimelineEntry::SecretRequest { .. }));
    thread
}

/// The kitchen sink thread with its pending question removed.
fn without_question() -> ThreadState {
    let mut thread = with_question();
    thread
        .entries
        .retain(|entry| !matches!(entry, TimelineEntry::UserInputRequest { .. }));
    thread
}

/// Adds a pending approval at the end of the timeline, so it is the newest entry.
fn add_approval(thread: &mut ThreadState) {
    add_approval_with(thread, APPROVAL_ENTRY, APPROVAL_REQUEST);
}

fn add_approval_with(thread: &mut ThreadState, entry: &str, request: &str) {
    thread.entries.push(TimelineEntry::Approval {
        id: entry.to_owned(),
        title: format!("cargo test -p conn-app # {entry}"),
        detail: Some("command".to_owned()),
    });
    thread
        .approval_requests
        .insert(entry.to_owned(), request.to_owned());
    thread.pending_requests.insert(
        request.to_owned(),
        PendingRequest {
            answerable: true,
            supports_feedback: false,
        },
    );
}

/// The server resolved the approval: its entry stays, but nothing waits for it.
fn resolve_approval(thread: &mut ThreadState) {
    thread.pending_requests.remove(APPROVAL_REQUEST);
}

fn mount(cx: &mut TestAppContext) -> (AnyWindowHandle, Entity<ConnApp>) {
    let (window, app) = mount_app(cx);
    cx.update(|cx| app.update(cx, |app, cx| app.set_shell(kitchen_sink_shell(), cx)));
    (window, app)
}

/// Shows `thread` as the server's next update of the open thread: a new revision, as every
/// change of its requests brings.
fn show(cx: &mut TestAppContext, app: &Entity<ConnApp>, mut thread: ThreadState) {
    static REVISION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    thread.revision = REVISION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_thread_for_test(THREAD.to_owned(), thread, cx);
        });
    });
    cx.run_until_parked();
}

/// The stack, top first, and which panel the window shows on top.
fn stack(cx: &mut TestAppContext, window: AnyWindowHandle, app: &Entity<ConnApp>) -> Vec<String> {
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    let order = cx.read(|cx| chat.read(cx).request_stack_order_for_test());
    let _ = cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        let approval_shown =
            [APPROVAL_REQUEST, LATER_REQUEST, CHILD_REQUEST]
                .iter()
                .any(|request| {
                    window
                        .try_find(format!("approval-accept-{request}"))
                        .is_some()
                });
        let question_shown = window
            .try_find(format!("question-banner-{QUESTION_ENTRY}"))
            .is_some();
        match order.first().map(String::as_str) {
            Some(top) if top.starts_with("approval:") || top.starts_with("child:") => {
                assert!(approval_shown && !question_shown, "{order:?}");
            }
            Some(top) if top.starts_with("question:") => {
                assert!(question_shown && !approval_shown, "{order:?}");
            }
            _ => assert!(!approval_shown && !question_shown, "{order:?}"),
        }
    });
    order
}

fn approval_then_question() -> Vec<String> {
    vec![
        format!("approval:{APPROVAL_ENTRY}"),
        format!("question:{QUESTION_ENTRY}"),
    ]
}

fn composer_text(cx: &mut TestAppContext, app: &Entity<ConnApp>) -> String {
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    let composer = cx.read(|cx| chat.read(cx).composer_for_test());
    cx.read(|cx| composer.read(cx).draft_text_for_test(cx))
}

fn add_child_approval(cx: &mut TestAppContext, app: &Entity<ConnApp>) {
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    cx.update(|cx| {
        chat.update(cx, |chat, cx| {
            chat.set_child_approvals_for_test(CHILD_THREAD, &[CHILD_REQUEST], cx);
        });
    });
    cx.run_until_parked();
}

/// Nobody is answering the question: an approval of the thread, and then one of a child, take
/// the top from it.
#[gpui_kit::test]
fn an_approval_after_a_question_shows_on_top(cx: &mut TestAppContext) {
    let (window, app) = mount(cx);
    show(cx, &app, with_question());
    assert_eq!(
        stack(cx, window, &app),
        [format!("question:{QUESTION_ENTRY}")]
    );
    assert_eq!(composer_text(cx, &app), "", "no answer is typed");

    let mut thread = with_question();
    add_approval(&mut thread);
    show(cx, &app, thread);
    assert_eq!(stack(cx, window, &app), approval_then_question());

    add_child_approval(cx, &app);
    assert_eq!(
        stack(cx, window, &app),
        [
            format!("approval:{APPROVAL_ENTRY}"),
            format!("child:{CHILD_REQUEST}"),
            format!("question:{QUESTION_ENTRY}"),
        ]
    );
}

/// While the user types an answer, approvals of the thread and of a child that arrive wait
/// behind the question: its card and the answer stay put, and keystrokes and Enter go to the
/// answer. Once it is sent, the approval is on top.
#[gpui_kit::test]
fn an_approval_waits_behind_a_question_being_answered(cx: &mut TestAppContext) {
    let (window, app) = mount(cx);
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    show(cx, &app, with_question());
    let _ = cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        chat.update(cx, |chat, cx| chat.focus_composer(window, cx));
        window.render_frame(cx);
        window.input("headless", cx);
        window.render_frame(cx);
    });
    assert_eq!(composer_text(cx, &app), "headless");

    let mut thread = with_question();
    add_approval(&mut thread);
    show(cx, &app, thread);
    let answering = || {
        vec![
            format!("question:{QUESTION_ENTRY}"),
            format!("approval:{APPROVAL_ENTRY}"),
        ]
    };
    assert_eq!(stack(cx, window, &app), answering());
    assert_eq!(composer_text(cx, &app), "headless");

    add_child_approval(cx, &app);
    let mut with_child = answering();
    with_child.push(format!("child:{CHILD_REQUEST}"));
    assert_eq!(stack(cx, window, &app), with_child);
    assert_eq!(composer_text(cx, &app), "headless");

    // More keystrokes go to the answer, and Enter sends it as the question's answer.
    let _ = cx.update_window(window, |_, window, cx| {
        window.input(" please", cx);
        window.render_frame(cx);
    });
    assert_eq!(composer_text(cx, &app), "headless please");
    assert_eq!(stack(cx, window, &app), with_child);
    press(cx, window, "enter");
    cx.run_until_parked();
    let answer = cx.read(|cx| {
        chat.read(cx)
            .question_answer_for_test(QUESTION_ENTRY, SUB_QUESTION)
    });
    assert!(
        answer
            .as_deref()
            .is_some_and(|answer| answer.contains("headless please")),
        "Enter answers the question: {answer:?}"
    );
    assert_eq!(composer_text(cx, &app), "");
    assert!(
        cx.read(|cx| chat.read(cx).pending_sends_for_test())
            .is_empty(),
        "Enter sent no message"
    );

    // The answer is sent: approvals are on top again, and nothing was dropped.
    assert_eq!(
        stack(cx, window, &app),
        [
            format!("approval:{APPROVAL_ENTRY}"),
            format!("child:{CHILD_REQUEST}"),
            format!("question:{QUESTION_ENTRY}"),
        ]
    );
}

#[gpui_kit::test]
fn an_approval_before_a_question_stays_on_top(cx: &mut TestAppContext) {
    let (window, app) = mount(cx);
    let mut thread = without_question();
    add_approval(&mut thread);
    show(cx, &app, thread);
    assert_eq!(
        stack(cx, window, &app),
        [format!("approval:{APPROVAL_ENTRY}")]
    );

    // The question arrives later and waits behind the approval.
    let mut thread = with_question();
    add_approval(&mut thread);
    show(cx, &app, thread);
    assert_eq!(stack(cx, window, &app), approval_then_question());
}

#[gpui_kit::test]
fn answering_the_approval_shows_the_question_and_drops_nothing(cx: &mut TestAppContext) {
    let (window, app) = mount(cx);
    show(cx, &app, with_question());
    let mut thread = with_question();
    add_approval(&mut thread);
    show(cx, &app, thread.clone());
    // Both wait: the approval on top, the question behind it as one back layer.
    assert_eq!(stack(cx, window, &app), approval_then_question());
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    assert_eq!(cx.read(|cx| chat.read(cx).request_stack_for_test()), (2, 1));

    resolve_approval(&mut thread);
    show(cx, &app, thread.clone());
    assert_eq!(
        stack(cx, window, &app),
        [format!("question:{QUESTION_ENTRY}")]
    );
    assert_eq!(cx.read(|cx| chat.read(cx).request_stack_for_test()), (1, 0));

    // Answering the question empties the stack.
    for entry in &mut thread.entries {
        if let TimelineEntry::UserInputRequest { pending, .. } = entry {
            *pending = false;
        }
    }
    show(cx, &app, thread);
    assert!(stack(cx, window, &app).is_empty());
}

#[gpui_kit::test]
fn a_new_approval_never_replaces_the_approval_on_top(cx: &mut TestAppContext) {
    let (window, app) = mount(cx);
    let mut thread = with_question();
    add_approval(&mut thread);
    show(cx, &app, thread.clone());
    assert_eq!(stack(cx, window, &app), approval_then_question());

    // A second approval arrives while the first one shows: it waits behind it.
    add_approval_with(&mut thread, LATER_ENTRY, LATER_REQUEST);
    show(cx, &app, thread.clone());
    assert_eq!(
        stack(cx, window, &app),
        [
            format!("approval:{APPROVAL_ENTRY}"),
            format!("approval:{LATER_ENTRY}"),
            format!("question:{QUESTION_ENTRY}"),
        ]
    );
    let _ = cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        assert!(
            window
                .try_find(format!("approval-accept-{LATER_REQUEST}"))
                .is_none(),
            "the newer approval stays behind the one on top"
        );
    });

    // Answering the first shows the second, then the question.
    resolve_approval(&mut thread);
    show(cx, &app, thread.clone());
    assert_eq!(
        stack(cx, window, &app),
        [
            format!("approval:{LATER_ENTRY}"),
            format!("question:{QUESTION_ENTRY}"),
        ]
    );
    let _ = cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        assert!(
            window
                .try_find(format!("approval-accept-{LATER_REQUEST}"))
                .is_some()
        );
    });
    thread.pending_requests.remove(LATER_REQUEST);
    show(cx, &app, thread);
    assert_eq!(
        stack(cx, window, &app),
        [format!("question:{QUESTION_ENTRY}")]
    );
}

/// A child's approval that arrives while the user types a prompt is held, like the thread's own,
/// so the next keystroke or Enter never lands on a card they have not seen.
#[gpui_kit::test]
fn a_childs_approval_is_held_while_the_user_types_a_prompt(cx: &mut TestAppContext) {
    let (window, app) = mount(cx);
    let chat = cx.read(|cx| app.read(cx).chat_for_test());
    show(cx, &app, without_question());
    let _ = cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        chat.update(cx, |chat, cx| chat.focus_composer(window, cx));
        window.render_frame(cx);
        window.input("refactor the loader", cx);
        window.render_frame(cx);
    });
    add_child_approval(cx, &app);
    assert!(stack(cx, window, &app).is_empty(), "held while typing");
    assert_eq!(composer_text(cx, &app), "refactor the loader");
}
