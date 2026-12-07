//! The queued-message tray above the composer: where it sits, what its rows do, how it reorders
//! and how it scrolls.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use conn_client::{Credential, ServerConfig};
use conn_state::{ItemStatus, ThreadState, TimelineEntry};
use futures::{SinkExt as _, StreamExt as _};
use gpui_kit::test::{TestQueryExt as _, TestWindowExt as _};
use gpui_kit::{AnyWindowHandle, AppContext as _, Entity, ScrollDelta, TestAppContext, point, px};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

use super::{
    kitchen_sink_shell, kitchen_sink_thread, mount_app, mount_app_with_server, settle_timeline,
};
use crate::app::ConnApp;
use crate::chat::{ChatEvent, ChatView};
use crate::live::RT;

/// A queued row is `ROW_HEIGHT_PX` tall, and the tray's bottom edge runs `TUCK_PX` behind the
/// composer card (`chat/queue_tray.rs`).
const ROW_HEIGHT: f32 = 30.0;
const TUCK: f32 = 16.0;
/// How far the tray's sides sit inside the composer's.
const TRAY_INSET: f32 = 20.0;

/// A running turn with `messages` queued behind it: `run-q-1` is first in line.
fn working_thread_with_queue(messages: &[&str]) -> ThreadState {
    let mut thread = kitchen_sink_thread();
    thread.working = true;
    thread.entries.truncate(1);
    thread.entries.push(TimelineEntry::Tool {
        id: "tool-live".to_owned(),
        kind: "command".to_owned(),
        title: "cargo test --workspace".to_owned(),
        detail: None,
        status: ItemStatus::Running,
        output_omitted: false,
    });
    for (index, text) in messages.iter().enumerate() {
        let n = index + 1;
        thread.entries.push(TimelineEntry::QueuedUser {
            id: format!("q-{n}"),
            run_id: format!("run-q-{n}"),
            message_id: format!("msg-q-{n}"),
            text: (*text).to_owned(),
            attachments: Vec::new(),
            created_at: "2026-11-22T15:05:00.000Z".to_owned(),
            created_by_agent: false,
        });
    }
    thread
}

struct Mounted {
    window: AnyWindowHandle,
    app: Entity<ConnApp>,
    chat: Entity<ChatView>,
    /// Every event the chat view emitted to the shell since it mounted.
    events: Rc<RefCell<Vec<ChatEvent>>>,
}

impl Mounted {
    fn take_events(&self) -> Vec<ChatEvent> {
        std::mem::take(&mut self.events.borrow_mut())
    }
}

fn mount_with_queue(cx: &mut TestAppContext, messages: &[&str]) -> Mounted {
    let (window, app) = mount_app(cx);
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.set_thread_for_test(
                "thread-selected".to_owned(),
                working_thread_with_queue(messages),
                cx,
            );
        })
    });
    let chat = app.read_with(cx, |app, _| app.chat_for_test());
    let events = Rc::new(RefCell::new(Vec::new()));
    cx.update(|cx| {
        let events = Rc::clone(&events);
        cx.subscribe(&chat, move |_, event: &ChatEvent, _| {
            events.borrow_mut().push(event.clone());
        })
        .detach();
    });
    settle_timeline(cx, window);
    Mounted {
        window,
        app,
        chat,
        events,
    }
}

/// The run ids the tray shows, top to bottom.
fn tray_order(cx: &mut TestAppContext, chat: &Entity<ChatView>) -> Vec<String> {
    chat.read_with(cx, |chat, _| chat.queue_tray_run_ids_for_test())
}

/// Clicks the element `id` and lets the view settle. A queued row's button is in the pile, so the
/// pointer opens the pile first, as it does on its way to the button.
fn click(cx: &mut TestAppContext, window: AnyWindowHandle, id: &'static str) {
    if id.starts_with("chat-queue-") && !id.starts_with("chat-queue-menu-") {
        open_pile(cx, window);
    }
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.click(id, cx);
    })
    .expect("mounted window");
    settle_timeline(cx, window);
}

/// Moves the pointer onto the tray, which opens the pile, and lets it draw.
fn open_pile(cx: &mut TestAppContext, window: AnyWindowHandle) {
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.hover("chat-queue-tray", cx);
    })
    .expect("mounted window");
    settle_timeline(cx, window);
}

/// Moves the pointer away from the pile, over the thread.
fn leave_pile(cx: &mut TestAppContext, window: AnyWindowHandle) {
    use gpui_kit::test::TestEventExt as _;
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.pointer_move(point(px(400.0), px(120.0)), None, cx);
    })
    .expect("mounted window");
    settle_timeline(cx, window);
}

fn pile_open(cx: &mut TestAppContext, chat: &Entity<ChatView>) -> bool {
    chat.read_with(cx, |chat, _| chat.queue_pile_open_for_test())
}

/// The bounds of every element labelled `label`, top to bottom.
fn all_labelled(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    label: &str,
) -> Vec<gpui_kit::Bounds<gpui_kit::Pixels>> {
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        let mut found: Vec<_> = window
            .elements()
            .iter()
            .filter(|element| element.label().is_some_and(|l| l == label))
            .map(|element| element.bounds())
            .collect();
        found.sort_by(|a, b| f32::from(a.top()).total_cmp(&f32::from(b.top())));
        found
    })
    .expect("mounted window")
}

/// The tray's and the composer's bounds.
fn tray_and_composer(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
) -> (
    gpui_kit::Bounds<gpui_kit::Pixels>,
    gpui_kit::Bounds<gpui_kit::Pixels>,
) {
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        (
            window
                .find_by_label("Queued messages and annotations")
                .bounds(),
            window.find_by_label("Message input card").bounds(),
        )
    })
    .expect("mounted window")
}

/// The labels of the queued rows the tray draws, top to bottom.
fn shown_rows(cx: &mut TestAppContext, window: AnyWindowHandle) -> Vec<String> {
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        let mut rows: Vec<(f32, String)> = window
            .elements()
            .iter()
            .filter_map(|element| {
                let label = element.label()?;
                (label.starts_with("Queued message ") && label.contains(" of "))
                    .then(|| (f32::from(element.bounds().top()), label.to_string()))
            })
            .collect();
        rows.sort_by(|a, b| a.0.total_cmp(&b.0));
        rows.into_iter().map(|(_, label)| label).collect()
    })
    .expect("mounted window")
}

/// How far each card behind peeks out, and how much narrower it is on each side.
const PEEK: f32 = 6.0;
const PEEK_INSET_STEP: f32 = 8.0;
/// The open pile shows this many whole rows, then scrolls.
const OPEN_ROWS: usize = 8;

fn reorder(run_id: &str, before: Option<&str>) -> ChatEvent {
    ChatEvent::ReorderQueuedMessage {
        run_id: run_id.to_owned(),
        before_run_id: before.map(str::to_owned),
    }
}

