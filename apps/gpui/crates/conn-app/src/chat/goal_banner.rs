//! The `/goal` tray under the composer card (lab `GoalStrip.tsx`).
//!
//! It is the queue tray turned upside down: inset from the card's sides, its top tucked behind
//! the card's bottom edge, with rounded bottom corners. One line shows the open thread's goal
//! from the thread shell (`goal`): its glyph, `Goal`, a status chip, the objective and its meta
//! (Claude's checks; Codex's tokens and time). The last check's reason shows nowhere: not
//! inline, not on hover (Nick, 2026-12-06).
//!
//! Its actions are icons: Codex goals pause and resume (Claude cannot pause a goal), Edit turns
//! the objective into a field whose Enter or ✓ sends `/goal <text>` (a replace, which restarts
//! goal work) and whose Esc or × cancels, and the bin sends `/goal clear`, which lets the running
//! turn finish. A met goal settles into a quiet `Goal met` marker with only a dismiss ×; a goal
//! the thread clears shows `Goal cleared` for a few seconds, then the tray goes away.
//!
//! Active and Checking goals show the pink `circle-dashed-dot`. Only Checking turns it: its
//! glyph is a slot on the window's turning host (`crate::turning`), which Core Animation turns.
//!
//! Only Claude (`claudeAgent`) and Codex (`codex`) threads show it.

use std::collections::HashSet;
use std::time::Duration;

use conn_contract::{OrchestrationV2ProviderGoal, OrchestrationV2ProviderGoalStatus as Wire};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, AppContext as _, Context, Entity, FocusHandle, Focusable as _, FontWeight, Hsla,
    InteractiveElement as _, IntoElement, KeyDownEvent, ParentElement as _, Render,
    StatefulInteractiveElement as _, Styled as _, Subscription, WeakEntity, Window, div, px,
};

use super::color::{hsla, hsla_alpha};
use super::{ChatEvent, ChatView, UI_FONT_PX, UI_LINE_HEIGHT_PX, icons, queue_tray};
use crate::a11y::ConnA11yExt as _;
use crate::panels::chrome::ConnTooltipExt as _;

/// The tray's one row: a little taller than a queued message, for the chip.
const ROW_HEIGHT_PX: f32 = 34.0;
/// How far the tray's top runs behind the composer card.
const TUCK_PX: f32 = 16.0;
/// The tray's bottom corners: the composer's.
const TRAY_RADIUS_PX: f32 = 16.0;
/// The row's content starts this far in from the tray's inner left edge.
const ROW_PAD_LEFT_PX: f32 = 12.0;
/// The objective's text opacity, as a queued message's.
const ROW_TEXT_ALPHA: f32 = 0.7;

/// The tray's focusable buttons, as indices into `ChatView::goal_focus`.
pub(super) const FOCUS_CLEAR: usize = 0;
pub(super) const FOCUS_PAUSE: usize = 1;
pub(super) const FOCUS_DISMISS: usize = 2;
pub(super) const FOCUS_EDIT: usize = 3;
pub(super) const FOCUS_SAVE: usize = 4;
pub(super) const FOCUS_CANCEL: usize = 5;
pub(super) const FOCUS_COUNT: usize = 6;

/// How long `Goal cleared` stays before the strip goes away.
pub(crate) const CLEARED_MARKER_FOR: Duration = Duration::from_secs(4);

const CIRCLE_DASHED_DOT: &str = "superhero/circle-dashed-dot.svg";
const CHECK_CIRCLE: &str = "superhero/check-circle.svg";
const CLEAR_CIRCLE: &str = "superhero/clear-circle.svg";
const PAUSE: &str = "superhero/pause.svg";
const PLAY: &str = "superhero/play.svg";

/// The goal of the open thread, as the app reads it from the thread shell.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct GoalInput {
    pub(crate) thread_id: String,
    /// The provider driver behind the thread (`claudeAgent`, `codex`, …).
    pub(crate) driver: String,
    /// The shell's `goal`; `None` when the thread has none.
    pub(crate) goal: Option<OrchestrationV2ProviderGoal>,
    /// A run is working on the thread.
    pub(crate) live: bool,
    /// The thread's last run failed.
    pub(crate) failed: bool,
}

