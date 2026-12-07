//! The queued-message pile above the composer.
//!
//! Messages sent while a turn runs wait in the thread's queue. They are not timeline items: they
//! sit in a rounded tray, inset from the composer card's sides, whose bottom edge tucks behind the
//! card: a card peeking out from behind the prompt box. Each row is one queued message, bottom
//! to top in the order the server sends them, so the first in line sits right above the
//! composer. A row has `Steer` (send it into the running turn now), a trash button, and a `…`
//! menu (`Edit`, `Move up`, `Move down`). Any row drags up or down to change its place.
//!
//! An annotation pinned in the thread's Browser or Device panel is a queued message too: the
//! same row, size and actions in the same order, with the `comment-text` icon and its comment as
//! the text. Its trash button removes the annotation (`annotations.remove`) and `Edit` changes the
//! comment (`annotations.update`). It leaves the pile when its run starts.
//!
//! Like the question and approval deck, the pile shows only the first in line. One or two cards
//! peek out behind it for the rest. Hovering the pile, an open `…` menu, an edit in progress or a
//! drag opens it upward over the thread, in whole rows; the composer never moves.
//!
//! The queue itself is server state: `Steer`, remove, edit and reorder are the existing
//! `queued-message.promote-to-steer` / `queued-run.start`, `queued-run.cancel`, `queued-run.edit`
//! and `queued-run.reorder` commands. The tray only draws it and emits [`ChatEvent`]s.

use std::time::{Duration, Instant};

use conn_theme::Tokens;
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, DragMoveEvent, FocusHandle, Hsla,
    InteractiveElement as _, IntoElement as _, KeyDownEvent, MouseButton, MouseDownEvent,
    ParentElement as _, Pixels, Point, Render, ScrollHandle, SharedString,
    StatefulInteractiveElement as _, Styled as _, Window, anchored, div, px,
};

use super::{ChatEvent, ChatView, icons};
use crate::a11y::ConnA11yExt as _;
use crate::panels::chrome::ConnTooltipExt as _;
use crate::sidebar::thread_menu::{
    MENU_DISABLED_OPACITY, MENU_FONT_PX, MENU_LINE_PX, MENU_ROW_HEIGHT_PX, MENU_ROW_RADIUS_PX,
    MenuHighlight, menu_surface,
};
use crate::theme::{hsla, hsla_alpha};

/// Height of one queued message row: the band between two hairlines. The top row's band runs
/// from the tray's top border, and the bottom row's down to the composer's top edge, so every band
/// is this tall.
pub(super) const ROW_HEIGHT_PX: f32 = 30.0;
/// The hairline between two rows, and the tray's border, are this thick.
const LINE_PX: f32 = 1.0;
/// The open pile shows this many whole rows, then scrolls. No half row sits against the composer.
pub(super) const MAX_OPEN_ROWS: usize = 8;
/// How far each card behind the first in line peeks out above the one in front of it.
pub(super) const PEEK_PX: f32 = 6.0;
/// How much narrower, on each side, each card behind is than the one in front of it.
pub(super) const PEEK_INSET_STEP_PX: f32 = 8.0;
/// At most this many cards peek out behind the first in line.
const MAX_PEEK_CARDS: usize = 2;
/// How far the tray's bottom edge runs behind the composer card. It covers the composer's
/// rounded top corners, so the tray's sides carry on down behind them.
const TUCK_PX: f32 = 16.0;
/// How far the tray's left and right edges sit inside the composer's. Clear of the composer's
/// 16px corner curve, so the tucked part never shows past it.
pub(super) const TRAY_INSET_PX: f32 = 20.0;
/// Corner radius of the tray: the composer's.
const TRAY_RADIUS_PX: f32 = 16.0;
/// How far from the composer's fill toward the border colour the light tray's fill sits.
const LIGHT_FILL_MIX: f32 = 0.75;
/// How much of the composer's fill the dark tray keeps. The rest is the page background, so the
/// tray is a little darker than the composer and reads as set back behind it.
const DARK_FILL_COMPOSER_SHARE: f32 = 0.86;
/// Text opacity of a queued message's preview: dimmer than the composer's text.
const ROW_TEXT_ALPHA: f32 = 0.7;
/// A row's content starts this far in from the tray's inner left edge.
const ROW_PAD_LEFT_PX: f32 = 12.0;
/// A row's buttons end this far in from the tray's inner right edge.
pub(super) const ROW_PAD_RIGHT_PX: f32 = 6.0;
/// Steer, trash and `…` are square buttons of this size, centred in the row's band.
pub(super) const ICON_BUTTON_PX: f32 = 24.0;
/// The icon buttons' hover box is concentric with the tray's corner: the tray's radius less the
/// button's inset from the tray's outer edge on the tighter axis (the border and the space above
/// the button in its band), as in the model picker's rail tiles. The `…` button of the top row
/// sits in the tray's top-right corner, so its box follows that curve.
pub(super) const ICON_BUTTON_RADIUS_PX: f32 =
    TRAY_RADIUS_PX - (LINE_PX + min_f32(ROW_PAD_RIGHT_PX, (ROW_HEIGHT_PX - ICON_BUTTON_PX) / 2.0));
/// How far a row's text sits above its line box's centre. The line box centres in the band, but
/// its glyphs (cap height down to the descenders) sit low in it: without this, the space below
/// the text is 3px smaller than the space above it. The icons centre on their own.
pub(super) const TEXT_RAISE_PX: f32 = 1.5;
/// How far from the composer's fill toward the foreground a hovered row's fill sits: a clearly
/// lighter row (Nick, 2026-12-06, design lab).
const LIGHT_ROW_HOVER_LIFT: f32 = 0.06;
const DARK_ROW_HOVER_LIFT: f32 = 0.08;
/// The open pile's shadow over the thread: black at this opacity, cast upward.
const DARK_OPEN_SHADOW_ALPHA: f32 = 0.45;
const LIGHT_OPEN_SHADOW_ALPHA: f32 = 0.14;
/// How far from the composer's fill toward the foreground a hovered button's fill sits: a step
/// above the hovered row, so the button reads as raised (Nick, 2026-12-06, design lab).
const LIGHT_BUTTON_HOVER_LIFT: f32 = 0.12;
const DARK_BUTTON_HOVER_LIFT: f32 = 0.14;
/// An optimistic order the server has not confirmed is dropped after this long.
const ORDER_OVERRIDE_TTL: Duration = Duration::from_secs(5);

const fn min_f32(a: f32, b: f32) -> f32 {
    if a < b { a } else { b }
}

/// The tallest the open pile's rows area gets before it scrolls: whole rows and the hairlines
/// between them.
pub(super) const fn rows_max_height_px() -> f32 {
    (ROW_HEIGHT_PX + LINE_PX) * MAX_OPEN_ROWS as f32 - LINE_PX
}

/// The closed tray's height: its top border, one row, and the tucked part with its bottom border.
const CLOSED_TRAY_HEIGHT_PX: f32 = LINE_PX + ROW_HEIGHT_PX + TUCK_PX;

/// How many cards peek out behind the first in line, for `items` queued and sending messages.
#[must_use]
pub(super) fn peek_cards(items: usize) -> usize {
    items.saturating_sub(1).min(MAX_PEEK_CARDS)
}

// ---------------------------------------------------------------------------------------------
// Reordering: which run a moved row goes before.
// ---------------------------------------------------------------------------------------------

/// Where moving the row at `from` to `slot` puts it, as the `beforeRunId` of `queued-run.reorder`.
///
/// `slot` is a gap between rows in send order: `0` is before the first message (below it, by the
/// composer) and `run_ids.len()` is after the last (above the top row).
/// Returns `None` when the move changes nothing (the row's own gaps, or a gap that is not there),
/// `Some(None)` to send the row to the end of the queue, and `Some(Some(id))` to put it right
/// before that run.
#[must_use]
pub(super) fn reorder_target<'a>(
    run_ids: &[&'a str],
    from: usize,
    slot: usize,
) -> Option<Option<&'a str>> {
    if from >= run_ids.len() || slot > run_ids.len() || slot == from || slot == from + 1 {
        return None;
    }
    Some(run_ids.get(slot).copied())
}

/// The queue order after moving the row at `from` into `slot` (see [`reorder_target`]).
#[must_use]
fn moved_order(run_ids: &[&str], from: usize, slot: usize) -> Vec<String> {
    let mut order: Vec<String> = run_ids.iter().map(|id| (*id).to_owned()).collect();
    if from >= order.len() || slot > order.len() {
        return order;
    }
    let moving = order.remove(from);
    order.insert(if slot > from { slot - 1 } else { slot }, moving);
    order
}