fn row_label(n: usize, total: usize, text: &str) -> String {
    format!("Queued message {n} of {total}: {text}")
}

#[gpui_kit::test]
fn the_tray_tucks_behind_the_composer_with_one_row_per_queued_message_in_send_order(
    cx: &mut TestAppContext,
) {
    let texts = ["first in line", "second in line", "third in line"];
    let mounted = mount_with_queue(cx, &texts);
    open_pile(cx, mounted.window);
    cx.update_window(mounted.window, |_, window, cx| {
        window.render_frame(cx);
        let tray = window.find_by_label("Queued messages and annotations").bounds();
        let composer = window.find_by_label("Message input card").bounds();

        // Narrower than the composer: inset on both sides, a card peeking out from behind it.
        let left_inset = f32::from(tray.left() - composer.left());
        let right_inset = f32::from(composer.right() - tray.right());
        assert!(
            (left_inset - TRAY_INSET).abs() <= 0.6,
            "the tray's left edge sits {left_inset}px inside the composer's, expected {TRAY_INSET}px"
        );
        assert!(
            (right_inset - TRAY_INSET).abs() <= 0.6,
            "the tray's right edge sits {right_inset}px inside the composer's, expected {TRAY_INSET}px"
        );
        assert!(
            (f32::from(composer.size.width - tray.size.width) - 2.0 * TRAY_INSET).abs() <= 1.2,
            "the tray is {TRAY_INSET}px narrower on each side"
        );
        assert!(
            tray.top() < composer.top(),
            "the tray starts above the composer"
        );
        // Its bottom edge runs behind the composer's top edge, so the two read as one unit.
        let tucked = f32::from(tray.bottom() - composer.top());
        assert!(
            (tucked - TUCK).abs() <= 0.6,
            "the tray tucks {tucked}px behind the composer, expected {TUCK}px"
        );

        let rows: Vec<_> = texts
            .iter()
            .enumerate()
            .map(|(index, text)| {
                window
                    .find_by_label(&row_label(index + 1, texts.len(), text))
                    .bounds()
            })
            .collect();
        for (index, row) in rows.iter().enumerate() {
            assert!(
                (f32::from(row.size.height) - ROW_HEIGHT).abs() <= 0.6,
                "row {index} is {}px tall",
                f32::from(row.size.height)
            );
            assert!(row.top() >= tray.top() && row.bottom() <= composer.top() + px(0.6));
        }
        // The first in line sits right above the composer; later rows stack upward.
        assert!(
            (f32::from(composer.top() - rows[0].bottom())).abs() <= 0.6,
            "the first in line ends at the composer's top edge"
        );
        for pair in rows.windows(2) {
            assert!(
                pair[1].bottom() <= pair[0].top() + px(0.6),
                "rows run bottom to top in send order"
            );
        }
    })
    .expect("mounted window");
    assert_eq!(
        tray_order(cx, &mounted.chat),
        ["run-q-1", "run-q-2", "run-q-3"]
    );
}

/// The hairlines between the tray's rows: how many show, and where.
fn tray_dividers(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
) -> Vec<(String, gpui_kit::Bounds<gpui_kit::Pixels>)> {
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window
            .elements()
            .iter()
            .filter_map(|element| {
                let label = element.label()?;
                label
                    .starts_with("Queued row divider")
                    .then(|| (label.to_string(), element.bounds()))
            })
            .collect()
    })
    .expect("mounted window")
}

/// The tray's border, and each hairline between rows, are this thick.
const LINE: f32 = 1.0;

/// The tray, its rows top to bottom, and the composer, after a frame.
fn tray_layout(
    cx: &mut TestAppContext,
    window: AnyWindowHandle,
    texts: &[&str],
) -> (
    gpui_kit::Bounds<gpui_kit::Pixels>,
    Vec<gpui_kit::Bounds<gpui_kit::Pixels>>,
    gpui_kit::Bounds<gpui_kit::Pixels>,
) {
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        let tray = window
            .find_by_label("Queued messages and annotations")
            .bounds();
        let composer = window.find_by_label("Message input card").bounds();
        let rows = texts
            .iter()
            .enumerate()
            .map(|(n, text)| {
                window
                    .find_by_label(&row_label(n + 1, texts.len(), text))
                    .bounds()
            })
            .collect();
        (tray, rows, composer)
    })
    .expect("mounted window")
}

#[gpui_kit::test]
fn a_full_width_hairline_divides_each_pair_of_rows_and_none_sits_at_the_ends(
    cx: &mut TestAppContext,
) {
    let texts = [
        "first in line",
        "second in line",
        "third in line",
        "fourth in line",
    ];
    let mut tray_heights = Vec::new();
    for count in 1..=texts.len() {
        let mounted = mount_with_queue(cx, &texts[..count]);
        open_pile(cx, mounted.window);
        let dividers = tray_dividers(cx, mounted.window);
        assert_eq!(
            dividers.len(),
            count - 1,
            "{count} rows draw {} dividers",
            dividers.len()
        );
        let (tray, rows, _) = tray_layout(cx, mounted.window, &texts[..count]);
        let mut dividers = dividers;
        dividers.sort_by(|a, b| f32::from(a.1.top()).total_cmp(&f32::from(b.1.top())));
        // Top to bottom, the rows are the queue backwards.
        let rows: Vec<_> = rows.into_iter().rev().collect();
        for (index, (label, divider)) in dividers.iter().enumerate() {
            assert_eq!(label, "Queued row divider", "divider {index} shows");
            // Each row's hairline sits right under it, between it and the row below it, nearer
            // the composer, which is the message before it in line.
            assert!((f32::from(divider.top() - rows[index].bottom())).abs() < 0.01);
            assert!((f32::from(rows[index + 1].top() - divider.bottom())).abs() < 0.01);
            assert!((f32::from(divider.size.height) - LINE).abs() < 0.01);
            // Edge to edge inside the tray's border.
            assert!(
                (f32::from(divider.left() - tray.left()) - LINE).abs() < 0.01,
                "divider {index} starts {:?} in from the tray's left edge",
                divider.left() - tray.left()
            );
            assert!(
                (f32::from(tray.right() - divider.right()) - LINE).abs() < 0.01,
                "divider {index} ends {:?} in from the tray's right edge",
                tray.right() - divider.right()
            );
        }
        tray_heights.push(f32::from(tray.size.height));
    }
    for pair in tray_heights.windows(2) {
        assert!(
            (pair[1] - pair[0] - ROW_HEIGHT - LINE).abs() < 0.6,
            "a row adds one row and one hairline to the tray: {tray_heights:?}"
        );
    }
}

