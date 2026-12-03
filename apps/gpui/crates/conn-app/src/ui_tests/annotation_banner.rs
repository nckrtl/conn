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
fn send_dispatches_the_waiting_annotations_and_hides_the_strip(cx: &mut TestAppContext) {
    let mounted = mount(cx);
    mounted.set_queue(cx, vec![record("a", AnnotationStatus::Todo, false)]);
    let banner = mounted.banner(cx).expect("waiting strip");
    assert_eq!(banner.title(), "1 annotation waiting");
    assert!(mounted.rendered(cx));
    cx.update_window(mounted.window, |_, window, cx| {
        window.render_frame(cx);
        assert!(
            window
                .try_find_by_label("Send waiting annotations")
                .is_some()
        );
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

    mounted.click(cx, "chat-annotations-banner-send");
    assert_eq!(
        mounted
            .app
            .read_with(cx, |app, _| app.annotation_last_sent_for_test(THREAD)),
        vec!["a".to_owned(), "b".to_owned()],
        "Send dispatched the waiting annotations to the thread"
    );
    assert_eq!(mounted.banner(cx), None, "nothing unsent remains");
    assert!(!mounted.rendered(cx));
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