/// The gap a `Move up` (`-1`) or `Move down` (`1`) sends the row at `index` to, or `None` at the
/// ends of the queue.
#[must_use]
pub(super) fn step_slot(index: usize, total: usize, step: i8) -> Option<usize> {
    match step {
        s if s < 0 && index > 0 => Some(index - 1),
        s if s > 0 && index + 1 < total => Some(index + 2),
        _ => None,
    }
}

/// A row's one-line text: whitespace folded, or a stand-in when it only carries attachments.
#[must_use]
fn preview_text(text: &str, attachment_count: usize) -> String {
    let folded: String = text
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(300)
        .collect();
    if !folded.is_empty() {
        return folded;
    }
    match attachment_count {
        0 => "Queued message".to_owned(),
        1 => "1 attachment".to_owned(),
        n => format!("{n} attachments"),
    }
}

// ---------------------------------------------------------------------------------------------
// The `…` menu.
// ---------------------------------------------------------------------------------------------

/// A row of a queued message's `…` menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum QueueMenuAction {
    Edit,
    MoveUp,
    MoveDown,
}

impl QueueMenuAction {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Edit => "Edit",
            Self::MoveUp => "Move up",
            Self::MoveDown => "Move down",
        }
    }

    /// The step in send order a move takes: up the pile is later in line, down is earlier.
    fn step(self) -> i8 {
        match self {
            Self::Edit => 0,
            Self::MoveUp => 1,
            Self::MoveDown => -1,
        }
    }

    fn ax_id(self) -> &'static str {
        match self {
            Self::Edit => "chat.queue.menu.edit",
            Self::MoveUp => "chat.queue.menu.move-up",
            Self::MoveDown => "chat.queue.menu.move-down",
        }
    }
}

/// The menu rows of the message at `index` of `total`, each with whether it can run. Later
/// messages sit higher in the pile, so `Move up` sends a message one step later in line and is off
/// for the last message (the top row); `Move down` sends it one step earlier and is off for the
/// first (the row by the composer).
#[must_use]
pub(super) fn menu_actions(index: usize, total: usize) -> [(QueueMenuAction, bool); 3] {
    [
        (QueueMenuAction::Edit, true),
        (
            QueueMenuAction::MoveUp,
            step_slot(index, total, QueueMenuAction::MoveUp.step()).is_some(),
        ),
        (
            QueueMenuAction::MoveDown,
            step_slot(index, total, QueueMenuAction::MoveDown.step()).is_some(),
        ),
    ]
}

/// The open `…` menu of one queued message.
pub(super) struct QueueMenu {
    run_id: String,
    position: Point<Pixels>,
    cursor: Option<usize>,
    /// What had the keyboard when the menu opened; it gets it back when the menu closes.
    return_focus: Option<FocusHandle>,
    /// The menu takes the keyboard on its first paint.
    focus_pending: bool,
}

/// Moves the highlight one enabled row down (`forward`) or up, wrapping at the ends.
#[must_use]
fn step_cursor(cursor: Option<usize>, enabled: &[bool], forward: bool) -> Option<usize> {
    let len = enabled.len();
    let mut at = cursor;
    for _ in 0..len {
        at = Some(match (at, forward) {
            (None, true) => 0,
            (None, false) => len - 1,
            (Some(i), true) => (i + 1) % len,
            (Some(i), false) => (i + len - 1) % len,
        });
        if at.is_some_and(|i| enabled[i]) {
            return at;
        }
    }
    cursor
}

// ---------------------------------------------------------------------------------------------
// State.
// ---------------------------------------------------------------------------------------------

/// An order shown at once after a reorder, until the server's own order arrives.
struct OrderOverride {
    run_ids: Vec<String>,
    at: Instant,
}

/// What the tray remembers between frames.
pub(super) struct QueueState {
    menu: Option<QueueMenu>,
    /// The run being dragged, while a drag is over the tray.
    dragging: Option<String>,
    /// The gap the drag would drop into (see [`reorder_target`]).
    drop_slot: Option<usize>,
    order_override: Option<OrderOverride>,
    /// The row under the pointer, by timeline entry id.
    hovered: Option<String>,
    /// The pointer is over the tray (open or closed).
    tray_hovered: bool,
    /// The pointer is over the pile's closed footprint, peeking cards included.
    pile_hovered: bool,
    scroll: ScrollHandle,
}

impl QueueState {
    pub(super) fn new() -> Self {
        Self {
            menu: None,
            dragging: None,
            drop_slot: None,
            order_override: None,
            hovered: None,
            tray_hovered: false,
            pile_hovered: false,
            scroll: ScrollHandle::new(),
        }
    }

    /// Whether the `…` menu is open.
    pub(super) fn has_open_menu(&self) -> bool {
        self.menu.is_some()
    }

    /// Forgets where the pointer was: the pile it hovered is gone (the queue emptied, or the
    /// thread changed). With no tray drawn, no hover event would clear these, and the next
    /// queued message would open the pile on its own.
    pub(super) fn forget_pointer(&mut self) {
        self.tray_hovered = false;
        self.pile_hovered = false;
        self.hovered = None;
        self.drop_slot = None;
    }
}

/// What a drag carries: the queued run it moves.
#[derive(Clone)]
struct QueueDrag {
    run_id: String,
    label: SharedString,
    icon: &'static str,
    colors: DragColors,
}

#[derive(Clone, Copy)]
struct DragColors {
    fg: Hsla,
    muted: Hsla,
    bg: Hsla,
    border: Hsla,
}

/// The row that follows the pointer while it drags: the row, lifted by a shadow.
struct QueueDragPreview {
    drag: QueueDrag,
}

impl Render for QueueDragPreview {
    fn render(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<'_, Self>,
    ) -> impl gpui_kit::IntoElement {
        let colors = self.drag.colors;
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .h(px(ROW_HEIGHT_PX))
            .max_w(px(420.0))
            .px(px(10.0))
            .rounded(px(10.0))
            .bg(colors.bg)
            .border_1()
            .border_color(colors.border)
            .shadow(vec![gpui_kit::BoxShadow {
                color: gpui_kit::hsla(0.0, 0.0, 0.0, 0.28),
                offset: gpui_kit::point(px(0.0), px(6.0)),
                blur_radius: px(16.0),
                spread_radius: px(0.0),
                inset: false,
            }])
            .text_size(px(13.0))
            .line_height(px(18.0))
            .text_color(colors.fg)
            .child(icons::icon(self.drag.icon, 14.0, colors.muted))
            .child(div().min_w_0().truncate().child(self.drag.label.clone()))
    }
}

/// One band of the pile, with its index in send order among its kind.
#[derive(Clone, Copy)]
enum Band<'a> {
    Queued(usize, &'a QueueRow),
    Pending(usize, &'a PendingSendRow),
}

/// One queued message or annotation as the tray draws it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct QueueRow {
    /// The timeline entry id.
    pub(super) id: String,
    /// The queued run the queue commands name. Empty for a placeholder the server has not
    /// confirmed yet, which only shows.
    pub(super) run_id: String,
    pub(super) preview: String,
    /// An annotation's run: its comment is the text.
    pub(super) annotation: bool,
}

impl QueueRow {
    fn icon(&self) -> &'static str {
        if self.annotation {
            icons::COMMENT_TEXT
        } else {
            icons::REPLY_INDENT
        }
    }

    /// What the row is, for its accessible label.
    fn noun(&self) -> &'static str {
        if self.annotation {
            "Annotation"
        } else {
            "Queued message"
        }
    }
}

/// A message on its way to the server, as the tray shows it below the queued ones.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PendingSendRow {
    /// The app's id for the send.
    pub(crate) id: u64,
    pub(crate) preview: String,
    /// The thread's server is away: the message goes once it is back.
    pub(crate) waiting: bool,
}

impl PendingSendRow {
    #[must_use]
    pub(crate) fn new(id: u64, text: &str, attachment_count: usize, waiting: bool) -> Self {
        Self {
            id,
            preview: preview_text(text, attachment_count),
            waiting,
        }
    }

    /// What the row says about the send.
    #[must_use]
    pub(crate) fn status(&self) -> &'static str {
        if self.waiting {
            "Waiting for connection"
        } else {
            "Sending…"
        }
    }
}

/// The tray's fill as a colour: the composer's fill, a little darker so the two read apart in
/// light and dark themes.
#[must_use]
pub(super) fn tray_fill(tokens: &Tokens) -> conn_theme::Rgba {
    let composer = super::composer::composer_fill(tokens);
    let (toward, amount) = match tokens.appearance {
        // The light theme's surfaces are all within a few percent of white, so the page does not
        // read apart from the composer's `card`. Toward the opaque `border` colour does.
        conn_theme::Appearance::Light => (tokens.border, LIGHT_FILL_MIX),
        // Dark: mostly the composer's fill, a little of the page behind it. The page has to be
        // opaque for this to darken, so the mix ignores any alpha on either colour.
        conn_theme::Appearance::Dark => (tokens.background, 1.0 - DARK_FILL_COMPOSER_SHARE),
    };
    mix(composer, toward, amount)
}