/// Every row's visible band is the same height: tray top to the first hairline, hairline to
/// hairline, and the last hairline to the composer's top edge, which hides the tray's tucked
/// bottom. Each row (its hover fill) fills its band exactly, so its content centres in it.
#[gpui_kit::test]
fn every_row_band_is_the_same_height_down_to_the_composer(cx: &mut TestAppContext) {
    let texts = [
        "first in line",
        "second in line",
        "third in line",
        "fourth in line",
    ];
    for count in 1..=texts.len() {
        let mounted = mount_with_queue(cx, &texts[..count]);
        open_pile(cx, mounted.window);
        let dividers = tray_dividers(cx, mounted.window);
        let (tray, rows, composer) = tray_layout(cx, mounted.window, &texts[..count]);
        // Top to bottom, the rows are the queue backwards.
        let rows: Vec<_> = rows.into_iter().rev().collect();
        // The clear space between lines: below the tray's top border, between hairlines, and
        // above the composer's top edge.
        let mut edges = vec![f32::from(tray.top()) + LINE];
        for (_, divider) in &dividers {
            edges.push(f32::from(divider.top()));
            edges.push(f32::from(divider.bottom()));
        }
        edges.push(f32::from(composer.top()));
        let bands: Vec<f32> = edges.chunks(2).map(|band| band[1] - band[0]).collect();
        assert_eq!(bands.len(), count);
        for (index, band) in bands.iter().enumerate() {
            assert!(
                (band - ROW_HEIGHT).abs() <= 1.0,
                "{count} rows: band {index} is {band}px, expected {ROW_HEIGHT}px: {bands:?}"
            );
        }
        let (min, max) = bands
            .iter()
            .fold((f32::MAX, f32::MIN), |(lo, hi), b| (lo.min(*b), hi.max(*b)));
        assert!(
            max - min <= 1.0,
            "{count} rows: the first, middle and last bands differ: {bands:?}"
        );
        for (index, (row, band)) in rows.iter().zip(edges.chunks(2)).enumerate() {
            assert!(
                (f32::from(row.top()) - band[0]).abs() < 0.6
                    && (f32::from(row.bottom()) - band[1]).abs() < 0.6,
                "{count} rows: row {index} spans {:?}..{:?}, its band {}..{}",
                row.top(),
                row.bottom(),
                band[0],
                band[1]
            );
            // The hover fill reaches the tray's sides, inside the border.
            assert!((f32::from(row.left() - tray.left()) - LINE).abs() < 0.01);
            assert!((f32::from(tray.right() - row.right()) - LINE).abs() < 0.01);
        }
    }
}

#[gpui_kit::test]
fn a_long_message_truncates_inside_the_narrower_row(cx: &mut TestAppContext) {
    let long = "word ".repeat(120);
    let long = long.trim();
    let mounted = mount_with_queue(cx, &[long, "short one"]);
    cx.update_window(mounted.window, |_, window, cx| {
        window.render_frame(cx);
        let tray = window
            .find_by_label("Queued messages and annotations")
            .bounds();
        let composer = window.find_by_label("Message input card").bounds();
        let folded = long.split_whitespace().collect::<Vec<_>>().join(" ");
        let row = window
            .find_by_label(&row_label(1, 2, &folded[..folded.len().min(300)]))
            .bounds();
        assert!(
            row.left() >= tray.left() && row.right() <= tray.right(),
            "the long row stays inside the tray"
        );
        assert!(
            (f32::from(row.size.height) - ROW_HEIGHT).abs() <= 0.6,
            "the long row stays one line tall"
        );
        assert!(
            row.right() < composer.right() - px(TRAY_INSET - 1.0),
            "the long row ends inside the composer's right edge"
        );
    })
    .expect("mounted window");
}

#[gpui_kit::test]
fn an_empty_queue_has_no_tray(cx: &mut TestAppContext) {
    let mounted = mount_with_queue(cx, &[]);
    cx.update_window(mounted.window, |_, window, cx| {
        window.render_frame(cx);
        assert!(
            window
                .try_find_by_label("Queued messages and annotations")
                .is_none()
        );
        assert!(window.try_find_by_label("Message input card").is_some());
    })
    .expect("mounted window");
}

#[gpui_kit::test]
fn the_timeline_no_longer_renders_queued_bubbles(cx: &mut TestAppContext) {
    let mounted = mount_with_queue(cx, &["first in line", "second in line"]);
    cx.update_window(mounted.window, |_, window, cx| {
        window.render_frame(cx);
        let bubbles: Vec<String> = window
            .elements()
            .iter()
            .filter_map(|element| element.label())
            .filter(|label| {
                // The old bubble was `Queued message: <text>`; its marker was
                // `Waiting in the queue until the agent is free`.
                label.starts_with("Queued message:") || label.contains("Waiting in the queue")
            })
            .map(str::to_owned)
            .collect();
        assert!(
            bubbles.is_empty(),
            "queued bubbles in the timeline: {bubbles:?}"
        );
        // Only the tray shows them.
        assert!(
            window
                .try_find_by_label(&row_label(1, 2, "first in line"))
                .is_some()
        );
    })
    .expect("mounted window");
    // And the timeline list holds no row for them: the same thread without the queue has as many.
    let with_queue = mounted
        .chat
        .read_with(cx, |chat, _| chat.timeline_item_count_for_test());
    cx.update(|cx| {
        mounted.app.update(cx, |app, cx| {
            let mut thread = working_thread_with_queue(&[]);
            thread.revision += 1;
            app.set_thread_for_test("thread-selected".to_owned(), thread, cx);
        })
    });
    settle_timeline(cx, mounted.window);
    assert!(tray_order(cx, &mounted.chat).is_empty());
    let without_queue = mounted
        .chat
        .read_with(cx, |chat, _| chat.timeline_item_count_for_test());
    assert_eq!(with_queue, without_queue);
}

#[gpui_kit::test]
fn steer_sends_that_message_now_like_send_now_did(cx: &mut TestAppContext) {
    let mounted = mount_with_queue(cx, &["first in line", "second in line", "third in line"]);
    click(cx, mounted.window, "chat-queue-steer-1-q-2");
    assert_eq!(
        mounted.take_events(),
        vec![ChatEvent::PromoteQueuedMessage {
            run_id: "run-q-2".to_owned()
        }],
        "Steer promotes exactly the second message"
    );
    cx.update_window(mounted.window, |_, window, cx| {
        window.render_frame(cx);
        // Every row's button reads `Steer`.
        assert_eq!(window.find_all_by_label("Steer").len(), 3);
    })
    .expect("mounted window");
}