/// The strip's status chip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GoalStatus {
    /// Set, with no run working on it.
    Active,
    /// A run works toward the goal; its end checks it.
    Checking,
    /// Codex only: paused until `Resume`.
    Paused,
    /// The goal is met.
    Complete,
    /// The goal was cleared while the thread was open.
    Cleared,
    /// Codex stopped on it (`blocked`, `usage_limited`, `budget_limited`), or the run failed.
    Error(GoalError),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GoalError {
    Blocked,
    UsageLimited,
    BudgetLimited,
    RunFailed,
}

impl GoalStatus {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Active => "Active",
            Self::Checking => "Checking",
            Self::Paused => "Paused",
            Self::Complete => "Met",
            Self::Cleared => "Cleared",
            Self::Error(GoalError::Blocked) => "Blocked",
            Self::Error(GoalError::UsageLimited) => "Usage limit",
            Self::Error(GoalError::BudgetLimited) => "Budget limit",
            Self::Error(GoalError::RunFailed) => "Error",
        }
    }

    /// Met or cleared: nothing more happens to the goal.
    pub(crate) fn settled(self) -> bool {
        matches!(self, Self::Complete | Self::Cleared)
    }
}

/// What the strip shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct GoalBanner {
    pub(crate) thread_id: String,
    pub(crate) objective: String,
    pub(crate) status: GoalStatus,
    /// Claude's evaluated turns.
    pub(crate) checks: Option<i64>,
    /// Codex's token and time use, such as `12.4k tokens · 3m 5s`.
    pub(crate) usage: Option<String>,
    /// Codex can pause and resume its goals; Claude cannot.
    pub(crate) pausable: bool,
}

impl GoalBanner {
    /// `3 checks`, or `None` before the first.
    pub(crate) fn checks_label(&self) -> Option<String> {
        let checks = self.checks.filter(|n| *n > 0)?;
        Some(if checks == 1 {
            "1 check".to_owned()
        } else {
            format!("{checks} checks")
        })
    }

    /// Whether the glyph turns: only while a run checks the goal.
    pub(crate) fn glyph_turns(&self) -> bool {
        self.status == GoalStatus::Checking
    }

    /// The control besides `Clear`: `Pause` or `Resume`, Codex only.
    pub(crate) fn pause_action(&self) -> Option<PauseAction> {
        if !self.pausable {
            return None;
        }
        match self.status {
            GoalStatus::Active | GoalStatus::Checking => Some(PauseAction::Pause),
            GoalStatus::Paused => Some(PauseAction::Resume),
            _ => None,
        }
    }