/// `from` moved `amount` of the way to `to`, opaque.
fn mix(from: conn_theme::Rgba, to: conn_theme::Rgba, amount: f32) -> conn_theme::Rgba {
    conn_theme::Rgba {
        r: from.r + (to.r - from.r) * amount,
        g: from.g + (to.g - from.g) * amount,
        b: from.b + (to.b - from.b) * amount,
        a: 1.0,
    }
}

/// A hovered row's fill: the composer's fill with a little of the foreground, so the row reads
/// clearly lighter than the tray around it.
#[must_use]
pub(super) fn row_hover_fill(tokens: &Tokens) -> conn_theme::Rgba {
    let amount = match tokens.appearance {
        conn_theme::Appearance::Light => LIGHT_ROW_HOVER_LIFT,
        conn_theme::Appearance::Dark => DARK_ROW_HOVER_LIFT,
    };
    mix(
        super::composer::composer_fill(tokens),
        tokens.foreground,
        amount,
    )
}

/// The icon buttons' hover, pressed and menu-open fill: the composer's fill with more of the
/// foreground than a hovered row, so the button sits lighter than the row it is on.
#[must_use]
pub(super) fn button_hover_fill(tokens: &Tokens) -> conn_theme::Rgba {
    let amount = match tokens.appearance {
        conn_theme::Appearance::Light => LIGHT_BUTTON_HOVER_LIFT,
        conn_theme::Appearance::Dark => DARK_BUTTON_HOVER_LIFT,
    };
    mix(
        super::composer::composer_fill(tokens),
        tokens.foreground,
        amount,
    )
}

/// The tray's surface colours: the fill, and the border it shares with the composer.
#[must_use]
pub(super) fn tray_surface_colors(tokens: &Tokens) -> (Hsla, Hsla) {
    (hsla(tray_fill(tokens)), hsla(tokens.shell_inner_border))
}

impl ChatView {
    /// The queued messages in the order the tray shows them: the server's, unless a reorder the
    /// server has not echoed yet is showing.
    pub(super) fn queue_rows(&self) -> Vec<QueueRow> {
        let mut rows: Vec<QueueRow> = self
            .cache
            .queued_runs()
            .map(|queued| match self.queued_annotations.get(queued.run_id) {
                Some(comment) => QueueRow {
                    id: queued.id.to_owned(),
                    run_id: queued.run_id.to_owned(),
                    preview: preview_text(comment, 0),
                    annotation: true,
                },
                None => QueueRow {
                    id: queued.id.to_owned(),
                    run_id: queued.run_id.to_owned(),
                    preview: preview_text(queued.text, queued.attachment_count),
                    annotation: false,
                },
            })
            .collect();
        if let Some(over) = self
            .queue
            .order_override
            .as_ref()
            .filter(|over| over.at.elapsed() < ORDER_OVERRIDE_TTL)
        {
            let same_runs = rows.len() == over.run_ids.len()
                && rows.iter().all(|row| over.run_ids.contains(&row.run_id));
            if same_runs {
                rows.sort_by_key(|row| over.run_ids.iter().position(|id| *id == row.run_id));
            }
        }
        rows
    }

    /// Drops what the tray remembers about a finished sync: an optimistic order the server's order
    /// has caught up with (or that no longer fits the queue), and a drag that ended.
    pub(super) fn reconcile_queue_state(&mut self, cx: &mut Context<'_, Self>) {
        if let Some(over) = &self.queue.order_override {
            let current: Vec<&str> = self
                .cache
                .queued_runs()
                .map(|queued| queued.run_id)
                .collect();
            let caught_up = current
                .iter()
                .copied()
                .eq(over.run_ids.iter().map(String::as_str));
            let same_runs = current.len() == over.run_ids.len()
                && current
                    .iter()
                    .all(|run| over.run_ids.iter().any(|id| id == run));
            if caught_up || !same_runs || over.at.elapsed() >= ORDER_OVERRIDE_TTL {
                self.queue.order_override = None;
                cx.notify();
            }
        }
        let still_queued = |run: &String| self.cache.queued_runs().any(|q| q.run_id == run);
        if self
            .queue
            .menu
            .as_ref()
            .is_some_and(|m| !still_queued(&m.run_id))
        {
            self.queue.menu = None;
            cx.notify();
        }
    }

    /// Forgets a drag that ended without a drop on a row (GPUI sends no event for that). The
    /// pointer left the rows, so the pile folds until it is hovered again. With nothing queued
    /// or sending, there is no pile, so the pointer state it had goes too.
    pub(super) fn clear_stale_queue_drag(&mut self, cx: &App) {
        if self.cache.queued_runs().next().is_none() && self.pending_sends.is_empty() {
            self.queue.forget_pointer();
        }
        if (self.queue.dragging.is_some() || self.queue.drop_slot.is_some())
            && !cx.has_active_drag()
        {
            self.queue.dragging = None;
            self.queue.drop_slot = None;
            self.queue.tray_hovered = false;
            self.queue.pile_hovered = false;
        }
    }

    /// A reorder failed: show the server's order again.
    pub(crate) fn queue_reorder_failed(&mut self, cx: &mut Context<'_, Self>) {
        if self.queue.order_override.take().is_some() {
            cx.notify();
        }
    }

    /// Whether the pile is open over the thread: hovered, its `…` menu open, one of its messages
    /// in the composer for editing, or a row being dragged.
    pub(super) fn queue_pile_open(&self) -> bool {
        self.queue.tray_hovered
            || self.queue.pile_hovered
            || self.queue.menu.is_some()
            || self.queue.dragging.is_some()
            || self.editing_queued_run_id.is_some()
    }

    /// Whether the pile is open over the thread.
    #[cfg(test)]
    pub(crate) fn queue_pile_open_for_test(&self) -> bool {
        self.queue_pile_open()
    }

    /// Whether the queue tray is showing any message.
    #[cfg(test)]
    pub(crate) fn queue_tray_run_ids_for_test(&self) -> Vec<String> {
        self.queue_rows()
            .into_iter()
            .map(|row| row.run_id)
            .collect()
    }

    /// The queued run the composer is editing, if any.
    #[cfg(test)]
    pub(crate) fn editing_queued_run_id_for_test(&self) -> Option<String> {
        self.editing_queued_run_id.clone()
    }

    /// How many rows the timeline list holds.
    #[cfg(test)]
    pub(crate) fn timeline_item_count_for_test(&self) -> usize {
        self.cache.items().len()
    }

    /// How far the tray's rows scroll, at most, as a pixel distance (`0` when they all fit).
    #[cfg(test)]
    pub(crate) fn queue_tray_max_scroll_for_test(&self) -> f32 {
        f32::from(self.queue.scroll.max_offset().y).abs()
    }

    // ----- actions -------------------------------------------------------------------------

    /// The kind of each row the tray shows, by run id: whether it is an annotation.
    #[cfg(test)]
    pub(crate) fn queue_tray_annotation_runs_for_test(&self) -> Vec<(String, bool)> {
        self.queue_rows()
            .into_iter()
            .map(|row| (row.run_id, row.annotation))
            .collect()
    }

    /// `Edit`: loads the queued message, or an annotation's comment, into the composer.
    pub(super) fn edit_queued_run(
        &mut self,
        run_id: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(found) = self
            .cache
            .queued_runs()
            .find(|queued| queued.run_id == run_id)
            .map(|queued| queued.id.to_owned())
        else {
            return;
        };
        let Some((text, attachments)) = self.cache.rows().iter().find_map(|row| match &row.entry {
            conn_state::TimelineEntry::QueuedUser {
                run_id: row_run,
                text,
                attachments,
                ..
            } if row_run == run_id => Some((text.clone(), attachments.clone())),
            _ => None,
        }) else {
            return;
        };
        // An annotation edits its comment; the run's message is the server's prompt.
        let (text, attachments) = match self.queued_annotations.get(run_id) {
            Some(comment) => (comment.clone(), Vec::new()),
            None => (text, attachments),
        };
        self.begin_edit_queued(found, run_id.to_owned(), text, attachments, window, cx);
    }

    /// `Steer`: sends the queued message into the running turn now (or starts a turn with it when
    /// the thread is idle).
    fn steer_queued_run(&mut self, run_id: &str, cx: &mut Context<'_, Self>) {
        cx.emit(ChatEvent::PromoteQueuedMessage {
            run_id: run_id.to_owned(),
        });
    }