#[gpui_kit::test]
fn the_trash_button_removes_the_message_from_the_queue(cx: &mut TestAppContext) {
    let mounted = mount_with_queue(cx, &["first in line", "second in line", "third in line"]);
    click(cx, mounted.window, "chat-queue-remove-1-q-2");
    assert_eq!(
        mounted.take_events(),
        vec![ChatEvent::CancelQueuedMessage {
            run_id: "run-q-2".to_owned()
        }],
        "trash cancels exactly the second message"
    );
    // The server answers with the queue minus that run, and the tray drops the row.
    cx.update(|cx| {
        mounted.app.update(cx, |app, cx| {
            let mut thread = working_thread_with_queue(&["first in line", "second in line", "third in line"]);
            thread
                .entries
                .retain(|entry| !matches!(entry, TimelineEntry::QueuedUser { run_id, .. } if run_id == "run-q-2"));
            thread.revision += 1;
            app.set_thread_for_test("thread-selected".to_owned(), thread, cx);
        })
    });
    settle_timeline(cx, mounted.window);
    assert_eq!(tray_order(cx, &mounted.chat), ["run-q-1", "run-q-3"]);
    open_pile(cx, mounted.window);
    cx.update_window(mounted.window, |_, window, cx| {
        window.render_frame(cx);
        assert!(
            window
                .try_find_by_label(&row_label(2, 2, "third in line"))
                .is_some()
        );
        assert!(
            window
                .try_find_by_label(&row_label(2, 3, "second in line"))
                .is_none()
        );
    })
    .expect("mounted window");
}

#[gpui_kit::test]
fn the_more_menu_lists_edit_and_edit_opens_the_message_in_the_composer(cx: &mut TestAppContext) {
    let mounted = mount_with_queue(cx, &["first in line", "second in line"]);
    click(cx, mounted.window, "chat-queue-more-1-q-2");
    cx.update_window(mounted.window, |_, window, cx| {
        window.render_frame(cx);
        for label in ["Edit", "Move up", "Move down"] {
            assert!(
                window.try_find_by_label(label).is_some(),
                "the menu has `{label}`"
            );
        }
        assert!(window.try_find("chat-queue-cancel-edit-1-q-2").is_none());
    })
    .expect("mounted window");
    assert_eq!(
        mounted
            .chat
            .read_with(cx, |chat, _| chat.editing_queued_run_id_for_test()),
        None
    );

    click(cx, mounted.window, "chat-queue-menu-0");
    cx.update_window(mounted.window, |_, window, cx| {
        window.render_frame(cx);
        assert!(
            window.try_find_by_label("Edit").is_none(),
            "the menu closes after its row runs"
        );
        // The row says where the text went, and offers to give it back.
        assert!(window.try_find("chat-queue-cancel-edit-1-q-2").is_some());
        assert!(window.try_find("chat-queue-steer-1-q-2").is_none());
    })
    .expect("mounted window");
    assert_eq!(
        mounted
            .chat
            .read_with(cx, |chat, _| chat.editing_queued_run_id_for_test()),
        Some("run-q-2".to_owned()),
        "Edit opens the second message for editing"
    );
    let composer = mounted
        .chat
        .read_with(cx, |chat, _| chat.composer_for_test());
    assert_eq!(
        composer.read_with(cx, |composer, cx| composer.draft_text_for_test(cx)),
        "second in line",
        "the message's text is in the composer"
    );
    assert!(
        mounted.take_events().is_empty(),
        "editing sends nothing until it is saved"
    );

    // Cancel gives the row back its buttons and empties the composer.
    click(cx, mounted.window, "chat-queue-cancel-edit-1-q-2");
    // The composer drops the edit and gets shorter, so the pile moves out from under the pointer;
    // hover it again.
    open_pile(cx, mounted.window);
    cx.update_window(mounted.window, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("chat-queue-steer-1-q-2").is_some());
    })
    .expect("mounted window");
    assert_eq!(
        mounted
            .chat
            .read_with(cx, |chat, _| chat.editing_queued_run_id_for_test()),
        None
    );
}

#[gpui_kit::test]
fn move_down_and_move_up_reorder_and_stop_at_the_ends(cx: &mut TestAppContext) {
    // Later messages sit higher in the pile: `Move up` is one step later in line, `Move down`
    // one step earlier, toward the composer.
    let mounted = mount_with_queue(cx, &["first in line", "second in line", "third in line"]);

    // Move up on the first message (by the composer): after the next one, before the third.
    click(cx, mounted.window, "chat-queue-more-0-q-1");
    click(cx, mounted.window, "chat-queue-menu-1");
    assert_eq!(
        mounted.take_events(),
        vec![reorder("run-q-1", Some("run-q-3"))]
    );
    assert_eq!(
        tray_order(cx, &mounted.chat),
        ["run-q-2", "run-q-1", "run-q-3"],
        "the tray shows the new order at once"
    );
    // On screen, the message went up: it now sits above the one that passed it.
    open_pile(cx, mounted.window);
    let moved = all_labelled(cx, mounted.window, &row_label(2, 3, "first in line"));
    let passed = all_labelled(cx, mounted.window, &row_label(1, 3, "second in line"));
    assert!(
        moved[0].bottom() <= passed[0].top() + px(0.6),
        "Move up moved the row up: {:?} over {:?}",
        moved[0],
        passed[0]
    );

    // Move down on the last message (the top row): before the run below it (now `run-q-1`).
    click(cx, mounted.window, "chat-queue-more-2-q-3");
    click(cx, mounted.window, "chat-queue-menu-2");
    assert_eq!(
        mounted.take_events(),
        vec![reorder("run-q-3", Some("run-q-1"))]
    );
    assert_eq!(
        tray_order(cx, &mounted.chat),
        ["run-q-2", "run-q-3", "run-q-1"]
    );

    // Move up on the middle message (`run-q-3` now) goes past the last one, to the end: the top.
    click(cx, mounted.window, "chat-queue-more-1-q-3");
    click(cx, mounted.window, "chat-queue-menu-1");
    assert_eq!(mounted.take_events(), vec![reorder("run-q-3", None)]);
    assert_eq!(
        tray_order(cx, &mounted.chat),
        ["run-q-2", "run-q-1", "run-q-3"]
    );
}

#[gpui_kit::test]
fn the_ends_of_the_queue_cannot_move_past_the_ends(cx: &mut TestAppContext) {
    let mounted = mount_with_queue(cx, &["first in line", "second in line", "third in line"]);

    // The first message sits by the composer: `Move down` is off.
    click(cx, mounted.window, "chat-queue-more-0-q-1");
    click(cx, mounted.window, "chat-queue-menu-2");
    assert!(
        mounted.take_events().is_empty(),
        "the first message cannot move down"
    );
    assert_eq!(
        tray_order(cx, &mounted.chat),
        ["run-q-1", "run-q-2", "run-q-3"]
    );
    cx.update_window(mounted.window, |_, window, cx| {
        window.render_frame(cx);
        assert!(
            window.try_find_by_label("Move down").is_some(),
            "a disabled row stays in the menu"
        );
    })
    .expect("mounted window");
    // A press outside the menu closes it; this one opens the last message's menu.
    // The last message is the top row: `Move up` is off.
    click(cx, mounted.window, "chat-queue-more-2-q-3");
    click(cx, mounted.window, "chat-queue-menu-1");
    assert!(
        mounted.take_events().is_empty(),
        "the last message cannot move up"
    );
    assert_eq!(
        tray_order(cx, &mounted.chat),
        ["run-q-1", "run-q-2", "run-q-3"]
    );
}

