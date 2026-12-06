//! Test-only accessors and helpers for [`ChatView`].

use std::rc::Rc;

use gpui_kit::{Context, Entity};

use super::composer::Composer;
use super::{ChatView, PendingSendRow, image_store, thread_links};

impl ChatView {
    /// Test helper: keeps attachment bytes in `store` from now on.
    pub(crate) fn set_image_store_for_test(&mut self, store: image_store::ImageStore) {
        self.image_store = store;
    }

    /// Test helper: drops every decoded thumbnail, as a restart does.
    pub(crate) fn drop_thumbs_for_test(&mut self, cx: &mut Context<'_, Self>) {
        self.cancel_thumb_loads(cx);
        for image in self.attachment_thumbs.get_mut().clear() {
            image.release(cx);
        }
    }

    /// Test helper: the environment the chat keys attachments by.
    pub(crate) fn environment_key_for_test(&self) -> Option<String> {
        self.environment_key.clone()
    }

    /// Test helper: gallery tiles that painted a picture in the last render.
    pub(crate) fn ready_tiles_for_test(&self) -> usize {
        self.ready_tiles.get()
    }

    /// Test helper: the goal strip above the composer, if shown.
    pub(crate) fn goal_banner_for_test(&self) -> Option<super::GoalBanner> {
        self.goal.banner().cloned()
    }

    /// Test helper: whether the goal tray's last render asked its glyph to turn.
    pub(crate) fn goal_glyph_turning_for_test(&self) -> bool {
        self.goal_glyph_turning.get()
    }

    /// Test helper: the annotation strip above the composer, if shown.
    pub(crate) fn annotation_banner_for_test(&self) -> Option<super::AnnotationBanner> {
        self.annotation_banner.clone()
    }

    /// The neutral notice above the composer (`set_notice`), as shown on the open thread.
    pub(crate) fn notice_for_test(&self) -> Option<&str> {
        self.visible_notice()
    }

    /// Returns the active error banner text for headless GPUI tests.
    #[must_use]
    pub(crate) fn error_for_test(&self) -> Option<String> {
        self.error_banner.clone()
    }

    /// Whether a left press armed the transcript's selection drag (and its edge auto-scroll).
    pub(crate) fn selection_drag_active_for_test(&self) -> bool {
        self.selection_drag_active
    }

    /// The speed the selection's edge auto-scroll runs at, in pixels per tick, when it runs.
    pub(crate) fn selection_autoscroll_delta_for_test(&self) -> Option<f32> {
        self.selection_autoscroll_delta
    }

    /// Scrolls the timeline by `delta` pixels (negative scrolls up, toward older messages).
    pub(crate) fn scroll_timeline_by_for_test(&mut self, delta: f32, cx: &mut Context<'_, Self>) {
        self.list_state.scroll_by(gpui_kit::px(delta));
        cx.notify();
    }

    /// The timeline's scroll offset: zero at the top of its content, more negative further down.
    pub(crate) fn timeline_scroll_for_test(&self) -> gpui_kit::Point<gpui_kit::Pixels> {
        self.list_state.scroll_px_offset_for_scrollbar()
    }

    /// Returns the child composer entity for headless GPUI tests.
    pub(crate) fn composer_for_test(&self) -> Entity<Composer> {
        self.composer.clone()
    }

    /// The timeline rows drawn: with any, the view draws them, never the loader.
    pub(crate) fn timeline_rows_for_test(&self) -> usize {
        self.cache.items().len()
    }

    pub(crate) fn pending_sends_for_test(&self) -> Vec<PendingSendRow> {
        self.pending_sends.clone()
    }

    pub(crate) fn thread_directory_for_test(&self) -> Option<Rc<thread_links::ThreadDirectory>> {
        self.thread_directory.clone()
    }

    /// The driver the subagent card `id` shows its child running, as the last chat sync set it.
    pub(crate) fn subagent_driver_for_test(&self, id: &str) -> Option<String> {
        self.subagent_children.get(id)?.driver.clone()
    }
}

mod code_copy_tests {
    use gpui_kit::TestAppContext;
    use std::time::Duration;

    #[gpui_kit::test]
    fn copying_code_restarts_only_that_blocks_feedback(cx: &mut TestAppContext) {
        let (_, app) = crate::ui_tests::mount_app(cx);
        let chat = app.read_with(cx, |app, _| app.chat_for_test());
        let copy = |cx: &mut TestAppContext, key: &str| {
            chat.update(cx, |chat, cx| chat.mark_code_copied(key.to_owned(), cx));
            cx.run_until_parked();
        };
        let copied = |cx: &mut TestAppContext, key: &str| {
            chat.read_with(cx, |chat, _| chat.copied_code_blocks.contains_key(key))
        };
        let advance = |cx: &mut TestAppContext, ms| {
            cx.executor().advance_clock(Duration::from_millis(ms));
            cx.run_until_parked();
        };
        copy(cx, "a");
        copy(cx, "b");
        advance(cx, 900);
        copy(cx, "a");
        advance(cx, 300);
        assert!(copied(cx, "a"));
        assert!(!copied(cx, "b"));
        advance(cx, 899);
        assert!(copied(cx, "a"));
        advance(cx, 1);
        assert!(!copied(cx, "a"));
    }
}