    /// The trash button: removes the queued message from the queue.
    fn remove_queued_run(&mut self, run_id: &str, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.editing_queued_run_id.as_deref() == Some(run_id) {
            self.cancel_edit_queued(window, cx);
        }
        cx.emit(ChatEvent::CancelQueuedMessage {
            run_id: run_id.to_owned(),
        });
    }

    /// Moves a queued message into the gap `slot` (see [`reorder_target`]): the order shows at
    /// once, and the server is asked to deliver it in that order.
    pub(super) fn reorder_queued_run(
        &mut self,
        run_id: &str,
        slot: usize,
        cx: &mut Context<'_, Self>,
    ) {
        let rows = self.queue_rows();
        let run_ids: Vec<&str> = rows.iter().map(|row| row.run_id.as_str()).collect();
        let Some(from) = run_ids.iter().position(|id| *id == run_id) else {
            return;
        };
        let Some(before) = reorder_target(&run_ids, from, slot) else {
            return;
        };
        // A message the server has not confirmed has no run to name.
        if run_id.is_empty() || before.is_some_and(str::is_empty) {
            return;
        }
        let order = moved_order(&run_ids, from, slot);
        let before_run_id = before.map(str::to_owned);
        self.queue.order_override = Some(OrderOverride {
            run_ids: order,
            at: Instant::now(),
        });
        cx.emit(ChatEvent::ReorderQueuedMessage {
            run_id: run_id.to_owned(),
            before_run_id,
        });
        cx.notify();
    }

    /// One step later (`1`) or earlier (`-1`) in send order: `Move up` / `Move down` on screen.
    pub(super) fn step_queued_run(&mut self, run_id: &str, step: i8, cx: &mut Context<'_, Self>) {
        let rows = self.queue_rows();
        let Some(index) = rows.iter().position(|row| row.run_id == run_id) else {
            return;
        };
        if let Some(slot) = step_slot(index, rows.len(), step) {
            self.reorder_queued_run(run_id, slot, cx);
        }
    }

    /// A row drag moved: the pile stays open while it lasts, and `slot` (when the pointer is over
    /// a row) is the gap it would drop into.
    fn note_queue_drag_over(
        &mut self,
        run_id: &str,
        slot: Option<usize>,
        cx: &mut Context<'_, Self>,
    ) {
        if self.queue.dragging.as_deref() != Some(run_id) {
            self.queue.dragging = Some(run_id.to_owned());
            cx.notify();
        }
        if slot.is_some() && self.queue.drop_slot != slot {
            self.queue.drop_slot = slot;
            cx.notify();
        }
    }

    /// The pointer entered or left the tray (`tray`) or the pile's closed footprint.
    ///
    /// GPUI reports every element as not hovered while a drag is active, so a row drag would fold
    /// the pile on its first move. A leave during a drag is ignored: the drop, or the end of a
    /// drag that missed the rows, settles the hover instead.
    fn note_queue_pile_hover(&mut self, tray: bool, hovered: bool, cx: &mut Context<'_, Self>) {
        if !hovered && cx.has_active_drag() {
            return;
        }
        let flag = if tray {
            &mut self.queue.tray_hovered
        } else {
            &mut self.queue.pile_hovered
        };
        if *flag != hovered {
            *flag = hovered;
            cx.notify();
        }
    }

    /// Marks the row with timeline entry id `id` as under the pointer, or not.
    pub(super) fn note_queue_row_hover(
        &mut self,
        id: &str,
        hovered: bool,
        cx: &mut Context<'_, Self>,
    ) {
        let next = if hovered {
            Some(id.to_owned())
        } else if self.queue.hovered.as_deref() == Some(id) {
            None
        } else {
            return;
        };
        if self.queue.hovered != next {
            self.queue.hovered = next;
            cx.notify();
        }
    }

    fn drop_queue_drag(&mut self, run_id: &str, cx: &mut Context<'_, Self>) {
        let slot = self.queue.drop_slot.take();
        self.queue.dragging = None;
        // The drop lands on a row, so the pointer is over the tray. GPUI reports no hover while a
        // drag is active, so say so here, or the pile would close until the pointer moves.
        self.queue.tray_hovered = true;
        match slot {
            Some(slot) => self.reorder_queued_run(run_id, slot, cx),
            None => cx.notify(),
        }
    }

    // ----- the `…` menu --------------------------------------------------------------------

    fn open_queue_menu(
        &mut self,
        run_id: String,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let return_focus = window.focused(cx);
        self.queue.menu = Some(QueueMenu {
            run_id,
            position,
            cursor: None,
            return_focus,
            focus_pending: true,
        });
        cx.notify();
    }

    pub(super) fn close_queue_menu(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if let Some(menu) = self.queue.menu.take() {
            if let Some(handle) = menu.return_focus {
                window.focus(&handle, cx);
            }
            cx.notify();
        }
    }

    /// The enabled flags of the open menu's rows.
    fn queue_menu_enabled(&self) -> Vec<bool> {
        let Some(menu) = &self.queue.menu else {
            return Vec::new();
        };
        let rows = self.queue_rows();
        let index = rows.iter().position(|row| row.run_id == menu.run_id);
        match index {
            Some(index) => menu_actions(index, rows.len())
                .iter()
                .map(|(_, enabled)| *enabled)
                .collect(),
            None => vec![false; 3],
        }
    }