#[gpui_kit::test]
fn a_pile_emptied_under_the_pointer_starts_closed_when_messages_queue_again(
    cx: &mut TestAppContext,
) {
    let mounted = mount_with_queue(cx, &["only one"]);
    // Hover the pile and Steer its only message; the server drops it from the queue.
    click(cx, mounted.window, "chat-queue-steer-0-q-1");
    assert!(pile_open(cx, &mounted.chat), "the pointer is on the pile");
    let set_queue = |cx: &mut TestAppContext, messages: &[&str], revision: u64| {
        cx.update(|cx| {
            mounted.app.update(cx, |app, cx| {
                let mut thread = working_thread_with_queue(messages);
                thread.revision += revision;
                app.set_thread_for_test("thread-selected".to_owned(), thread, cx);
            })
        });
        settle_timeline(cx, mounted.window);
    };
    set_queue(cx, &[], 1);
    assert!(tray_order(cx, &mounted.chat).is_empty());
    leave_pile(cx, mounted.window);

    // Two new messages queue: the pile starts closed, not open from the old hover.
    set_queue(cx, &["next one", "and another"], 2);
    assert!(!pile_open(cx, &mounted.chat), "the new pile starts closed");
    assert_eq!(
        shown_rows(cx, mounted.window),
        [row_label(1, 2, "next one")]
    );
}

#[gpui_kit::test]
fn dragging_a_row_to_another_reorders_the_queue(cx: &mut TestAppContext) {
    let mounted = mount_with_queue(cx, &["first in line", "second in line", "third in line"]);

    // Drop the first in line on the middle of the third, the top row: its upper half is the gap
    // above it, the end of the queue.
    open_pile(cx, mounted.window);
    cx.update_window(mounted.window, |_, window, cx| {
        window.render_frame(cx);
        window.drag_to("chat-queue-row-0-q-1", "chat-queue-row-2-q-3", cx);
    })
    .expect("mounted window");
    settle_timeline(cx, mounted.window);
    assert_eq!(mounted.take_events(), vec![reorder("run-q-1", None)]);
    assert_eq!(
        tray_order(cx, &mounted.chat),
        ["run-q-2", "run-q-3", "run-q-1"]
    );

    // And back: the last in line dropped on the middle of the first goes into the gap above it,
    // second in line. The pile is still open: the pointer is where the row was dropped.
    assert!(
        pile_open(cx, &mounted.chat),
        "the pile stays open after a drop"
    );
    cx.update_window(mounted.window, |_, window, cx| {
        window.render_frame(cx);
        window.drag_to("chat-queue-row-2-q-1", "chat-queue-row-0-q-2", cx);
    })
    .expect("mounted window");
    settle_timeline(cx, mounted.window);
    assert_eq!(
        mounted.take_events(),
        vec![reorder("run-q-1", Some("run-q-3"))]
    );
    assert_eq!(
        tray_order(cx, &mounted.chat),
        ["run-q-2", "run-q-1", "run-q-3"]
    );
}

#[gpui_kit::test]
fn dropping_a_row_back_where_it_was_sends_nothing(cx: &mut TestAppContext) {
    let mounted = mount_with_queue(cx, &["first in line", "second in line"]);
    open_pile(cx, mounted.window);
    cx.update_window(mounted.window, |_, window, cx| {
        window.render_frame(cx);
        window.drag_to("chat-queue-row-0-q-1", "chat-queue-row-0-q-1", cx);
    })
    .expect("mounted window");
    settle_timeline(cx, mounted.window);
    assert!(mounted.take_events().is_empty());
    assert_eq!(tray_order(cx, &mounted.chat), ["run-q-1", "run-q-2"]);
}

#[gpui_kit::test]
fn a_reorder_the_server_refuses_puts_the_servers_order_back(cx: &mut TestAppContext) {
    let mounted = mount_with_queue(cx, &["first in line", "second in line"]);
    click(cx, mounted.window, "chat-queue-more-0-q-1");
    click(cx, mounted.window, "chat-queue-menu-1");
    assert_eq!(tray_order(cx, &mounted.chat), ["run-q-2", "run-q-1"]);
    mounted
        .chat
        .update(cx, |chat, cx| chat.queue_reorder_failed(cx));
    assert_eq!(tray_order(cx, &mounted.chat), ["run-q-1", "run-q-2"]);
}

#[gpui_kit::test]
fn the_servers_new_order_replaces_the_optimistic_one(cx: &mut TestAppContext) {
    let mounted = mount_with_queue(cx, &["first in line", "second in line"]);
    click(cx, mounted.window, "chat-queue-more-0-q-1");
    click(cx, mounted.window, "chat-queue-menu-1");
    assert_eq!(tray_order(cx, &mounted.chat), ["run-q-2", "run-q-1"]);
    // The server's queue now has them the other way round, as it was asked.
    cx.update(|cx| {
        mounted.app.update(cx, |app, cx| {
            let mut thread = working_thread_with_queue(&["first in line", "second in line"]);
            let queued: Vec<TimelineEntry> = thread.entries.drain(2..).rev().collect();
            thread.entries.extend(queued);
            thread.revision += 1;
            app.set_thread_for_test("thread-selected".to_owned(), thread, cx);
        })
    });
    settle_timeline(cx, mounted.window);
    assert_eq!(tray_order(cx, &mounted.chat), ["run-q-2", "run-q-1"]);
    // A later order from the server is not held back by the one that came before it.
    cx.update(|cx| {
        mounted.app.update(cx, |app, cx| {
            let mut thread = working_thread_with_queue(&["first in line", "second in line"]);
            thread.revision += 2;
            app.set_thread_for_test("thread-selected".to_owned(), thread, cx);
        })
    });
    settle_timeline(cx, mounted.window);
    assert_eq!(tray_order(cx, &mounted.chat), ["run-q-1", "run-q-2"]);
}