    /// The strip's accessible label: everything it shows, in reading order.
    pub(crate) fn a11y_label(&self) -> String {
        let mut parts = vec![
            format!("Goal {}", self.status.label().to_lowercase()),
            self.objective.clone(),
        ];
        parts.extend(self.checks_label());
        parts.extend(self.usage.clone());
        parts.join(". ")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PauseAction {
    Pause,
    Resume,
}

impl PauseAction {
    pub(crate) fn command(self) -> &'static str {
        match self {
            Self::Pause => "/goal pause",
            Self::Resume => "/goal resume",
        }
    }
}

/// The `/goal` command each strip action sends; the engine parses these for Claude and Codex
/// (`conn_provider::goal::parse_command`).
pub(crate) const CLEAR_COMMAND: &str = "/goal clear";

/// Whether the thread's provider runs native goals the strip shows.
fn supported(driver: &str) -> bool {
    matches!(driver, "claudeAgent" | "codex")
}

/// The strip for a set goal: `None` without one or on another provider.
pub(crate) fn goal_banner(input: &GoalInput) -> Option<GoalBanner> {
    if !supported(&input.driver) {
        return None;
    }
    let goal = input.goal.as_ref()?;
    let objective = goal.objective.trim();
    if objective.is_empty() {
        return None;
    }
    let status = match goal.status {
        Wire::Active if input.live => GoalStatus::Checking,
        Wire::Active if input.failed => GoalStatus::Error(GoalError::RunFailed),
        Wire::Active => GoalStatus::Active,
        Wire::Paused => GoalStatus::Paused,
        Wire::Blocked => GoalStatus::Error(GoalError::Blocked),
        Wire::UsageLimited => GoalStatus::Error(GoalError::UsageLimited),
        Wire::BudgetLimited => GoalStatus::Error(GoalError::BudgetLimited),
        Wire::Complete => GoalStatus::Complete,
    };
    Some(GoalBanner {
        thread_id: input.thread_id.clone(),
        objective: objective.to_owned(),
        status,
        checks: goal.checks,
        usage: usage(goal),
        pausable: input.driver == "codex",
    })
}

/// `12.4k tokens · 3m 5s` from Codex's counters; `None` before any use.
fn usage(goal: &OrchestrationV2ProviderGoal) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(tokens) = goal.tokens_used.filter(|n| *n > 0) {
        let tokens = if tokens >= 1_000 {
            format!("{:.1}k", tokens as f64 / 1_000.0)
        } else {
            tokens.to_string()
        };
        let budget = goal
            .token_budget
            .flatten()
            .filter(|n| *n > 0)
            .map(|n| format!(" of {}k", n / 1_000))
            .unwrap_or_default();
        parts.push(format!("{tokens}{budget} tokens"));
    }
    if let Some(seconds) = goal.time_used_seconds.filter(|n| *n > 0) {
        parts.push(conn_state::format_duration(
            u64::try_from(seconds).unwrap_or(0).saturating_mul(1_000),
        ));
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// The strip across shell updates: the banner shown, the cleared marker and dismissals.
#[derive(Debug, Default)]
pub(crate) struct GoalState {
    /// The last input, to see a goal go away while its thread stays open.
    last: Option<GoalInput>,
    banner: Option<GoalBanner>,
    /// `(thread, objective)` of met goals the user dismissed this session.
    dismissed: HashSet<(String, String)>,
    /// Counts cleared markers, so an old timer never hides a newer one.
    cleared_seq: u64,
}

impl GoalState {
    #[cfg(test)]
    pub(crate) fn banner(&self) -> Option<&GoalBanner> {
        self.banner.as_ref()
    }

    /// Takes the open thread's goal. Returns `Some(seq)` when it starts a cleared marker, which
    /// [`Self::expire_cleared`] with that `seq` ends.
    pub(crate) fn apply(&mut self, input: Option<GoalInput>) -> Option<u64> {
        let previous = self.banner.take();
        let same_thread = matches!(
            (&self.last, &input),
            (Some(a), Some(b)) if a.thread_id == b.thread_id
        );
        let mut started = None;
        self.banner = input.as_ref().and_then(goal_banner).filter(|banner| {
            !(banner.status == GoalStatus::Complete
                && self
                    .dismissed
                    .contains(&(banner.thread_id.clone(), banner.objective.clone())))
        });
        if self.banner.is_none() && same_thread {
            let gone = input.as_ref().is_some_and(|i| i.goal.is_none());
            match previous {
                // The goal went away while the thread stayed open: say so, briefly.
                Some(prev) if gone && prev.status != GoalStatus::Cleared => {
                    self.cleared_seq += 1;
                    started = Some(self.cleared_seq);
                    self.banner = Some(GoalBanner {
                        status: GoalStatus::Cleared,
                        usage: None,
                        ..prev
                    });
                }
                // The marker stays until its timer or a dismissal.
                Some(prev) if gone && prev.status == GoalStatus::Cleared => {
                    self.banner = Some(prev);
                }
                _ => {}
            }
        }
        self.last = input;
        started
    }

    /// Ends the cleared marker `seq`, unless a newer state replaced it. Returns whether it hid.
    pub(crate) fn expire_cleared(&mut self, seq: u64) -> bool {
        if seq == self.cleared_seq
            && self
                .banner
                .as_ref()
                .is_some_and(|b| b.status == GoalStatus::Cleared)
        {
            self.banner = None;
            return true;
        }
        false
    }

    /// `×` on a settled strip: hides a met goal for the session, and a cleared marker now.
    pub(crate) fn dismiss(&mut self) -> bool {
        let Some(banner) = self.banner.take() else {
            return false;
        };
        if banner.status == GoalStatus::Complete {
            self.dismissed.insert((banner.thread_id, banner.objective));
        }
        true
    }
}

/// The objective being edited in place: a one-line field that replaces it in the tray.
pub(super) struct GoalEdit {
    /// The goal's thread when the edit began: saving sends `/goal <text>` there.
    thread_id: String,
    /// The objective when the edit began; saving it unchanged sends nothing.
    original: String,
    input: Entity<InputState>,
    _enter: Subscription,
}

/// The `/goal <text>` that replaces the goal with `text`, or `None` when there is nothing new to
/// send (empty, or the objective as it was).
pub(crate) fn replace_command(text: &str, original: &str) -> Option<String> {
    let text = text.trim();
    (!text.is_empty() && text != original.trim()).then(|| format!("/goal {text}"))
}

/// The tray's view, drawn by the composer under its card (`Composer::set_below_card`). It
/// renders through the chat, which owns the goal and its listeners, as the shell's cached
/// regions render through `ConnApp`.
pub(crate) struct GoalTray {
    chat: WeakEntity<ChatView>,
}

impl GoalTray {
    pub(super) fn new(chat: WeakEntity<ChatView>) -> Self {
        Self { chat }
    }
}

impl Render for GoalTray {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        self.chat
            .update(cx, |chat, cx| chat.render_goal_tray(window, cx))
            .ok()
            .flatten()
            .unwrap_or_else(|| div().into_any_element())
    }
}

impl ChatView {
    /// Whether a tray button or the edit field holds the focus.
    pub(super) fn goal_tray_focused(&self, window: &Window, cx: &gpui_kit::App) -> bool {
        self.goal_focus.iter().any(|focus| focus.is_focused(window))
            || self
                .goal_edit
                .as_ref()
                .is_some_and(|edit| edit.input.focus_handle(cx).contains_focused(window, cx))
    }