    fn queue_menu_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let enabled = self.queue_menu_enabled();
        let Some(menu) = &mut self.queue.menu else {
            return;
        };
        match event.keystroke.key.as_str() {
            "down" | "up" => {
                menu.cursor = step_cursor(menu.cursor, &enabled, event.keystroke.key == "down");
                cx.notify();
            }
            "enter" | "space" => {
                if let Some(index) = menu.cursor
                    && enabled.get(index).copied().unwrap_or(false)
                {
                    let action = [
                        QueueMenuAction::Edit,
                        QueueMenuAction::MoveUp,
                        QueueMenuAction::MoveDown,
                    ][index];
                    self.run_queue_menu_action(action, window, cx);
                }
            }
            "escape" | "tab" => self.close_queue_menu(window, cx),
            _ => return,
        }
        cx.stop_propagation();
    }

    /// Runs the chosen row on the menu's message and closes the menu.
    pub(super) fn run_queue_menu_action(
        &mut self,
        action: QueueMenuAction,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(run_id) = self.queue.menu.as_ref().map(|menu| menu.run_id.clone()) else {
            return;
        };
        self.close_queue_menu(window, cx);
        match action {
            QueueMenuAction::Edit => self.edit_queued_run(&run_id, window, cx),
            QueueMenuAction::MoveUp | QueueMenuAction::MoveDown => {
                self.step_queued_run(&run_id, action.step(), cx);
            }
        }
    }

    /// The `…` menu, anchored at the pointer above everything else.
    pub(super) fn render_queue_menu(
        &mut self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Option<AnyElement> {
        self.queue.menu.as_ref()?;
        let rows = self.queue_rows();
        let (position, cursor, run_id, focus_pending) = {
            let menu = self.queue.menu.as_mut()?;
            let pending = std::mem::take(&mut menu.focus_pending);
            (menu.position, menu.cursor, menu.run_id.clone(), pending)
        };
        if focus_pending {
            window.focus(&self.link_menu_focus, cx);
        }
        let index = rows.iter().position(|row| row.run_id == run_id)?;
        let actions = menu_actions(index, rows.len());
        let tokens = self.tokens.clone();
        let highlight = MenuHighlight::new(&tokens);
        let fg = hsla(tokens.popover_foreground);
        let mut list = menu_surface(SharedString::from("chat-queue-menu"), &tokens)
            .a11y(
                gpui_kit::Role::Menu,
                "chat.queue.menu",
                "Queued message menu",
            )
            .track_focus(&self.link_menu_focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                this.queue_menu_key(event, window, cx);
            }))
            .on_mouse_down_out(
                cx.listener(|this, _, window, cx| this.close_queue_menu(window, cx)),
            );
        for (row_index, (action, enabled)) in actions.into_iter().enumerate() {
            let highlighted = enabled && cursor == Some(row_index);
            let row = div()
                .id(SharedString::from(format!("chat-queue-menu-{row_index}")))
                .a11y(gpui_kit::Role::MenuItem, action.ax_id(), action.label())
                .aria_selected(highlighted)
                .flex()
                .items_center()
                .w_full()
                .min_h(px(MENU_ROW_HEIGHT_PX))
                .px(px(8.0))
                .py(px(4.0))
                .rounded(px(MENU_ROW_RADIUS_PX))
                .text_size(px(MENU_FONT_PX))
                .line_height(px(MENU_LINE_PX))
                .text_color(if highlighted { highlight.fg } else { fg })
                .when(highlighted, |row| row.bg(highlight.bg))
                .when(!enabled, |row| row.opacity(MENU_DISABLED_OPACITY))
                .when(enabled, |row| {
                    row.cursor_pointer()
                        .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                            if *hovered
                                && let Some(menu) = &mut this.queue.menu
                                && menu.cursor != Some(row_index)
                            {
                                menu.cursor = Some(row_index);
                                cx.notify();
                            }
                        }))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.run_queue_menu_action(action, window, cx);
                        }))
                })
                .child(div().flex_1().min_w_0().truncate().child(action.label()));
            #[cfg(test)]
            let row = gpui_kit::TestSupportExt::test_support(row);
            list = list.child(row);
        }
        #[cfg(test)]
        let list = gpui_kit::TestSupportExt::test_support(list);
        Some(
            conn_ui::overlay::deferred(
                anchored()
                    .position(position)
                    .snap_to_window_with_margin(px(8.0))
                    .child(list),
            )
            .with_priority(6)
            .into_any_element(),
        )
    }

    // ----- the tray ------------------------------------------------------------------------

    /// The pile: the tray, with one row per queued message, then one per message on its way to the
    /// server, and the cards peeking out behind it; or `None` when there are neither.
    ///
    /// Closed, the tray shows only the first in line. Open, it shows every row (up to
    /// [`MAX_OPEN_ROWS`], then it scrolls) and grows upward over the thread, while the pile keeps
    /// its closed height, so the composer stays where it is. The first in line stays right above
    /// the composer, open or closed, and later rows stack upward from it (Nick, 2026-12-06).
    pub(super) fn render_queue_tray(&self, cx: &mut Context<'_, Self>) -> Option<AnyElement> {
        let rows = self.queue_rows();
        if rows.is_empty() && self.pending_sends.is_empty() {
            return None;
        }
        let total = rows.len();
        let items = total + self.pending_sends.len();
        let open = self.queue_pile_open();
        let shown = if open { items } else { 1 };
        let (fill, border) = tray_surface_colors(&self.tokens);

        // The gap a drag would drop into, hidden when dropping there changes nothing.
        let drop_slot = self.queue.drop_slot.filter(|slot| {
            let from = self
                .queue
                .dragging
                .as_deref()
                .and_then(|run| rows.iter().position(|row| row.run_id == run));
            from.is_none_or(|from| *slot != from && *slot != from + 1)
        });

        let list = div()
            .id("chat-queue-rows")
            .flex()
            .flex_col()
            .w_full()
            .max_h(px(rows_max_height_px()))
            .overflow_y_scroll()
            .track_scroll(&self.queue.scroll);
        #[cfg(test)]
        let list = gpui_kit::TestSupportExt::test_support(list);
        let mut list = list;
        // Send order is bottom to top: the queued messages, then the ones on their way. The list
        // draws top to bottom, so it takes them in reverse.
        let bands: Vec<Band<'_>> = rows
            .iter()
            .enumerate()
            .map(|(index, row)| Band::Queued(index, row))
            .chain(
                self.pending_sends
                    .iter()
                    .enumerate()
                    .map(|(index, row)| Band::Pending(index, row)),
            )
            .take(shown)
            .collect();
        // Each row's hairline sits below it, between it and the row nearer the composer; the
        // hairlines stay, also beside a hovered or edited row (Nick, 2026-12-06).
        for (position, band) in bands.iter().rev().enumerate() {
            let top = position == 0;
            if !top {
                list = list.child(row_divider(position, border));
            }
            list = list.child(match *band {
                Band::Queued(index, row) => {
                    self.render_queue_row(index, total, row, top, drop_slot, cx)
                }
                Band::Pending(index, row) => self.render_pending_send_row(index, row, top),
            });
        }
        // Open, the rows start scrolled to the end, so the first in line sits at the composer,
        // and they stay there while the pointer has not scrolled them away.
        let (offset, max) = (
            self.queue.scroll.offset().y,
            self.queue.scroll.max_offset().y,
        );
        if (f32::from(max).abs() - f32::from(offset).abs()).abs() <= 0.5 {
            self.queue.scroll.scroll_to_bottom();
        }

        let shadow_alpha = match self.tokens.appearance {
            conn_theme::Appearance::Light => LIGHT_OPEN_SHADOW_ALPHA,
            conn_theme::Appearance::Dark => DARK_OPEN_SHADOW_ALPHA,
        };
        // The tray floats over the timeline; a press on it (a row drag) is its own.
        let tray = super::selection::owns_presses(div().id("chat-queue-tray"))
            .a11y_group("chat.queue", "Queued messages and annotations")
            // Pinned to the pile's bottom: open, it grows upward over the thread.
            .absolute()
            .bottom_0()
            // Narrower than the composer: a card peeking out from behind it.
            .left(px(TRAY_INSET_PX))
            .right(px(TRAY_INSET_PX))
            // The composer's top edge meets the last row's bottom, so the last band is as tall as
            // the others: the tuck less the tray's bottom border.
            .pb(px(TUCK_PX - LINE_PX))
            .rounded_t(px(TRAY_RADIUS_PX))
            .bg(fill)
            .border_1()
            .border_color(border)
            .overflow_hidden()
            .when(open, |tray| {
                tray.shadow(vec![gpui_kit::BoxShadow {
                    color: gpui_kit::hsla(0.0, 0.0, 0.0, shadow_alpha),
                    offset: gpui_kit::point(px(0.0), px(-12.0)),
                    blur_radius: px(32.0),
                    spread_radius: px(-12.0),
                    inset: false,
                }])
            })
            // A drag that leaves the tray marks no gap: a drop there lands nowhere.
            .on_drag_move::<QueueDrag>(cx.listener(
                |view, event: &DragMoveEvent<QueueDrag>, _window, cx| {
                    if !event.bounds.contains(&event.event.position)
                        && view.queue.drop_slot.take().is_some()
                    {
                        cx.notify();
                    }
                },
            ))
            .child(list)
            .child(hover_target("chat-queue-tray-hover", 0.0, TUCK_PX - LINE_PX, cx.listener(
                |view, hovered: &bool, _, cx| view.note_queue_pile_hover(true, *hovered, cx),
            )));
        #[cfg(test)]
        let tray = gpui_kit::TestSupportExt::test_support(tray);

        // Closed, the cards behind peek out above the tray, the same fill and border, each
        // narrower than the one in front. The back card is drawn first.
        let cards = if open { 0 } else { peek_cards(items) };
        let mut pile = super::selection::owns_presses(div().id("chat-queue-pile"))
            .a11y_group("chat.queue.pile", "Queue pile")
            .relative()
            .w_full()
            // The pile keeps its closed height, open or not, so the composer never moves.
            .h(px(PEEK_PX * peek_cards(items) as f32 + CLOSED_TRAY_HEIGHT_PX))
            // Runs behind the composer card, which paints over the tucked part.
            .mb(px(-TUCK_PX))
            .child(hover_target("chat-queue-pile-hover", TRAY_INSET_PX, TUCK_PX, cx.listener(
                |view, hovered: &bool, _, cx| view.note_queue_pile_hover(false, *hovered, cx),
            )));
        for depth in (1..=cards).rev() {
            let top = PEEK_PX * (cards - depth) as f32;
            pile = pile.child(peek_card(depth, top, fill, border));
        }
        Some(pile.child(tray).into_any_element())
    }

    /// A message on its way: a turning arc, its text, and whether it waits for the connection.
    /// It has no actions: the server does not have it yet. `top` is the pile's top row.
    fn render_pending_send_row(&self, index: usize, row: &PendingSendRow, top: bool) -> AnyElement {
        let tokens = &self.tokens;
        let muted = hsla(tokens.muted_foreground);
        let status = row.status();
        let row_el = div()
            .id(SharedString::from(format!(
                "chat-pending-send-{index}-{}",
                row.id
            )))
            .a11y_group(
                SharedString::from(format!("chat.pending-send.{}", row.id)),
                format!("{status}: {}", row.preview),
            )
            .flex()
            .flex_row()
            .flex_shrink_0()
            .items_center()
            .gap(px(8.0))
            .w_full()
            .h(px(ROW_HEIGHT_PX))
            .pl(px(ROW_PAD_LEFT_PX))
            .pr(px(ROW_PAD_LEFT_PX))
            .when(top, |el| el.rounded_t(px(TRAY_RADIUS_PX - LINE_PX)))
            .child(
                div()
                    .flex()
                    .flex_none()
                    .items_center()
                    .justify_center()
                    .size(px(14.0))
                    .child(super::spinner::TurningArc::new(
                        12.0,
                        hsla_alpha(tokens.muted_foreground, 0.8),
                    )),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(13.0))
                    .line_height(px(18.0))
                    .text_color(hsla_alpha(tokens.foreground, ROW_TEXT_ALPHA))
                    .relative()
                    .top(px(-TEXT_RAISE_PX))
                    .child(SharedString::from(row.preview.clone())),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .text_size(px(12.0))
                    .line_height(px(16.0))
                    .text_color(muted)
                    .relative()
                    .top(px(-TEXT_RAISE_PX))
                    .child(status),
            );
        #[cfg(test)]
        let row_el = gpui_kit::TestSupportExt::test_support(row_el);
        row_el.into_any_element()
    }

    fn render_queue_row(
        &self,
        index: usize,
        total: usize,
        row: &QueueRow,
        top: bool,
        drop_slot: Option<usize>,
        cx: &mut Context<'_, Self>,
    ) -> AnyElement {
        let tokens = &self.tokens;
        let fg = hsla(tokens.foreground);
        let muted = hsla(tokens.muted_foreground);
        let hover_bg = hsla(tokens.shell_highlight);
        let row_hover = hsla(row_hover_fill(tokens));
        let button_hover = hsla(button_hover_fill(tokens));
        let primary = hsla(tokens.primary);
        let (tray_fill, tray_border) = tray_surface_colors(tokens);

        let id = row.id.clone();
        let run_id = row.run_id.clone();
        let has_run_id = !run_id.is_empty();
        let is_editing =
            has_run_id && self.editing_queued_run_id.as_deref() == Some(run_id.as_str());
        let is_dragged = self.queue.dragging.as_deref() == Some(run_id.as_str()) && has_run_id;
        // The hover fill follows the same state that hides the hairlines beside the row, so the
        // two never disagree for a frame.
        let is_hovered =
            self.queue.dragging.is_none() && self.queue.hovered.as_deref() == Some(id.as_str());
        let menu_open = self
            .queue
            .menu
            .as_ref()
            .is_some_and(|menu| menu.run_id == run_id);
        // Gap `index` (before this message in send order) lies below the row, toward the
        // composer; the gap after the last message lies above the top row.
        let line_below = drop_slot == Some(index);
        let line_above = drop_slot == Some(total) && index + 1 == total;

        let icon_button = |element_id: String, ax_id: String, label: &'static str| {
            div()
                .id(SharedString::from(element_id))
                .a11y_button(SharedString::from(ax_id), label)
                .flex()
                .items_center()
                .justify_center()
                .size(px(ICON_BUTTON_PX))
                .rounded(px(ICON_BUTTON_RADIUS_PX))
                .text_color(muted)
        };

        let mut actions = div()
            .flex()
            .flex_row()
            .flex_shrink_0()
            .items_center()
            .gap(px(2.0))
            .text_size(px(12.0))
            .line_height(px(16.0))
            .text_color(muted);

        if is_editing {
            let cancel = div()
                .id(SharedString::from(format!(
                    "chat-queue-cancel-edit-{index}-{id}"
                )))
                .a11y_button(
                    SharedString::from(format!("chat.queue.cancel-edit.{id}")),
                    "Cancel editing queued message",
                )
                .flex()
                .items_center()
                .h(px(24.0))
                .px(px(8.0))
                .rounded(px(6.0))
                .cursor_pointer()
                .text_color(muted)
                .hover(move |s| s.bg(hover_bg).text_color(fg))
                .on_click(cx.listener(|view, _, window, cx| view.cancel_edit_queued(window, cx)))
                .child("Cancel");
            #[cfg(test)]
            let cancel = gpui_kit::TestSupportExt::test_support(cancel);
            actions = actions
                .child(
                    div()
                        .px(px(4.0))
                        .text_color(fg)
                        .relative()
                        .top(px(-TEXT_RAISE_PX))
                        .child("Editing in the composer"),
                )
                .child(cancel);
        } else {
            let steer_tooltip = if self.working {
                "Send into the current turn"
            } else {
                "Start a turn with this message"
            };
            let run_for_steer = run_id.clone();
            // Steer is an icon-only button (arrow up: send it now), like the trash and more
            // buttons beside it; the tooltip says what it does.
            let steer = icon_button(
                format!("chat-queue-steer-{index}-{id}"),
                format!("chat.queue.steer.{id}"),
                "Steer",
            )
            .when(has_run_id, |el| {
                el.cursor_pointer()
                    .hover(move |s| s.bg(button_hover).text_color(fg))
                    .active(move |s| s.bg(button_hover).text_color(fg))
                    // Stop mouse-down from bubbling to the row's `on_drag`, which otherwise steals
                    // clicks on any 1px pointer jitter.
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |view, _, _, cx| {
                        view.steer_queued_run(&run_for_steer, cx);
                    }))
            })
            .conn_tooltip(steer_tooltip, tokens)
            .child(icons::icon(icons::ARROW_UP, 14.0, muted));
            #[cfg(test)]
            let steer = gpui_kit::TestSupportExt::test_support(steer);

            let run_for_remove = run_id.clone();
            let trash = icon_button(
                format!("chat-queue-remove-{index}-{id}"),
                format!("chat.queue.remove.{id}"),
                "Remove queued message",
            )
            .when(has_run_id, |el| {
                el.cursor_pointer()
                    .hover(move |s| s.bg(button_hover).text_color(fg))
                    .active(move |s| s.bg(button_hover).text_color(fg))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |view, _, window, cx| {
                        view.remove_queued_run(&run_for_remove, window, cx);
                    }))
            })
            .conn_tooltip("Remove from queue", tokens)
            .child(icons::icon(icons::DELETE, 14.0, muted));
            #[cfg(test)]
            let trash = gpui_kit::TestSupportExt::test_support(trash);

            let run_for_menu = run_id.clone();
            let more = icon_button(
                format!("chat-queue-more-{index}-{id}"),
                format!("chat.queue.more.{id}"),
                "More actions for queued message",
            )
            .when(menu_open, |el| el.bg(button_hover).text_color(fg))
            .when(has_run_id, |el| {
                el.cursor_pointer()
                    .hover(move |s| s.bg(button_hover).text_color(fg))
                    .active(move |s| s.bg(button_hover).text_color(fg))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |view, event: &MouseDownEvent, window, cx| {
                            cx.stop_propagation();
                            view.open_queue_menu(run_for_menu.clone(), event.position, window, cx);
                        }),
                    )
            })
            .conn_tooltip("More", tokens)
            .child(icons::icon(icons::MORE_HORIZONTAL, 14.0, muted));
            #[cfg(test)]
            let more = gpui_kit::TestSupportExt::test_support(more);

            actions = actions.child(steer).child(trash).child(more);
        }

        let drag_colors = DragColors {
            fg,
            muted,
            bg: tray_fill,
            border: tray_border,
        };
        let label = SharedString::from(row.preview.clone());
        let a11y_label = format!("{} {} of {total}: {}", row.noun(), index + 1, row.preview);

        let row_el = div()
            .id(SharedString::from(format!("chat-queue-row-{index}-{id}")))
            .a11y_group(SharedString::from(format!("chat.queue.row.{id}")), a11y_label)
            .relative()
            .flex()
            .flex_row()
            .flex_shrink_0()
            .items_center()
            .gap(px(8.0))
            .w_full()
            .h(px(ROW_HEIGHT_PX))
            .pl(px(ROW_PAD_LEFT_PX))
            .pr(px(ROW_PAD_RIGHT_PX))
            // The top row's fill meets the tray's rounded top: concentric with it, inside the
            // border. The other rows' fills are square bands between the hairlines.
            .when(top, |el| {
                el.rounded_t(px(TRAY_RADIUS_PX - LINE_PX))
            })
            .when(is_editing, |el| el.bg(hsla_alpha(tokens.primary, 0.12)))
            .when(!is_editing && is_hovered, |el| el.bg(row_hover))
            .on_hover(cx.listener(move |view, hovered: &bool, _, cx| {
                view.note_queue_row_hover(&id, *hovered, cx);
            }))
            .when(is_dragged, |el| el.opacity(0.4))
            .child(icons::icon(
                row.icon(),
                14.0,
                hsla_alpha(tokens.muted_foreground, 0.8),
            ))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(13.0))
                    .line_height(px(18.0))
                    .text_color(hsla_alpha(tokens.foreground, ROW_TEXT_ALPHA))
                    .relative()
                    .top(px(-TEXT_RAISE_PX))
                    .child(label.clone()),
            )
            .child(actions)
            // The drop indicator: a line in the gap the drag would drop into.
            .when(line_above, |el| el.child(drop_line(primary, true)))
            .when(line_below, |el| el.child(drop_line(primary, false)));

        let row_el = if has_run_id && !is_editing {
            let drag = QueueDrag {
                run_id,
                label,
                icon: row.icon(),
                colors: drag_colors,
            };
            row_el
                .on_drag(drag, |drag, _offset, _window, cx| {
                    cx.new(|_| QueueDragPreview { drag: drag.clone() })
                })
                .on_drag_move::<QueueDrag>(cx.listener(
                    move |view, event: &DragMoveEvent<QueueDrag>, _window, cx| {
                        let dragged = event.drag(cx).run_id.clone();
                        let position = event.event.position;
                        // The upper half is the gap above the row: after it in send order.
                        let slot = event.bounds.contains(&position).then(|| {
                            if position.y <= event.bounds.center().y {
                                index + 1
                            } else {
                                index
                            }
                        });
                        view.note_queue_drag_over(&dragged, slot, cx);
                    },
                ))
                .on_drop::<QueueDrag>(cx.listener(|view, dragged: &QueueDrag, _, cx| {
                    view.drop_queue_drag(&dragged.run_id, cx);
                }))
        } else {
            row_el
        };
        #[cfg(test)]
        let row_el = gpui_kit::TestSupportExt::test_support(row_el);
        row_el.into_any_element()
    }
}