#[gpui_kit::test]
fn one_queued_message_shows_alone_with_no_deck_behind_it(cx: &mut TestAppContext) {
    let mounted = mount_with_queue(cx, &["only one"]);
    assert!(all_labelled(cx, mounted.window, "Queued card behind").is_empty());
    assert_eq!(
        shown_rows(cx, mounted.window),
        [row_label(1, 1, "only one")]
    );
    let (tray, composer) = tray_and_composer(cx, mounted.window);
    assert!(
        (f32::from(composer.top() - tray.top()) - LINE - ROW_HEIGHT).abs() <= 0.6,
        "one whole row shows above the composer"
    );
}

#[gpui_kit::test]
fn a_longer_queue_shows_the_first_in_line_with_one_or_two_cards_peeking_behind(
    cx: &mut TestAppContext,
) {
    let texts = ["first in line", "second", "third", "fourth", "fifth"];
    for (count, cards) in [(2, 1), (3, 2), (5, 2)] {
        let mounted = mount_with_queue(cx, &texts[..count]);
        assert!(
            !pile_open(cx, &mounted.chat),
            "{count}: the pile starts closed"
        );
        // Only the first in line shows, like the question deck.
        assert_eq!(
            shown_rows(cx, mounted.window),
            [row_label(1, count, "first in line")],
            "{count} queued"
        );
        let (tray, composer) = tray_and_composer(cx, mounted.window);
        let peeks = all_labelled(cx, mounted.window, "Queued card behind");
        assert_eq!(peeks.len(), cards, "{count} queued: {cards} cards peek out");
        // Back to front: each card peeks 6px above the one in front, 8px narrower on each side,
        // and runs down behind the tray and the composer.
        for (index, card) in peeks.iter().enumerate() {
            let depth = cards - index;
            let peek = f32::from(tray.top() - card.top());
            assert!(
                (peek - PEEK * depth as f32).abs() <= 0.6,
                "{count} queued: card {depth} back peeks {peek}px above the tray"
            );
            let inset = TRAY_INSET + PEEK_INSET_STEP * depth as f32;
            assert!(
                (f32::from(card.left() - composer.left()) - inset).abs() <= 0.6
                    && (f32::from(composer.right() - card.right()) - inset).abs() <= 0.6,
                "{count} queued: card {depth} back sits {inset}px inside the composer"
            );
            assert!(
                card.bottom() > composer.top(),
                "the card runs behind the composer"
            );
        }
        // The pile sits behind the composer: its tray still tucks under the composer's top edge.
        let tucked = f32::from(tray.bottom() - composer.top());
        assert!((tucked - TUCK).abs() <= 0.6, "the tray tucks {tucked}px");
    }
}

#[gpui_kit::test]
fn hovering_the_pile_opens_it_over_the_thread_without_moving_the_composer(cx: &mut TestAppContext) {
    let texts = [
        "first in line",
        "second in line",
        "third in line",
        "fourth in line",
    ];
    let mounted = mount_with_queue(cx, &texts);
    let (closed_tray, closed_composer) = tray_and_composer(cx, mounted.window);
    let first = row_label(1, texts.len(), texts[0]);
    let closed_first = all_labelled(cx, mounted.window, &first);

    open_pile(cx, mounted.window);
    assert!(pile_open(cx, &mounted.chat));
    let (tray, composer) = tray_and_composer(cx, mounted.window);
    assert_eq!(composer, closed_composer, "the composer does not move");
    assert_eq!(
        tray.bottom(),
        closed_tray.bottom(),
        "the tray keeps its foot"
    );
    let grown = f32::from(closed_tray.top() - tray.top());
    assert!(
        (grown - 3.0 * (ROW_HEIGHT + LINE)).abs() <= 0.6,
        "the tray grows upward by the three hidden rows, not {grown}px"
    );
    let labels: Vec<String> = texts
        .iter()
        .enumerate()
        .map(|(index, text)| row_label(index + 1, texts.len(), text))
        .collect();
    assert_eq!(
        shown_rows(cx, mounted.window),
        labels.iter().rev().cloned().collect::<Vec<_>>(),
        "every row shows, the first in line at the bottom"
    );
    // Nothing jumps: the first in line is the same row in the same place, right above the
    // composer, before and after the pile opens.
    assert_eq!(
        all_labelled(cx, mounted.window, &first),
        closed_first,
        "the first in line stays where it was"
    );
    let (_, rows, _) = tray_layout(cx, mounted.window, &texts);
    assert!(
        (f32::from(composer.top() - rows[0].bottom())).abs() <= 0.6,
        "the first in line ends at the composer's top edge"
    );
    assert!(
        all_labelled(cx, mounted.window, "Queued card behind").is_empty(),
        "open, no cards peek out"
    );

    // The pointer leaves: the pile folds back, and the composer still has not moved.
    leave_pile(cx, mounted.window);
    assert!(!pile_open(cx, &mounted.chat));
    assert_eq!(shown_rows(cx, mounted.window), labels[..1]);
    assert_eq!(all_labelled(cx, mounted.window, &first), closed_first);
    let (tray, composer) = tray_and_composer(cx, mounted.window);
    assert_eq!(composer, closed_composer);
    assert_eq!(tray, closed_tray);

    // The composer covers the tray's tucked foot: the pointer on the composer leaves it closed.
    cx.update_window(mounted.window, |_, window, cx| {
        use gpui_kit::test::TestEventExt as _;
        window.pointer_move(
            point(composer.center().x, composer.top() + px(8.0)),
            None,
            cx,
        );
    })
    .expect("mounted window");
    settle_timeline(cx, mounted.window);
    assert!(
        !pile_open(cx, &mounted.chat),
        "the pointer on the composer does not open the pile"
    );
}

#[gpui_kit::test]
fn an_open_menu_and_an_edit_keep_the_pile_open(cx: &mut TestAppContext) {
    let mounted = mount_with_queue(cx, &["first in line", "second in line", "third in line"]);
    click(cx, mounted.window, "chat-queue-more-1-q-2");
    leave_pile(cx, mounted.window);
    assert!(
        pile_open(cx, &mounted.chat),
        "the ⋯ menu keeps the pile open"
    );
    assert_eq!(shown_rows(cx, mounted.window).len(), 3);

    // `Edit`: the pointer is on the menu, away from the tray; the edit keeps the pile open.
    click(cx, mounted.window, "chat-queue-menu-0");
    leave_pile(cx, mounted.window);
    assert!(
        pile_open(cx, &mounted.chat),
        "an edit in progress keeps the pile open"
    );
    cx.update_window(mounted.window, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("chat-queue-cancel-edit-1-q-2").is_some());
    })
    .expect("mounted window");

    click(cx, mounted.window, "chat-queue-cancel-edit-1-q-2");
    leave_pile(cx, mounted.window);
    assert!(
        !pile_open(cx, &mounted.chat),
        "with nothing holding it, the pile closes"
    );
    assert_eq!(shown_rows(cx, mounted.window).len(), 1);
}

