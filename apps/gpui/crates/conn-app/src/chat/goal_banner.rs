//! The `/goal` strip above the composer (`goalNowItem` in `ThreadActivityBanners.tsx`).
//!
//! It shows the open thread's goal from the thread shell (`goal`): the objective, its status,
//! how many checks ran and why the last one did not pass. `Clear` sends `/goal clear` to the
//! thread. Codex goals also offer `Pause` and `Resume`; Claude cannot pause a goal, so its strip
//! never does. A met goal settles into a quiet `Goal met` marker the user can dismiss; a goal
//! the thread clears shows `Goal cleared` for a few seconds, then the strip goes away.
//!
//! Only Claude (`claudeAgent`) and Codex (`codex`) threads show it.

use std::collections::HashSet;
use std::time::Duration;

use conn_contract::{OrchestrationV2ProviderGoal, OrchestrationV2ProviderGoalStatus as Wire};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, Context, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _, div, px,
};

use super::color::{hsla, hsla_alpha, opaque};
use super::{CHAT_CONTENT_MAX_WIDTH_PX, ChatEvent, ChatView, UI_FONT_PX, UI_LINE_HEIGHT_PX, icons};
use crate::a11y::ConnA11yExt as _;

/// How long `Goal cleared` stays before the strip goes away.
pub(crate) const CLEARED_MARKER_FOR: Duration = Duration::from_secs(4);

const TARGET: &str = "superhero/target.svg";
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
    /// Why the last check did not pass (Claude's stop hook feedback).
    pub(crate) last_check: Option<String>,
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
        if let Some(check) = &self.last_check {
            parts.push(format!("Last check: {check}"));
        }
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
        last_check: goal
            .last_check
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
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
                        last_check: None,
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

impl ChatView {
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
        if self.goal.banner != before {
            cx.notify();
        }
    }

    fn dismiss_goal(&mut self, cx: &mut Context<'_, Self>) {
        if self.goal.dismiss() {
            cx.notify();
        }
    }

    /// The strip element, directly above the composer.
    pub(super) fn render_goal_banner(&self, cx: &mut Context<'_, Self>) -> Option<AnyElement> {
        let banner = self.goal.banner.as_ref()?;
        let tokens = &self.tokens;
        let fg = hsla(tokens.foreground);
        let muted = hsla(tokens.muted_foreground);
        let hover = hsla(tokens.shell_highlight);
        let settled = banner.status.settled();
        let (icon, tone) = match banner.status {
            GoalStatus::Active | GoalStatus::Checking => (TARGET, hsla(tokens.info)),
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
                      focus: &gpui_kit::FocusHandle,
                      glyph: Option<&'static str>,
                      label: Option<&'static str>,
                      event: Option<ChatEvent>,
                      cx: &mut Context<'_, Self>| {
            let ring = ring.clone();
            gpui_kit::TestSupportExt::test_support(div().id(id))
                .a11y_button(ax_id, ax_label)
                .track_focus(focus)
                .focus_visible(move |s| s.shadow(vec![ring]))
                .flex()
                .items_center()
                .gap(px(4.0))
                .flex_shrink_0()
                .h(px(24.0))
                .px(px(if label.is_some() { 8.0 } else { 5.0 }))
                .rounded(px(6.0))
                .text_size(px(12.0))
                .text_color(fg)
                .cursor_pointer()
                .hover(move |s| s.bg(hover))
                .when_some(glyph, |b, glyph| b.child(icons::icon(glyph, 12.0, muted)))
                .when_some(label, |b, label| b.child(label))
                .on_click(cx.listener(move |chat, _, _, cx| match &event {
                    Some(event) => cx.emit(event.clone()),
                    None => chat.dismiss_goal(cx),
                }))
        };

        let mut actions = div().flex().flex_row().items_center().flex_shrink_0();
        if settled {
            actions = actions.child(button(
                "chat-goal-banner-dismiss",
                "chat.goal.banner.dismiss",
                "Dismiss goal",
                &self.goal_focus[2],
                Some(icons::CLOSE),
                None,
                None,
                cx,
            ));
        } else {
            if let Some(action) = banner.pause_action() {
                let (glyph, label, id, ax_id, ax_label) = match action {
                    PauseAction::Pause => (
                        PAUSE,
                        "Pause",
                        "chat-goal-banner-pause",
                        "chat.goal.banner.pause",
                        "Pause goal",
                    ),
                    PauseAction::Resume => (
                        PLAY,
                        "Resume",
                        "chat-goal-banner-resume",
                        "chat.goal.banner.resume",
                        "Resume goal",
                    ),
                };
                actions = actions.child(button(
                    id,
                    ax_id,
                    ax_label,
                    &self.goal_focus[1],
                    Some(glyph),
                    Some(label),
                    Some(ChatEvent::GoalCommand {
                        thread_id: banner.thread_id.clone(),
                        command: action.command().to_owned(),
                    }),
                    cx,
                ));
            }
            actions = actions.child(button(
                "chat-goal-banner-clear",
                "chat.goal.banner.clear",
                "Clear goal",
                &self.goal_focus[0],
                None,
                Some("Clear"),
                Some(ChatEvent::GoalCommand {
                    thread_id: banner.thread_id.clone(),
                    command: CLEAR_COMMAND.to_owned(),
                }),
                cx,
            ));
        }

        let title = match banner.status {
            GoalStatus::Complete => "Goal met".to_owned(),
            GoalStatus::Cleared => "Goal cleared".to_owned(),
            _ => "Goal".to_owned(),
        };
        let chip = (!settled).then(|| {
            div()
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
        let headline = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .min_w_0()
            .child(
                div()
                    .flex_shrink_0()
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(if settled { muted } else { fg })
                    .child(title),
            )
            .children(chip)
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .truncate()
                    .text_color(if settled { muted } else { fg })
                    .child(banner.objective.clone()),
            )
            .when(!meta.is_empty(), |row| {
                row.child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(12.0))
                        .text_color(muted)
                        .child(meta),
                )
            });
        let last_check = banner
            .last_check
            .as_ref()
            .filter(|_| !settled)
            .map(|check| {
                div()
                    .min_w_0()
                    .truncate()
                    .text_size(px(12.0))
                    .line_height(px(18.0))
                    .text_color(muted)
                    .child(format!("Last check: {check}"))
            });

        let strip = super::selection::owns_presses(div().id("chat-goal-banner"))
            .a11y(gpui_kit::Role::Status, "chat.goal.banner", banner.a11y_label())
            .w_full()
            .mb(px(8.0))
            .max_w(px(CHAT_CONTENT_MAX_WIDTH_PX))
            .mx_auto()
            .pl(px(12.0))
            .pr(px(6.0))
            .py(px(4.0))
            .rounded(px(10.0))
            // Opaque: the strip sits over the timeline's bottom edge.
            .bg(opaque(tokens.shell_control))
            .border_1()
            .border_color(hsla_alpha(tokens.border, 0.8))
            .flex()
            .flex_row()
            .items_start()
            .gap(px(8.0))
            .text_size(px(UI_FONT_PX))
            .line_height(px(UI_LINE_HEIGHT_PX))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(14.0))
                    .mt(px(5.0))
                    .flex_shrink_0()
                    .child(icons::icon(icon, 14.0, tone)),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .py(px(2.0))
                    .child(headline)
                    .children(last_check),
            )
            .child(actions);
        Some(gpui_kit::TestSupportExt::test_support(strip).into_any_element())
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
        assert_eq!(banner.last_check.as_deref(), Some("Tests fail"));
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
}