/// The hairline between two rows: a 1px line of its own across the tray's full inner width,
/// like the tray's border, so each row keeps a whole band.
fn row_divider(index: usize, color: Hsla) -> AnyElement {
    let line = div()
        .id(SharedString::from(format!("chat-queue-divider-{index}")))
        .flex_none()
        .w_full()
        .h(px(LINE_PX))
        .bg(color);
    // Only tests see the hairline in the accessibility tree; it is decoration to a screen reader.
    #[cfg(test)]
    let line = gpui_kit::TestSupportExt::test_support(line).a11y(
        gpui_kit::Role::Splitter,
        SharedString::from(format!("chat.queue.divider.{index}")),
        "Queued row divider",
    );
    line.into_any_element()
}

/// Where the pointer opens the pile: its parent less `inset` on each side and less the bottom
/// `foot`, the tucked part the composer covers. The composer does not block the pointer for what lies behind it, so
/// without the cut a pointer on the composer's top edge would open the pile.
fn hover_target(
    id: &'static str,
    inset: f32,
    foot: f32,
    listener: impl Fn(&bool, &mut Window, &mut App) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .absolute()
        .top_0()
        .left(px(inset))
        .right(px(inset))
        .bottom(px(foot))
        .on_hover(listener)
        .into_any_element()
}

