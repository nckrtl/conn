//! The root view's big, stable regions (the sidebar and the thread header) as cached views.
//!
//! GPUI re-renders a view and every ancestor when the view notifies. Every view sits under
//! `ConnApp`, so a frame of the chat's shimmer used to rebuild the whole window: the sidebar's
//! lists and rows, the header, the panels. A cached region keeps last frame's layout and paint
//! and rebuilds only when its own entity is notified.
//!
//! A region renders through `ConnApp` (`app.update`), so its elements, listeners and state stay
//! where they were. It is notified:
//! - when `ConnApp` notifies: a region observes it, as everything it draws is `ConnApp`'s state;
//! - when a view drawn inside it notifies (the search and rename inputs), as GPUI dirties every
//!   ancestor view of a notified one;
//! - by the window: focus, activation, resize and appearance changes refresh every view.
//!
//! What a region reads from another entity that notifies only itself would not reach it; the
//! sidebar's one such input, the chat's model picker, is checked each frame in
//! [`ConnApp::sync_sidebar_inputs`].

use gpui_kit::{
    AnyElement, AppContext as _, Context, Entity, IntoElement, Render, StyleRefinement,
    Styled as _, Subscription, WeakEntity, Window, div, px,
};

use super::ConnApp;
use crate::turning::{TurningHost, TurningSlots};
use conn_ui::overlay::Covers;

/// Which slice of the root a [`ShellRegion`] draws.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RegionKind {
    /// The workspace rail and the thread sidebar.
    Sidebar,
    /// The thread header above the chat card.
    Header,
}

/// A cached slice of the root view; see the module docs.
pub(crate) struct ShellRegion {
    app: WeakEntity<ConnApp>,
    kind: RegionKind,
    /// The overlays it draws, kept while its frame is reused (`conn_ui::overlay`).
    covers: Covers,
    _app_notified: Subscription,
}

impl std::fmt::Debug for ShellRegion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShellRegion")
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

impl ShellRegion {
    pub(crate) fn new(
        app: &Entity<ConnApp>,
        kind: RegionKind,
        covers: Covers,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        Self {
            app: app.downgrade(),
            kind,
            covers,
            _app_notified: cx.observe(app, |_, _, cx| cx.notify()),
        }
    }
}

impl Render for ShellRegion {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let kind = self.kind;
        self.covers.begin();
        conn_ui::overlay::scoped(&self.covers, || {
            self.app
                .update(cx, |app, cx| match kind {
                    RegionKind::Sidebar => app.render_sidebar_region(window, cx),
                    RegionKind::Header => app.render_header_region(cx),
                })
                .unwrap_or_else(|_| div().into_any_element())
        })
    }
}

/// The root's regions, created with it.
pub(crate) struct ShellRegions {
    pub(crate) sidebar: Entity<ShellRegion>,
    pub(crate) header: Entity<ShellRegion>,
    /// The window's turning glyphs (`crate::turning`), drawn after every region.
    pub(crate) turning: Entity<TurningHost>,
    /// Where the sidebar's turning badges are.
    pub(crate) sidebar_badges: TurningSlots,
    /// Where the chat's goal tray turns its Checking glyph.
    pub(crate) goal_glyph: TurningSlots,
}

impl ShellRegions {
    pub(crate) fn new(window: &mut Window, cx: &mut Context<'_, ConnApp>) -> Self {
        let app = cx.entity();
        let (sidebar_covers, header_covers) = (Covers::default(), Covers::default());
        let turning = cx.new(|cx| TurningHost::new(window, cx));
        let (sidebar_badges, goal_glyph) = turning.update(cx, |host, _| {
            host.watch(sidebar_covers.clone());
            host.watch(header_covers.clone());
            (host.slots(), host.slots())
        });
        Self {
            sidebar: cx.new(|cx| ShellRegion::new(&app, RegionKind::Sidebar, sidebar_covers, cx)),
            header: cx.new(|cx| ShellRegion::new(&app, RegionKind::Header, header_covers, cx)),
            turning,
            sidebar_badges,
            goal_glyph,
        }
    }
}

/// The sidebar region at `width` (rail and sidebar), as tall as the window.
pub(crate) fn sidebar_region(region: &Entity<ShellRegion>, width: f32) -> AnyElement {
    let mut style = StyleRefinement::default().h_full().flex_shrink_0();
    style = style.w(px(width));
    region.clone().cached(style).into_any_element()
}

/// The header region: the chat column's width, `height` tall.
pub(crate) fn header_region(region: &Entity<ShellRegion>, height: f32) -> AnyElement {
    let style = StyleRefinement::default()
        .w_full()
        .h(px(height))
        .flex_shrink_0();
    region.clone().cached(style).into_any_element()
}

impl ConnApp {
    /// Notifies the sidebar region on the next frame when an input it draws from, that does not
    /// notify `ConnApp`, changed since it last drew: whether the rows wear their jump numbers,
    /// which the chat's model picker turns off. Runs as the root renders, every frame.
    pub(super) fn sync_sidebar_inputs(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if !self.layout.sidebar_open
            || self.jump_hints_visible(window, cx) == self.sidebar_jump_hints_shown
        {
            return;
        }
        let sidebar = self.regions.sidebar.downgrade();
        window.on_next_frame(move |_, cx| {
            let _ = sidebar.update(cx, |_, cx| cx.notify());
        });
    }
}

#[cfg(all(target_os = "macos", feature = "badge-bench"))]
impl ConnApp {
    /// Bench: selects a still thread with an empty, loaded timeline (no spinner on screen).
    pub(crate) fn select_bench_thread(&mut self, cx: &mut Context<'_, Self>) {
        let id = "thread-row-0".to_owned();
        let mut thread = conn_state::ThreadState::new(&id);
        thread.synchronized = true;
        self.insert_local_thread(id.clone(), thread);
        self.layout.selected_thread_id = Some(id.clone());
        if let Some(shell_thread) = self.shell.find_thread(&id) {
            self.layout.selected_project_id = Some(shell_thread.project_id.clone());
        }
        self.sync_chat(cx);
        cx.notify();
    }

    /// Bench: whether the sidebar is open.
    pub(crate) fn sidebar_open_for_bench(&self) -> bool {
        self.layout.sidebar_open
    }

    /// Bench: the glyphs turn in the bench's window, which is never activated.
    pub(crate) fn turning_ignores_focus(&mut self, cx: &mut Context<'_, Self>) {
        self.regions
            .turning
            .update(cx, |host, _| host.ignore_focus());
    }
}