#[gpui_kit::test]
fn an_open_pile_shows_up_to_eight_whole_rows_then_scrolls(cx: &mut TestAppContext) {
    for count in [OPEN_ROWS, OPEN_ROWS + 3] {
        let texts: Vec<String> = (1..=count).map(|n| format!("message number {n}")).collect();
        let refs: Vec<&str> = texts.iter().map(String::as_str).collect();
        let mounted = mount_with_queue(cx, &refs);
        open_pile(cx, mounted.window);
        let (tray, composer) = tray_and_composer(cx, mounted.window);
        // The visible rows area runs from inside the tray's top border to the composer's top.
        let visible = f32::from(composer.top() - tray.top()) - LINE;
        let eight = OPEN_ROWS as f32 * (ROW_HEIGHT + LINE) - LINE;
        assert!(
            (visible - eight).abs() <= 0.6,
            "{count} rows: the open pile shows {visible}px of rows, expected {eight}px"
        );
        let max_scroll = mounted
            .chat
            .read_with(cx, |chat, _| chat.queue_tray_max_scroll_for_test());
        let hidden = (count - OPEN_ROWS) as f32 * (ROW_HEIGHT + LINE);
        assert!(
            (max_scroll - hidden).abs() <= 0.6,
            "{count} rows: it scrolls {max_scroll}px, expected {hidden}px"
        );

        // Whole rows only: every row is all in view or all out of it, never half against the
        // composer, at the top and after scrolling to the end.
        let whole_rows = |cx: &mut TestAppContext| {
            let (_, rows, _) = tray_layout(cx, mounted.window, &refs);
            let (top, bottom) = (tray.top() + px(LINE), composer.top());
            let mut shown = 0;
            for (index, row) in rows.iter().enumerate() {
                let inside = row.top() >= top - px(0.6) && row.bottom() <= bottom + px(0.6);
                let outside = row.bottom() <= top + px(0.6) || row.top() >= bottom - px(0.6);
                assert!(
                    inside || outside,
                    "{count} rows: row {index} at {:?}..{:?} is cut by {top:?}..{bottom:?}",
                    row.top(),
                    row.bottom()
                );
                shown += usize::from(inside);
            }
            (shown, rows)
        };
        let (shown, rows) = whole_rows(cx);
        assert_eq!(shown, OPEN_ROWS, "{count} rows: eight whole rows show");
        // The first in line stays anchored at the composer; the later rows scroll above it.
        assert!(
            (f32::from(composer.top() - rows[0].bottom())).abs() <= 0.6,
            "{count} rows: the first in line ends at the composer's top edge"
        );
        assert!(
            (f32::from(rows[OPEN_ROWS - 1].top() - tray.top()) - LINE).abs() <= 0.6,
            "{count} rows: the eighth in line is the whole top row"
        );
        if count > OPEN_ROWS {
            cx.update_window(mounted.window, |_, window, cx| {
                window.scroll(
                    "chat-queue-rows",
                    ScrollDelta::Pixels(point(px(0.0), px(ROW_HEIGHT * 20.0))),
                    cx,
                );
            })
            .expect("mounted window");
            settle_timeline(cx, mounted.window);
            let (shown, rows) = whole_rows(cx);
            assert_eq!(shown, OPEN_ROWS, "scrolled up, eight whole rows show");
            assert!(
                (f32::from(rows[count - 1].top() - tray.top()) - LINE).abs() <= 0.6,
                "the last in line scrolls into the top row"
            );
            assert!(
                (f32::from(composer.top() - rows[count - OPEN_ROWS].bottom())).abs() <= 0.6,
                "a whole row sits against the composer"
            );
        }
    }
}

#[gpui_kit::test]
fn a_dragged_row_marks_its_landing_with_an_accent_line_and_hover_keeps_the_dividers(
    cx: &mut TestAppContext,
) {
    use gpui_kit::test::TestEventExt as _;
    let texts = ["first in line", "second in line", "third in line"];
    let mounted = mount_with_queue(cx, &texts);
    open_pile(cx, mounted.window);

    // A hovered row keeps the hairlines above and below it.
    let (_, rows, _) = tray_layout(cx, mounted.window, &texts);
    cx.update_window(mounted.window, |_, window, cx| {
        window.pointer_move(rows[1].center(), None, cx);
    })
    .expect("mounted window");
    settle_timeline(cx, mounted.window);
    let dividers = tray_dividers(cx, mounted.window);
    assert_eq!(dividers.len(), 2);
    assert!(
        dividers
            .iter()
            .all(|(label, _)| label == "Queued row divider"),
        "the hairlines beside a hovered row stay: {dividers:?}"
    );

    // Press the last in line (the top row) and drag it over the lower half of the first in line,
    // right above the composer.
    let (_, rows, _) = tray_layout(cx, mounted.window, &texts);
    let from = rows[2].center();
    let to = point(rows[0].center().x, rows[0].bottom() - px(8.0));
    cx.update_window(mounted.window, |_, window, cx| {
        window.pointer_move(from, None, cx);
        window.pointer_down(from, gpui_kit::MouseButton::Left, cx);
        for step in 1..=6 {
            let t = step as f32 / 6.0;
            window.pointer_move(
                point(from.x, from.y + (to.y - from.y) * t),
                Some(gpui_kit::MouseButton::Left),
                cx,
            );
        }
    })
    .expect("mounted window");
    cx.run_until_parked();
    assert!(pile_open(cx, &mounted.chat), "a drag keeps the pile open");
    let (_, rows, _) = tray_layout(cx, mounted.window, &texts);
    let lines = all_labelled(cx, mounted.window, "Queued drop line");
    assert_eq!(lines.len(), 1, "one accent line shows where the row lands");
    assert!(
        (f32::from(lines[0].bottom() - rows[0].bottom())).abs() <= 0.6,
        "the line runs along the lower edge of the first in line: {:?} vs {:?}",
        lines[0],
        rows[0]
    );
    cx.update_window(mounted.window, |_, window, cx| {
        window.pointer_up(to, gpui_kit::MouseButton::Left, cx);
    })
    .expect("mounted window");
    settle_timeline(cx, mounted.window);
    assert_eq!(
        mounted.take_events(),
        vec![reorder("run-q-3", Some("run-q-1"))],
        "the drop uses the same reorder command as Move down"
    );
    assert_eq!(
        tray_order(cx, &mounted.chat),
        ["run-q-3", "run-q-1", "run-q-2"]
    );
    assert!(all_labelled(cx, mounted.window, "Queued drop line").is_empty());
}