/// A card behind the first in line, `depth` cards back, its top `top` below the pile's top: the
/// tray's fill and border with no fading, [`PEEK_INSET_STEP_PX`] narrower per card on each side,
/// down to the pile's bottom (behind the tray and the composer).
fn peek_card(depth: usize, top: f32, fill: Hsla, border: Hsla) -> AnyElement {
    let inset = TRAY_INSET_PX + PEEK_INSET_STEP_PX * depth as f32;
    let card = div()
        .id(SharedString::from(format!("chat-queue-peek-{depth}")))
        .absolute()
        .left(px(inset))
        .right(px(inset))
        .top(px(top))
        .bottom_0()
        .rounded_t(px(TRAY_RADIUS_PX))
        .bg(fill)
        .border_1()
        .border_color(border);
    // Only tests see the card in the accessibility tree; it is decoration to a screen reader.
    #[cfg(test)]
    let card = gpui_kit::TestSupportExt::test_support(card).a11y_group(
        SharedString::from(format!("chat.queue.peek.{depth}")),
        "Queued card behind",
    );
    card.into_any_element()
}

/// The 2px line that marks where a dragged row would land, along the top or bottom of a row.
fn drop_line(color: Hsla, top: bool) -> AnyElement {
    let line = div()
        .id(if top {
            "chat-queue-drop-line-top"
        } else {
            "chat-queue-drop-line-bottom"
        })
        .absolute()
        .left(px(8.0))
        .right(px(8.0))
        .h(px(2.0))
        .rounded_full()
        .bg(color);
    let line = if top { line.top_0() } else { line.bottom_0() };
    // Only tests see the line in the accessibility tree; the dragged row's move is what counts.
    #[cfg(test)]
    let line = gpui_kit::TestSupportExt::test_support(line).a11y_group(
        if top {
            "chat.queue.drop-line.top"
        } else {
            "chat.queue.drop-line.bottom"
        },
        "Queued drop line",
    );
    line.into_any_element()
}

#[cfg(test)]
mod tests {
    use super::{
        ICON_BUTTON_PX, ICON_BUTTON_RADIUS_PX, LINE_PX, QueueMenuAction, ROW_HEIGHT_PX,
        ROW_PAD_RIGHT_PX, TRAY_RADIUS_PX, button_hover_fill, menu_actions, moved_order, peek_cards,
        preview_text, reorder_target, row_hover_fill, rows_max_height_px, step_cursor, step_slot,
        tray_fill,
    };
    use crate::chat::composer::composer_fill;
    use conn_theme::{Appearance, Rgba, Tokens};

    const IDS: [&str; 4] = ["a", "b", "c", "d"];

    fn tokens_for(theme_id: &str) -> Tokens {
        Tokens::derive(&conn_theme::theme_by_id(theme_id).expect("a built-in theme"))
    }

    /// The largest difference between two colours' channels.
    fn gap(a: Rgba, b: Rgba) -> f32 {
        (a.r - b.r)
            .abs()
            .max((a.g - b.g).abs())
            .max((a.b - b.b).abs())
    }

    fn luma(c: Rgba) -> f32 {
        0.2126 * c.r + 0.7152 * c.g + 0.0722 * c.b
    }

    /// The page the timeline, and so the tray's surroundings, is drawn on (`chat_page`).
    fn page(tokens: &Tokens) -> Rgba {
        tokens.shell_card.with_alpha(1.0)
    }

    #[test]
    fn the_dark_tray_is_filled_a_little_darker_than_the_composer() {
        let tokens = tokens_for("dark-ocean");
        assert_eq!(tokens.appearance, Appearance::Dark);
        let (fill, composer, page) = (tray_fill(&tokens), composer_fill(&tokens), page(&tokens));
        // Filled: clearly not the timeline showing through.
        assert!(gap(fill, page) > 0.03, "fill {fill:?} is the page {page:?}");
        // Derived from the composer, but not equal to it: a little darker, nearer the composer
        // than the page.
        assert!(gap(fill, composer) > 0.01, "fill {fill:?} is the composer");
        assert!(
            gap(fill, composer) < gap(fill, page),
            "fill is nearer the page"
        );
        assert!(
            luma(fill) < luma(composer),
            "fill is not darker than the composer"
        );
        assert!(luma(fill) > luma(page), "fill is darker than the page");
        assert!((fill.a - 1.0).abs() < f32::EPSILON, "fill must be opaque");
    }

    #[test]
    fn the_light_tray_is_filled_and_slightly_darker_than_the_composer() {
        let tokens = tokens_for("t3-code-light");
        assert_eq!(tokens.appearance, Appearance::Light);
        let (fill, composer, page) = (tray_fill(&tokens), composer_fill(&tokens), page(&tokens));
        assert!(gap(fill, page) > 0.01, "fill {fill:?} is the page {page:?}");
        assert!(gap(fill, composer) > 0.01, "fill {fill:?} is the composer");
        assert!(
            luma(fill) < luma(composer),
            "fill is not darker than the composer"
        );
    }

    #[test]
    fn every_theme_gets_a_tray_fill_that_is_not_the_page_or_the_composer() {
        for theme in conn_theme::builtin_themes() {
            let tokens = Tokens::derive(&theme);
            let (fill, composer, page) =
                (tray_fill(&tokens), composer_fill(&tokens), page(&tokens));
            assert!(
                gap(fill, page) > 0.004,
                "{}: the fill is the page",
                theme.id
            );
            // A theme whose composer sits close to its page leaves little room to darken.
            assert!(
                gap(fill, composer) > 0.0,
                "{}: the fill is the composer",
                theme.id
            );
        }
    }

    #[test]
    fn a_hovered_row_is_the_composer_plus_some_foreground_and_clearly_lighter_than_the_tray() {
        // Nick, 2026-12-06: composer fill plus 8% foreground in dark, 6% in light.
        for (theme_id, lift) in [("dark-ocean", 0.08_f32), ("t3-code-light", 0.06)] {
            let tokens = tokens_for(theme_id);
            let (composer, fg) = (composer_fill(&tokens), tokens.foreground);
            let row = row_hover_fill(&tokens);
            for (got, from, to) in [
                (row.r, composer.r, fg.r),
                (row.g, composer.g, fg.g),
                (row.b, composer.b, fg.b),
            ] {
                assert!(
                    (got - (from + (to - from) * lift)).abs() < 1e-5,
                    "{theme_id}: row hover {row:?} is not the composer {composer:?} with \
                     {lift} of the foreground"
                );
            }
            assert!(
                (row.a - 1.0).abs() < f32::EPSILON,
                "the row hover is opaque"
            );
            // Clearly lighter than the tray it sits in: several levels of 255.
            let (tray, row) = (luma(tray_fill(&tokens)), luma(row));
            assert!(
                row > tray + 4.0 / 255.0,
                "{theme_id}: row hover {row} is not clearly lighter than the tray {tray}"
            );
        }
    }