    /// Gives the chat its goal tray's turning-glyph slots on the window's turning host.
    pub(crate) fn set_goal_turning(&mut self, slots: crate::turning::TurningSlots) {
        self.goal_turning = Some(slots);
    }

    /// Takes the open thread's goal (`None` without a thread).
    pub(crate) fn set_goal(&mut self, input: Option<GoalInput>, cx: &mut Context<'_, Self>) {
        if self.goal.last.as_ref() == input.as_ref() {
            return;
        }
        let before = self.goal.banner.clone();
        if let Some(seq) = self.goal.apply(input) {
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(CLEARED_MARKER_FOR).await;
                this.update(cx, |chat, cx| {
                    if chat.goal.expire_cleared(seq) {
                        cx.notify();
                    }
                })
                .ok();
            })
            .detach();
        }
        // An edit ends when its goal settles, goes away or another thread opens.
        let editable = |edit: &GoalEdit| {
            self.goal
                .banner
                .as_ref()
                .is_some_and(|b| b.thread_id == edit.thread_id && !b.status.settled())
        };
        if self.goal_edit.as_ref().is_some_and(|edit| !editable(edit)) {
            self.goal_edit = None;
            cx.notify();
        }
        if self.goal.banner != before {
            cx.notify();
        }
    }

    fn dismiss_goal(&mut self, cx: &mut Context<'_, Self>) {
        if self.goal.dismiss() {
            cx.notify();
        }
    }

    /// Edit: the objective turns into a field holding it, all selected.
    fn start_goal_edit(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let Some(banner) = self.goal.banner.as_ref().filter(|b| !b.status.settled()) else {
            return;
        };
        let (thread_id, original) = (banner.thread_id.clone(), banner.objective.clone());
        let input = cx.new(|cx| {
            let mut state = InputState::new(window, cx);
            state.set_value(original.clone(), window, cx);
            state.select_all(window, cx);
            state
        });
        let enter =
            cx.subscribe_in(
                &input,
                window,
                |chat, _, event: &InputEvent, window, cx| match event {
                    InputEvent::PressEnter { .. } => chat.save_goal_edit(window, cx),
                    InputEvent::Change => cx.notify(),
                    _ => {}
                },
            );
        input.update(cx, |state, cx| state.focus(window, cx));
        self.goal_edit = Some(GoalEdit {
            thread_id,
            original,
            input,
            _enter: enter,
        });
        cx.notify();
    }

    /// Enter or ✓: sends `/goal <text>`, which replaces the goal (`conn_provider::goal` →
    /// `Set`) and restarts goal work on the thread.
    fn save_goal_edit(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        let Some(edit) = self.goal_edit.take() else {
            return;
        };
        self.focus_composer_after_goal_edit(window, cx);
        let text = edit.input.read(cx).value();
        if let Some(command) = replace_command(&text, &edit.original) {
            cx.emit(ChatEvent::GoalCommand {
                thread_id: edit.thread_id,
                command,
            });
        }
        cx.notify();
    }

    /// Esc or ×: the objective comes back as it was; nothing is sent.
    fn cancel_goal_edit(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) {
        if self.goal_edit.take().is_some() {
            self.focus_composer_after_goal_edit(window, cx);
            cx.notify();
        }
    }

    /// The edit is over: the keyboard goes back to the prompt.
    fn focus_composer_after_goal_edit(&self, window: &mut Window, cx: &mut Context<'_, Self>) {
        self.composer
            .update(cx, |composer, cx| composer.focus_input(window, cx));
    }

    /// The tray under the composer card: one line with the goal's glyph, title, status chip,
    /// objective, meta and icon actions. See the module docs.
    pub(super) fn render_goal_tray(
        &self,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Option<AnyElement> {
        let banner = self.goal.banner.as_ref()?;
        let tokens = &self.tokens;
        let fg = hsla(tokens.foreground);
        let muted = hsla(tokens.muted_foreground);
        let button_hover = hsla(queue_tray::button_hover_fill(tokens));
        let row_hover = hsla(queue_tray::row_hover_fill(tokens));
        let (fill, border) = queue_tray::tray_surface_colors(tokens);
        let settled = banner.status.settled();
        let editing = self
            .goal_edit
            .as_ref()
            .filter(|edit| !settled && edit.thread_id == banner.thread_id);
        let (glyph, tone) = match banner.status {
            GoalStatus::Active | GoalStatus::Checking => (CIRCLE_DASHED_DOT, hsla(tokens.goal)),
            GoalStatus::Paused => (PAUSE, muted),
            GoalStatus::Complete => (CHECK_CIRCLE, hsla(tokens.success)),
            GoalStatus::Cleared => (CLEAR_CIRCLE, muted),
            GoalStatus::Error(GoalError::Blocked | GoalError::RunFailed) => {
                (icons::ERROR_CIRCLE, hsla(tokens.destructive))
            }
            GoalStatus::Error(_) => (icons::ERROR_CIRCLE, hsla(tokens.warning)),
        };
        let ring = crate::sidebar::tree::focus_ring(tokens);

        let button = |id: &'static str,
                      ax_id: &'static str,
                      ax_label: &'static str,
                      tip: &'static str,
                      focus: &FocusHandle,
                      glyph: &'static str,
                      action: TrayAction,
                      cx: &mut Context<'_, Self>| {
            let ring = ring.clone();
            let thread_id = banner.thread_id.clone();
            gpui_kit::TestSupportExt::test_support(div().id(id))
                .a11y_button(ax_id, ax_label)
                .track_focus(focus)
                .focus_visible(move |s| s.shadow(vec![ring]))
                .flex()
                .items_center()
                .justify_center()
                .flex_shrink_0()
                .size(px(queue_tray::ICON_BUTTON_PX))
                .rounded(px(queue_tray::ICON_BUTTON_RADIUS_PX))
                .cursor_pointer()
                .hover(move |s| s.bg(button_hover))
                .active(move |s| s.bg(button_hover))
                .on_click(cx.listener(move |chat, _, window, cx| match action {
                    TrayAction::Send(command) => cx.emit(ChatEvent::GoalCommand {
                        thread_id: thread_id.clone(),
                        command: command.to_owned(),
                    }),
                    TrayAction::Edit => chat.start_goal_edit(window, cx),
                    TrayAction::Save => chat.save_goal_edit(window, cx),
                    TrayAction::Cancel => chat.cancel_goal_edit(window, cx),
                    TrayAction::Dismiss => chat.dismiss_goal(cx),
                }))
                .conn_tooltip(tip, tokens)
                .child(icons::icon(glyph, 14.0, muted))
        };

        let mut actions = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(2.0))
            .flex_shrink_0();
        let focus = &self.goal_focus;
        if settled {
            actions = actions.child(button(
                "chat-goal-banner-dismiss",
                "chat.goal.banner.dismiss",
                "Dismiss goal",
                "Dismiss",
                &focus[FOCUS_DISMISS],
                icons::CLOSE,
                TrayAction::Dismiss,
                cx,
            ));
        } else if editing.is_some() {
            actions = actions
                .child(button(
                    "chat-goal-banner-cancel",
                    "chat.goal.banner.cancel",
                    "Cancel editing goal",
                    "Cancel",
                    &focus[FOCUS_CANCEL],
                    icons::CLOSE,
                    TrayAction::Cancel,
                    cx,
                ))
                .child(button(
                    "chat-goal-banner-save",
                    "chat.goal.banner.save",
                    "Save goal",
                    save_tip(banner.status),
                    &focus[FOCUS_SAVE],
                    icons::CHECK,
                    TrayAction::Save,
                    cx,
                ));
        } else {
            if let Some(action) = banner.pause_action() {
                let (glyph, id, ax_id, ax_label, tip) = match action {
                    PauseAction::Pause => (
                        PAUSE,
                        "chat-goal-banner-pause",
                        "chat.goal.banner.pause",
                        "Pause goal",
                        "Pause",
                    ),
                    PauseAction::Resume => (
                        PLAY,
                        "chat-goal-banner-resume",
                        "chat.goal.banner.resume",
                        "Resume goal",
                        "Resume",
                    ),
                };
                actions = actions.child(button(
                    id,
                    ax_id,
                    ax_label,
                    tip,
                    &focus[FOCUS_PAUSE],
                    glyph,
                    TrayAction::Send(action.command()),
                    cx,
                ));
            }
            actions = actions
                .child(button(
                    "chat-goal-banner-edit",
                    "chat.goal.banner.edit",
                    "Edit goal",
                    "Edit",
                    &focus[FOCUS_EDIT],
                    icons::EDIT,
                    TrayAction::Edit,
                    cx,
                ))
                .child(button(
                    "chat-goal-banner-clear",
                    "chat.goal.banner.clear",
                    "Clear goal",
                    "Clear",
                    &focus[FOCUS_CLEAR],
                    icons::DELETE,
                    TrayAction::Send(CLEAR_COMMAND),
                    cx,
                ));
        }

        let raised = |el: gpui_kit::Div| el.relative().top(px(-queue_tray::TEXT_RAISE_PX));
        let title = match banner.status {
            GoalStatus::Complete => "Goal met",
            GoalStatus::Cleared => "Goal cleared",
            _ => "Goal",
        };
        let chip = (!settled && editing.is_none()).then(|| {
            raised(div())
                .flex_shrink_0()
                .px(px(6.0))
                .rounded(px(5.0))
                .bg(tone.opacity(0.14))
                .text_size(px(11.0))
                .line_height(px(16.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(tone)
                .child(banner.status.label())
        });
        let meta = [banner.checks_label(), banner.usage.clone()]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" · ");
        let meta = (!settled && editing.is_none() && !meta.is_empty()).then(|| {
            raised(div())
                .flex_shrink_0()
                .text_size(px(12.0))
                .line_height(px(16.0))
                .text_color(muted)
                .child(meta)
        });
        let objective = match editing {
            Some(edit) => div()
                .flex_1()
                .min_w_0()
                .h(px(24.0))
                .rounded(px(6.0))
                .border_1()
                .border_color(if edit.input.focus_handle(cx).is_focused(window) {
                    hsla_alpha(tokens.goal, 0.6)
                } else {
                    border
                })
                .bg(hsla(super::composer::composer_fill(tokens)))
                .flex()
                .items_center()
                .text_size(px(13.0))
                .text_color(fg)
                .child(
                    // The field's own padding and size, as the lab's: 8px in, 13px text.
                    Input::new(&edit.input)
                        .appearance(false)
                        .h(px(22.0))
                        .w_full()
                        .px(px(8.0))
                        .py(px(0.0))
                        .text_size(px(13.0)),
                )
                .into_any_element(),
            None => {
                let text = raised(div())
                    .id("chat-goal-banner-objective")
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(13.0))
                    .line_height(px(18.0))
                    .text_color(if settled {
                        muted
                    } else {
                        hsla_alpha(tokens.foreground, ROW_TEXT_ALPHA)
                    })
                    .child(banner.objective.clone());
                text.into_any_element()
            }
        };
        let turning = banner.glyph_turns();
        #[cfg(test)]
        self.goal_glyph_turning.set(turning);
        // Named for its glyph, as the sidebar's badges, so tests find it by path.
        let glyph_id = glyph;
        let glyph = goal_glyph(self.goal_turning.as_ref(), glyph, tone, turning);

        let row = div()
            .id("chat-goal-tray-row")
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .w_full()
            .h(px(ROW_HEIGHT_PX))
            .pl(px(ROW_PAD_LEFT_PX))
            .pr(px(queue_tray::ROW_PAD_RIGHT_PX))
            // Concentric with the tray's bottom corners, inside its border.
            .rounded_b(px(TRAY_RADIUS_PX - 1.0))
            .hover(move |s| s.bg(row_hover))
            .child(
                gpui_kit::TestSupportExt::test_support(div().id(glyph_id))
                    .flex_none()
                    .mr(px(2.0))
                    .child(glyph),
            )
            .child(
                raised(div())
                    .flex_shrink_0()
                    .text_size(px(13.0))
                    .line_height(px(18.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(if settled { muted } else { fg })
                    .child(title),
            )
            .children(chip)
            .child(objective)
            .children(meta)
            .child(actions);

        let tray = super::selection::owns_presses(div().id("chat-goal-banner"))
            // A press on the tray outside its buttons and field keeps the focus where it is:
            // the buttons and field take it themselves first, and no ancestor takes it after.
            .on_mouse_down(gpui_kit::MouseButton::Left, |_, window, _| {
                window.prevent_default();
            })
            .a11y(gpui_kit::Role::Status, "chat.goal.banner", banner.a11y_label())
            // The queue tray upside down: inset from the card's sides, its top behind the card.
            .mx(px(queue_tray::TRAY_INSET_PX))
            .mt(px(-TUCK_PX))
            // The card's bottom edge meets the row's top.
            .pt(px(TUCK_PX - 1.0))
            .rounded_b(px(TRAY_RADIUS_PX))
            .bg(fill)
            .border_1()
            .border_t_0()
            .border_color(border)
            .overflow_hidden()
            .text_size(px(UI_FONT_PX))
            .line_height(px(UI_LINE_HEIGHT_PX))
            // Esc leaves an edit before the field or anything else sees it.
            .when(editing.is_some(), |tray| {
                tray.capture_key_down(cx.listener(|chat, event: &KeyDownEvent, window, cx| {
                    if event.keystroke.key == "escape" {
                        cx.stop_propagation();
                        chat.cancel_goal_edit(window, cx);
                    }
                }))
            })
            .child(row);
        Some(gpui_kit::TestSupportExt::test_support(tray).into_any_element())
    }
}