#[gpui_kit::test]
fn the_tray_leaves_the_last_timeline_row_clear_of_the_composer(cx: &mut TestAppContext) {
    // The timeline pads its end by the composer lane's height, and the tray is in that lane, so
    // the work above the tray is never covered by it.
    let queued = mount_with_queue(cx, &["first in line", "second in line", "third in line"]);
    let (tray_top, work_bottom) = cx
        .update_window(queued.window, |_, window, cx| {
            window.render_frame(cx);
            let tray = window
                .find_by_label("Queued messages and annotations")
                .bounds();
            let work = window
                .elements()
                .iter()
                .filter(|element| {
                    element
                        .label()
                        .is_some_and(|label| label.contains("cargo test --workspace"))
                })
                .map(|element| f32::from(element.bounds().bottom()))
                .fold(f32::MIN, f32::max);
            (f32::from(tray.top()), work)
        })
        .expect("mounted window");
    assert!(
        work_bottom <= tray_top + 0.6,
        "the live work row ends at {work_bottom}, the tray starts at {tray_top}"
    );
}

// ---------------------------------------------------------------------------------------------
// The reorder reaches the server, in order.
// ---------------------------------------------------------------------------------------------

/// A loopback `conn-server` that records every `orchestration.dispatchCommand` payload and
/// answers it, and reports every request tag.
pub(super) fn spawn_dispatch_server() -> (
    url::Url,
    std::sync::mpsc::Receiver<String>,
    std::sync::mpsc::Receiver<serde_json::Value>,
) {
    let (tags_tx, tags_rx) = std::sync::mpsc::channel::<String>();
    let (dispatch_tx, dispatch_rx) = std::sync::mpsc::channel::<serde_json::Value>();
    let addr = RT.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a loopback listener");
        let addr = listener.local_addr().expect("a listener address");
        tokio::spawn(async move {
            while let Ok((tcp, _)) = listener.accept().await {
                let tags_tx = tags_tx.clone();
                let dispatch_tx = dispatch_tx.clone();
                tokio::spawn(async move {
                    let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await else {
                        return;
                    };
                    while let Some(Ok(Message::Text(text))) = ws.next().await {
                        for frame in conn_ws::decode_client_message(&text).unwrap_or_default() {
                            if let conn_ws::FromClient::Request(req) = frame {
                                if req.tag == "orchestration.dispatchCommand" {
                                    let _ = dispatch_tx.send(req.payload);
                                    let reply = conn_ws::FromServer::Exit {
                                        request_id: req.id,
                                        exit: conn_ws::Exit::success(
                                            serde_json::json!({"sequence": 1}),
                                        ),
                                    };
                                    ws.send(Message::Text(
                                        conn_ws::encode_server_frame(&reply).into(),
                                    ))
                                    .await
                                    .expect("answer the command");
                                }
                                let _ = tags_tx.send(req.tag);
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
        tags_rx,
        dispatch_rx,
    )
}

#[gpui_kit::test]
async fn a_drag_and_the_menu_send_queued_run_reorder_to_the_server_in_that_order(
    cx: &mut TestAppContext,
) {
    cx.executor().allow_parking();
    let (http_base_url, tags, dispatched) = spawn_dispatch_server();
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
    while tags
        .recv_timeout(Duration::from_secs(5))
        .expect("a request from the app")
        != "subscribeServerConfig"
    {}
    cx.update(|cx| {
        app.update(cx, |app, cx| {
            app.set_shell(kitchen_sink_shell(), cx);
            app.set_thread_for_test(
                "thread-selected".to_owned(),
                working_thread_with_queue(&["first in line", "second in line", "third in line"]),
                cx,
            );
        })
    });
    settle_timeline(cx, window);

    // Drag the first message onto the middle of the third (the top row): to the end.
    open_pile(cx, window);
    cx.update_window(window, |_, window, cx| {
        window.render_frame(cx);
        window.drag_to("chat-queue-row-0-q-1", "chat-queue-row-2-q-3", cx);
    })
    .expect("mounted window");
    settle_timeline(cx, window);
    // Then `Move down` on the last message (now `run-q-1`, the top row): before `run-q-3`.
    click(cx, window, "chat-queue-more-2-q-1");
    click(cx, window, "chat-queue-menu-2");

    let mut commands = Vec::new();
    while commands.len() < 2 {
        cx.run_until_parked();
        match dispatched.recv_timeout(Duration::from_millis(50)) {
            Ok(command) => commands.push(command),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(err) => panic!("the server stopped hearing commands: {err}"),
        }
    }
    let wire: Vec<(String, String, Option<String>)> = commands
        .iter()
        .map(|command| {
            assert_eq!(command["type"], "queued-run.reorder");
            assert_eq!(command["threadId"], "thread-selected");
            (
                command["type"].as_str().unwrap_or_default().to_owned(),
                command["runId"].as_str().unwrap_or_default().to_owned(),
                command["beforeRunId"].as_str().map(str::to_owned),
            )
        })
        .collect();
    assert_eq!(
        wire,
        vec![
            ("queued-run.reorder".to_owned(), "run-q-1".to_owned(), None),
            (
                "queued-run.reorder".to_owned(),
                "run-q-1".to_owned(),
                Some("run-q-3".to_owned())
            ),
        ],
        "the server gets the moves in the order they were made, each naming the run it goes before"
    );
}

/// A press and drag on a queued row is the tray's: it arms no transcript selection drag, and the
/// row drag still reorders.
#[gpui_kit::test]
fn a_row_drag_in_the_tray_is_not_a_transcript_selection(cx: &mut TestAppContext) {
    use gpui_kit::test::TestEventExt as _;
    let mounted = mount_with_queue(cx, &["first in line", "second in line", "third in line"]);
    open_pile(cx, mounted.window);
    let (from, to) = cx
        .update_window(mounted.window, |_, window, cx| {
            window.render_frame(cx);
            (
                window.find("chat-queue-row-0-q-1").bounds().center(),
                window.find("chat-queue-row-2-q-3").bounds().center(),
            )
        })
        .expect("mounted window");
    cx.update_window(mounted.window, |_, window, cx| {
        window.pointer_move(from, None, cx);
        window.pointer_down(from, gpui_kit::MouseButton::Left, cx);
        window.pointer_move(
            point(from.x + px(4.0), from.y + px(6.0)),
            Some(gpui_kit::MouseButton::Left),
            cx,
        );
    })
    .expect("mounted window");
    assert!(
        !mounted
            .chat
            .read_with(cx, |chat, _| chat.selection_drag_active_for_test()),
        "a press on the tray is the tray's"
    );
    cx.update_window(mounted.window, |_, window, cx| {
        window.pointer_move(to, Some(gpui_kit::MouseButton::Left), cx);
        window.pointer_up(to, gpui_kit::MouseButton::Left, cx);
    })
    .expect("mounted window");
    settle_timeline(cx, mounted.window);
    assert_eq!(
        mounted.take_events(),
        vec![reorder("run-q-1", None)],
        "the row drag still reorders"
    );
}