    #[test]
    fn a_hovered_button_is_the_composer_plus_more_foreground_than_its_row() {
        // Nick, 2026-12-06: composer fill plus 14% foreground in dark, 12% in light, so the
        // button reads raised on its hovered row.
        for (theme_id, lift) in [("dark-ocean", 0.14_f32), ("t3-code-light", 0.12)] {
            let tokens = tokens_for(theme_id);
            let (composer, fg) = (composer_fill(&tokens), tokens.foreground);
            let button = button_hover_fill(&tokens);
            for (got, from, to) in [
                (button.r, composer.r, fg.r),
                (button.g, composer.g, fg.g),
                (button.b, composer.b, fg.b),
            ] {
                assert!(
                    (got - (from + (to - from) * lift)).abs() < 1e-5,
                    "{theme_id}: button hover {button:?} is not the composer {composer:?} with \
                     {lift} of the foreground"
                );
            }
        }
        // Dark: the button sits lighter than its hovered row. Light: the foreground is dark, so
        // the same recipe puts the button a clear step darker than the row instead.
        let tokens = tokens_for("dark-ocean");
        let (row, button) = (
            luma(row_hover_fill(&tokens)),
            luma(button_hover_fill(&tokens)),
        );
        assert!(
            button > row + 4.0 / 255.0,
            "dark: button hover {button} is not lighter than the row hover {row}"
        );
        let tokens = tokens_for("t3-code-light");
        let (row, button) = (
            luma(row_hover_fill(&tokens)),
            luma(button_hover_fill(&tokens)),
        );
        assert!(
            (button - row).abs() > 4.0 / 255.0,
            "light: button hover {button} does not read apart from the row hover {row}"
        );
    }

    #[test]
    fn one_or_two_cards_peek_out_behind_the_first_in_line() {
        assert_eq!(peek_cards(0), 0);
        assert_eq!(peek_cards(1), 0, "one message has no deck");
        assert_eq!(peek_cards(2), 1);
        assert_eq!(peek_cards(3), 2);
        assert_eq!(peek_cards(12), 2, "never more than two");
    }

    #[test]
    fn the_open_pile_holds_eight_whole_rows() {
        assert!((rows_max_height_px() - (8.0 * (ROW_HEIGHT_PX + LINE_PX) - LINE_PX)).abs() < 0.01);
    }

    #[test]
    fn the_icon_button_radius_is_concentric_with_the_tray() {
        // The `…` button of the first row: 1px of border, then the space above it in its 30px
        // band, which is tighter than the row's right padding.
        let above = (ROW_HEIGHT_PX - ICON_BUTTON_PX) / 2.0;
        let inset = LINE_PX + above.min(ROW_PAD_RIGHT_PX);
        assert!((inset - 4.0).abs() < f32::EPSILON);
        assert!((ICON_BUTTON_RADIUS_PX - (TRAY_RADIUS_PX - inset)).abs() < f32::EPSILON);
        const { assert!(ICON_BUTTON_RADIUS_PX <= ICON_BUTTON_PX / 2.0) };
    }

    #[test]
    fn a_row_dropped_in_a_gap_goes_before_the_row_below_that_gap() {
        // Down: `a` into the gap above `c` goes before `c`.
        assert_eq!(reorder_target(&IDS, 0, 2), Some(Some("c")));
        // Up: `d` into the gap above `b`.
        assert_eq!(reorder_target(&IDS, 3, 1), Some(Some("b")));
        // The gap below the last row sends it to the end.
        assert_eq!(reorder_target(&IDS, 0, 4), Some(None));
        // The first gap puts it first.
        assert_eq!(reorder_target(&IDS, 2, 0), Some(Some("a")));
    }

    #[test]
    fn a_row_dropped_back_in_one_of_its_own_gaps_does_not_move() {
        assert_eq!(reorder_target(&IDS, 1, 1), None);
        assert_eq!(reorder_target(&IDS, 1, 2), None);
        assert_eq!(reorder_target(&IDS, 3, 4), None);
        assert_eq!(reorder_target(&IDS, 0, 0), None);
        // There is no such row or gap.
        assert_eq!(reorder_target(&IDS, 9, 0), None);
        assert_eq!(reorder_target(&IDS, 0, 5), None);
    }

    #[test]
    fn the_new_order_puts_the_row_in_the_gap() {
        assert_eq!(moved_order(&IDS, 0, 2), ["b", "a", "c", "d"]);
        assert_eq!(moved_order(&IDS, 0, 4), ["b", "c", "d", "a"]);
        assert_eq!(moved_order(&IDS, 3, 1), ["a", "d", "b", "c"]);
        assert_eq!(moved_order(&IDS, 2, 0), ["c", "a", "b", "d"]);
        assert_eq!(moved_order(&IDS, 1, 2), ["a", "b", "c", "d"]);
    }

    #[test]
    fn the_new_order_matches_what_the_server_does_with_before_run_id() {
        // The server removes the run, then inserts it before `beforeRunId` (or at the end).
        for from in 0..IDS.len() {
            for slot in 0..=IDS.len() {
                let Some(before) = reorder_target(&IDS, from, slot) else {
                    continue;
                };
                let mut server: Vec<&str> = IDS.to_vec();
                let moving = server.remove(from);
                let at = before.map_or(server.len(), |id| {
                    server
                        .iter()
                        .position(|run| *run == id)
                        .expect("a queued run")
                });
                server.insert(at, moving);
                assert_eq!(
                    moved_order(&IDS, from, slot),
                    server,
                    "from {from} into gap {slot}"
                );
            }
        }
    }

    #[test]
    fn move_up_and_down_step_one_row_and_stop_at_the_ends() {
        assert_eq!(
            step_slot(0, 3, -1),
            None,
            "the first message cannot move up"
        );
        assert_eq!(
            step_slot(2, 3, 1),
            None,
            "the last message cannot move down"
        );
        assert_eq!(step_slot(1, 3, -1), Some(0));
        assert_eq!(step_slot(1, 3, 1), Some(3));
        assert_eq!(step_slot(0, 3, 1), Some(2));
        assert_eq!(step_slot(0, 1, 1), None);
        assert_eq!(step_slot(0, 1, -1), None);
        // Moving one down is "before the run after the next one".
        assert_eq!(reorder_target(&IDS, 0, 2), Some(Some("c")));
        assert_eq!(reorder_target(&IDS, 2, 4), Some(None));
    }

    #[test]
    fn the_menu_disables_the_moves_that_have_nowhere_to_go() {
        let enabled = |index, total| menu_actions(index, total).map(|(_, enabled)| enabled);
        // Later messages sit higher: the last (top row) cannot move up, the first (by the
        // composer) cannot move down.
        assert_eq!(enabled(0, 3), [true, true, false]);
        assert_eq!(enabled(1, 3), [true, true, true]);
        assert_eq!(enabled(2, 3), [true, false, true]);
        assert_eq!(enabled(0, 1), [true, false, false]);
        assert_eq!(menu_actions(0, 2)[0].0, QueueMenuAction::Edit);
        assert_eq!(
            menu_actions(0, 2).map(|(action, _)| action.label()),
            ["Edit", "Move up", "Move down"]
        );
    }

    #[test]
    fn the_menu_keyboard_skips_disabled_rows() {
        let enabled = [true, false, true];
        assert_eq!(step_cursor(None, &enabled, true), Some(0));
        assert_eq!(step_cursor(Some(0), &enabled, true), Some(2));
        assert_eq!(step_cursor(Some(2), &enabled, true), Some(0));
        assert_eq!(step_cursor(Some(0), &enabled, false), Some(2));
        assert_eq!(step_cursor(None, &enabled, false), Some(2));
        assert_eq!(step_cursor(Some(1), &[false, false, false], true), Some(1));
    }

    #[test]
    fn a_row_shows_one_folded_line_of_its_message() {
        assert_eq!(
            preview_text("fix the\n  bug\n\nplease", 0),
            "fix the bug please"
        );
        assert_eq!(preview_text("   ", 0), "Queued message");
        assert_eq!(preview_text("", 1), "1 attachment");
        assert_eq!(preview_text("", 3), "3 attachments");
        assert_eq!(preview_text(&"x".repeat(1000), 0).chars().count(), 300);
    }
}