/// The tray's 14px status glyph. While `turning` (a run checks the goal) it is a slot on the
/// window's turning host (`crate::turning`): Core Animation turns it while it stands still, and
/// GPUI paints it while it moves (a scroll, the composer growing) or sits under an overlay.
/// Otherwise it is a still GPUI glyph.
fn goal_glyph(
    slots: Option<&crate::turning::TurningSlots>,
    path: &'static str,
    color: Hsla,
    turning: bool,
) -> AnyElement {
    match slots.filter(|_| turning) {
        Some(slots) => slots.slot(path, color, px(14.0)).into_any_element(),
        None => icons::icon(path, 14.0, color).into_any_element(),
    }
}

/// What a tray button does.
#[derive(Clone, Copy)]
enum TrayAction {
    /// Sends a `/goal …` command to the goal's thread.
    Send(&'static str),
    Edit,
    Save,
    Cancel,
    Dismiss,
}

/// The Save button's tip: saving while a run checks the goal restarts that run.
pub(crate) fn save_tip(status: GoalStatus) -> &'static str {
    if status == GoalStatus::Checking {
        "Save and restart the current run"
    } else {
        "Save"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claude_goal(checks: i64, last_check: Option<&str>) -> OrchestrationV2ProviderGoal {
        OrchestrationV2ProviderGoal {
            objective: "Make the build green".to_owned(),
            status: Wire::Active,
            tokens_used: None,
            token_budget: None,
            time_used_seconds: None,
            checks: Some(checks),
            last_check: last_check.map(str::to_owned),
        }
    }

    fn input(driver: &str, goal: Option<OrchestrationV2ProviderGoal>) -> GoalInput {
        GoalInput {
            thread_id: "t1".to_owned(),
            driver: driver.to_owned(),
            goal,
            live: false,
            failed: false,
        }
    }

    #[test]
    fn claude_goal_shows_checks_and_never_pauses() {
        let banner = goal_banner(&input(
            "claudeAgent",
            Some(claude_goal(2, Some("Tests fail"))),
        ))
        .expect("banner");
        assert_eq!(banner.status, GoalStatus::Active);
        assert_eq!(banner.checks_label().as_deref(), Some("2 checks"));
        assert_eq!(banner.pause_action(), None);
    }

    #[test]
    fn codex_goal_pauses_and_resumes_and_reports_usage() {
        let mut goal = claude_goal(0, None);
        goal.checks = None;
        goal.tokens_used = Some(12_400);
        goal.time_used_seconds = Some(65);
        let banner = goal_banner(&input("codex", Some(goal.clone()))).expect("banner");
        assert_eq!(banner.pause_action(), Some(PauseAction::Pause));
        assert_eq!(banner.checks_label(), None);
        assert!(
            banner
                .usage
                .as_deref()
                .is_some_and(|u| u.starts_with("12.4k tokens"))
        );
        goal.status = Wire::Paused;
        let banner = goal_banner(&input("codex", Some(goal))).expect("banner");
        assert_eq!(banner.status, GoalStatus::Paused);
        assert_eq!(banner.pause_action(), Some(PauseAction::Resume));
    }

    #[test]
    fn statuses_follow_the_wire_and_the_run() {
        let mut live = input("claudeAgent", Some(claude_goal(0, None)));
        live.live = true;
        assert_eq!(
            goal_banner(&live).map(|b| b.status),
            Some(GoalStatus::Checking)
        );
        let mut failed = input("claudeAgent", Some(claude_goal(0, None)));
        failed.failed = true;
        assert_eq!(
            goal_banner(&failed).map(|b| b.status),
            Some(GoalStatus::Error(GoalError::RunFailed))
        );
        let mut blocked = claude_goal(0, None);
        blocked.status = Wire::Blocked;
        assert_eq!(
            goal_banner(&input("codex", Some(blocked))).map(|b| b.status.label()),
            Some("Blocked")
        );
    }

    #[test]
    fn other_providers_and_no_goal_show_nothing() {
        assert_eq!(
            goal_banner(&input("grok", Some(claude_goal(1, None)))),
            None
        );
        assert_eq!(goal_banner(&input("claudeAgent", None)), None);
    }

    #[test]
    fn a_cleared_goal_shows_a_marker_that_expires() {
        let mut state = GoalState::default();
        assert_eq!(
            state.apply(Some(input("claudeAgent", Some(claude_goal(1, None))))),
            None
        );
        let seq = state
            .apply(Some(input("claudeAgent", None)))
            .expect("a cleared marker");
        assert_eq!(state.banner().map(|b| b.status), Some(GoalStatus::Cleared));
        // Another shell update without a goal keeps the marker.
        assert_eq!(state.apply(Some(input("claudeAgent", None))), None);
        assert!(state.banner().is_some());
        assert!(state.expire_cleared(seq));
        assert_eq!(state.banner(), None);
    }

    #[test]
    fn switching_threads_never_shows_a_cleared_marker() {
        let mut state = GoalState::default();
        state.apply(Some(input("claudeAgent", Some(claude_goal(1, None)))));
        let mut other = input("claudeAgent", None);
        other.thread_id = "t2".to_owned();
        assert_eq!(state.apply(Some(other)), None);
        assert_eq!(state.banner(), None);
    }

    #[test]
    fn a_dismissed_met_goal_stays_hidden_until_a_new_goal() {
        let mut state = GoalState::default();
        let mut met = claude_goal(3, None);
        met.status = Wire::Complete;
        state.apply(Some(input("claudeAgent", Some(met.clone()))));
        assert_eq!(state.banner().map(|b| b.status), Some(GoalStatus::Complete));
        assert!(state.dismiss());
        state.apply(Some(input("claudeAgent", Some(met))));
        assert_eq!(state.banner(), None);
        let mut next = claude_goal(0, None);
        next.objective = "Ship it".to_owned();
        state.apply(Some(input("claudeAgent", Some(next))));
        assert_eq!(state.banner().map(|b| b.status), Some(GoalStatus::Active));
    }

    #[test]
    fn saving_an_edit_replaces_the_goal_only_with_new_text() {
        let original = "Make the build green";
        assert_eq!(
            replace_command("  Ship the tray ", original).as_deref(),
            Some("/goal Ship the tray")
        );
        assert_eq!(
            replace_command("   ", original),
            None,
            "empty sends nothing"
        );
        assert_eq!(
            replace_command(" Make the build green", original),
            None,
            "unchanged sends nothing"
        );
    }

    #[test]
    fn the_save_tip_warns_only_while_checking() {
        assert_eq!(
            save_tip(GoalStatus::Checking),
            "Save and restart the current run"
        );
        for status in [
            GoalStatus::Active,
            GoalStatus::Paused,
            GoalStatus::Error(GoalError::Blocked),
        ] {
            assert_eq!(save_tip(status), "Save");
        }
    }

    #[test]
    fn only_a_checking_goal_turns_its_glyph() {
        let mut live = input("claudeAgent", Some(claude_goal(1, None)));
        assert!(!goal_banner(&live).expect("banner").glyph_turns());
        live.live = true;
        assert!(goal_banner(&live).expect("banner").glyph_turns());
    }
}
