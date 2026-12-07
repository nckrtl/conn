//! The status a sidebar row shows over its mark, and the badge each status draws
//! (`RowStatusBadge.tsx` in the desktop lab).
//!
//! Priority, highest first (Nick, 2026-12-06):
//! 1. Disconnected: the row's environment is switched on but lost, so every other status is stale.
//! 2. Approval, then Question: what the user owes. Both stay pending in state; the row shows the
//!    approval first and the question once the approval is answered.
//! 3. The goal's own state, when the thread pursues a `/goal`.
//! 4. Failed, then the waits, Working and an unseen Done.

use std::collections::HashSet;

use conn_contract::OrchestrationV2ProviderGoalStatus as GoalWire;
use conn_state::environments::Origins;
use conn_state::{PendingSubagentRequest, ThreadShell};
use conn_theme::{Rgba, Tokens};

use super::thread_list::parse_iso8601_unix_secs;

/// Status pill in the card's top-right slot (`topStatus` in `SidebarThreadRow.tsx`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RowStatus {
    /// The environment the thread lives on is switched on but lost.
    Disconnected,
    Working,
    /// The thread pursues a `/goal`: the goal's state wins over the run's.
    Goal(GoalBadge),
    Waiting,
    Approval,
    Input,
    Failed,
    Done,
}

/// The goal's state as its row shows it (`goalBadge` in the lab).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GoalBadge {
    /// A run works toward the goal: pink, turning.
    Checking,
    /// Set, with no run working on it: pink, still.
    Active,
    Paused,
    /// Codex stopped on its usage or token budget.
    Limited,
    /// Met, and not seen since: it goes once the thread is opened, like an unread Done.
    Met,
    Blocked,
    /// The goal's run failed.
    RunFailed,
}

impl RowStatus {
    /// Whether the badge turns: work in progress.
    #[must_use]
    pub(crate) fn turns(self) -> bool {
        matches!(self, Self::Working | Self::Goal(GoalBadge::Checking))
    }

    /// The status a row keeps over what its working agents say about it: the working-child rule
    /// turns any other status into Waiting.
    #[must_use]
    pub(crate) fn beats_working_children(self) -> bool {
        matches!(
            self,
            Self::Disconnected | Self::Approval | Self::Input | Self::Goal(_) | Self::Failed
        )
    }
}

/// The badge a status draws over the thread mark: its label, glyph and colour.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Badge {
    pub(crate) label: &'static str,
    pub(crate) glyph: &'static str,
    pub(crate) color: Rgba,
}

const DASHED_DOT: &str = "superhero/circle-dashed-dot.svg";

/// The badge `status` draws, or `None` for Done. Blue is work, green is done, pink is the goal and
/// red is failure or a lost connection.
#[must_use]
pub(crate) fn status_badge(status: RowStatus, tokens: &Tokens) -> Option<Badge> {
    let badge = |label, glyph, color| {
        Some(Badge {
            label,
            glyph,
            color,
        })
    };
    match status {
        RowStatus::Disconnected => badge("Disconnected", "superhero/fast.svg", tokens.destructive),
        RowStatus::Working => badge("Working", DASHED_DOT, tokens.info),
        RowStatus::Goal(goal) => match goal {
            GoalBadge::Checking => badge("Goal", DASHED_DOT, tokens.goal),
            GoalBadge::Active => badge("Goal set", DASHED_DOT, tokens.goal),
            GoalBadge::Paused => badge("Goal paused", "superhero/pause.svg", tokens.goal),
            GoalBadge::Limited => badge("Goal hit a limit", "superhero/warning.svg", tokens.goal),
            GoalBadge::Met => badge("Goal met", "superhero/check-circle.svg", tokens.success),
            GoalBadge::Blocked => badge(
                "Goal blocked",
                "superhero/error-circle.svg",
                tokens.destructive,
            ),
            GoalBadge::RunFailed => badge(
                "Goal run failed",
                "superhero/error-circle.svg",
                tokens.destructive,
            ),
        },
        RowStatus::Waiting | RowStatus::Approval => {
            badge("Waiting", "superhero/clock.svg", tokens.muted_foreground)
        }
        RowStatus::Input => badge("Question", "superhero/help.svg", tokens.warning),
        RowStatus::Failed => badge("Failed", "superhero/error-circle.svg", tokens.destructive),
        RowStatus::Done => None,
    }
}

/// [`resolve_listed_row_status`] for a thread whose subagents ask nothing.
#[must_use]
#[cfg(test)]
pub(crate) fn resolve_row_status(thread: &ThreadShell) -> Option<RowStatus> {
    resolve_listed_row_status(thread, None)
}

/// Port of `resolveSidebarThreadStatus` plus the unseen-completion `Done` pill
/// (`hasUnseenCompletion`: the latest run completed after the last visit) and the goal's state.
/// What a subagent, side chat or delegated task asks of the user counts as the thread's own
/// request (`pendingSubagentRequest`). A lost connection is no property of the thread; the
/// sidebar puts it first ([`Offline`]).
#[must_use]
pub(crate) fn resolve_listed_row_status(
    thread: &ThreadShell,
    subagent: Option<PendingSubagentRequest>,
) -> Option<RowStatus> {
    use conn_contract::OrchestrationV2PendingRuntimeRequestSummaryKind as Kind;
    use conn_contract::OrchestrationV2ShellThreadStatus as Status;
    let own = thread.pending_runtime_request.as_ref().map(|r| r.kind);
    if subagent == Some(PendingSubagentRequest::Approval)
        || own.is_some_and(|kind| !matches!(kind, Kind::UserInput | Kind::AuthRefresh))
    {
        return Some(RowStatus::Approval);
    }
    if subagent == Some(PendingSubagentRequest::UserInput) || own == Some(Kind::UserInput) {
        return Some(RowStatus::Input);
    }
    if let Some(goal) = goal_badge(thread) {
        return Some(RowStatus::Goal(goal));
    }
    // Work the agent waits on (a subagent, a background task) parks the thread at `idle`, which
    // reads as Waiting whatever its run says (`shellRuntime` `parkAtIdle`).
    if conn_state::sidebar_rows::parks_at_idle(thread) {
        return Some(RowStatus::Waiting);
    }
    if thread.status == Status::Failed {
        return Some(RowStatus::Failed);
    }
    if thread.status == Status::Waiting
        || thread.blocked_on_thread_wait == Some(true) && thread.status == Status::Running
    {
        return Some(RowStatus::Waiting);
    }
    if conn_state::thread_details::shell_thread_live(thread) {
        return Some(RowStatus::Working);
    }
    has_unseen_completion(thread).then_some(RowStatus::Done)
}

/// The goal's state on the row, as the strip above the composer reads it (`goal_banner`):
/// `None` without a goal, for a cleared one, and for a met goal once the thread was seen.
#[must_use]
pub(crate) fn goal_badge(thread: &ThreadShell) -> Option<GoalBadge> {
    use conn_contract::OrchestrationV2ShellThreadStatus as Status;
    let goal = thread_goal(thread)?;
    Some(match goal.status {
        GoalWire::Active if conn_state::thread_details::shell_thread_live(thread) => {
            GoalBadge::Checking
        }
        GoalWire::Active if thread.status == Status::Failed => GoalBadge::RunFailed,
        GoalWire::Active => GoalBadge::Active,
        GoalWire::Paused => GoalBadge::Paused,
        GoalWire::Blocked => GoalBadge::Blocked,
        GoalWire::UsageLimited | GoalWire::BudgetLimited => GoalBadge::Limited,
        // A met goal is news until the thread is opened, then the row goes quiet.
        GoalWire::Complete => return has_unseen_completion(thread).then_some(GoalBadge::Met),
    })
}

/// The thread's `/goal`, when it has one with an objective.
#[must_use]
pub(crate) fn thread_goal(
    thread: &ThreadShell,
) -> Option<&conn_contract::OrchestrationV2ProviderGoal> {
    thread
        .goal
        .as_ref()
        .and_then(Option::as_ref)
        .filter(|goal| !goal.objective.trim().is_empty())
}

/// `hasUnseenCompletion`: completion after the last visit (never for unvisited threads).
#[must_use]
pub(crate) fn has_unseen_completion(thread: &ThreadShell) -> bool {
    let Some(completed) = thread
        .latest_run_completed_at
        .as_ref()
        .and_then(Option::as_deref)
        .and_then(parse_iso8601_unix_secs)
    else {
        return false;
    };
    let Some(visited) = thread.last_visited_at.as_ref().and_then(Option::as_deref) else {
        return false;
    };
    parse_iso8601_unix_secs(visited).is_none_or(|v| completed > v)
}

/// The environments that are switched on but lost, so their rows wear the Disconnected badge.
/// Environments switched off and those connected only on demand are never here.
#[derive(Debug, Default)]
pub(crate) struct Offline<'a> {
    /// Where each thread of the list lives, when it spans linked environments.
    pub(crate) origins: Option<&'a Origins>,
    /// The primary connection is lost.
    pub(crate) primary: bool,
    /// Linked environments that are lost, by id.
    pub(crate) linked: HashSet<String>,
}

impl Offline<'_> {
    /// Whether the environment `thread_id` lives on is lost.
    #[must_use]
    pub(crate) fn holds(&self, thread_id: &str) -> bool {
        match self.origins {
            Some(origins) if origins.is_linked_thread(thread_id) => self
                .linked
                .contains(origins.environment_of_thread(thread_id)),
            _ => self.primary,
        }
    }
}

#[cfg(test)]
mod tests {
    use conn_contract::OrchestrationV2PendingRuntimeRequestSummary as Request;
    use conn_contract::OrchestrationV2PendingRuntimeRequestSummaryKind as Kind;
    use conn_contract::OrchestrationV2ShellThreadStatus as Status;
    use conn_theme::Tokens;

    use super::*;

    fn request(kind: Kind) -> Option<Request> {
        Some(Request {
            id: "req".to_owned(),
            kind,
            created_at: "2026-11-21T00:54:00.000Z".to_owned(),
            blocking: Some(true),
            user_only: None,
        })
    }

    fn goal(status: &str) -> Option<Option<conn_contract::OrchestrationV2ProviderGoal>> {
        Some(Some(
            serde_json::from_value(serde_json::json!({
                "objective": "Ship the sidebar goal badge",
                "status": status,
            }))
            .expect("goal decodes"),
        ))
    }

    /// A fixture thread with no request, no background work and no goal.
    fn quiet_thread() -> ThreadShell {
        let shell = crate::fixture::demo_shell_state();
        let mut thread = shell
            .find_thread("thread-sqlite-wal")
            .expect("fixture thread")
            .clone();
        thread.pending_runtime_request = None;
        thread.pending_background_tasks = None;
        thread.blocked_on_thread_wait = None;
        thread.goal = None;
        thread
    }

    /// Completed after it was last visited.
    fn unseen(thread: &mut ThreadShell) {
        thread.status = Status::Completed;
        thread.activity_run_status = None;
        thread.latest_run_completed_at = Some(Some("2026-11-21T02:00:00.000Z".to_owned()));
        thread.last_visited_at = Some(Some("2026-11-21T01:00:00.000Z".to_owned()));
    }

    #[test]
    fn a_pending_request_resolves_to_input_or_approval_unless_auth_refresh() {
        let mut thread = quiet_thread();
        thread.pending_runtime_request = request(Kind::UserInput);
        assert_eq!(resolve_row_status(&thread), Some(RowStatus::Input));
        thread.pending_runtime_request = request(Kind::Permission);
        assert_eq!(resolve_row_status(&thread), Some(RowStatus::Approval));
        thread.pending_runtime_request = request(Kind::McpElicitation);
        assert_eq!(resolve_row_status(&thread), Some(RowStatus::Approval));
        thread.pending_runtime_request = request(Kind::AuthRefresh);
        assert_ne!(resolve_row_status(&thread), Some(RowStatus::Approval));
    }

    /// Approval comes before Question, and neither hides the other: with an approval and a
    /// question both pending, the row shows the approval; once it is answered, the question.
    #[test]
    fn approval_shows_before_question_and_the_question_follows_once_the_approval_is_answered() {
        let mut thread = quiet_thread();
        thread.status = Status::Running;
        // The thread's own approval and a subagent's question.
        thread.pending_runtime_request = request(Kind::Permission);
        let question = Some(PendingSubagentRequest::UserInput);
        assert_eq!(
            resolve_listed_row_status(&thread, question),
            Some(RowStatus::Approval)
        );
        thread.pending_runtime_request = None;
        assert_eq!(
            resolve_listed_row_status(&thread, question),
            Some(RowStatus::Input),
            "the question shows once the approval is answered"
        );
        // The thread's own question and a subagent's approval.
        thread.pending_runtime_request = request(Kind::UserInput);
        assert_eq!(
            resolve_listed_row_status(&thread, Some(PendingSubagentRequest::Approval)),
            Some(RowStatus::Approval)
        );
        assert_eq!(
            resolve_listed_row_status(&thread, None),
            Some(RowStatus::Input),
            "the question shows once the subagent's approval is answered"
        );
    }

    #[test]
    fn requests_beat_the_goal_and_the_goal_beats_failure_and_both_waits() {
        let mut thread = quiet_thread();
        thread.status = Status::Running;
        thread.goal = goal("blocked");
        assert_eq!(
            resolve_row_status(&thread),
            Some(RowStatus::Goal(GoalBadge::Blocked))
        );
        thread.pending_runtime_request = request(Kind::UserInput);
        assert_eq!(resolve_row_status(&thread), Some(RowStatus::Input));
        thread.pending_runtime_request = request(Kind::Permission);
        assert_eq!(resolve_row_status(&thread), Some(RowStatus::Approval));
        thread.pending_runtime_request = None;
        for (subagent, status) in [
            (PendingSubagentRequest::UserInput, RowStatus::Input),
            (PendingSubagentRequest::Approval, RowStatus::Approval),
        ] {
            assert_eq!(
                resolve_listed_row_status(&thread, Some(subagent)),
                Some(status)
            );
        }
        // An auth refresh is no request of the user's.
        thread.pending_runtime_request = request(Kind::AuthRefresh);
        assert_eq!(
            resolve_row_status(&thread),
            Some(RowStatus::Goal(GoalBadge::Blocked))
        );
        thread.pending_runtime_request = None;

        // A server wait, a thread wait and parked work: the goal still shows.
        thread.status = Status::Waiting;
        assert_eq!(
            resolve_row_status(&thread),
            Some(RowStatus::Goal(GoalBadge::Blocked))
        );
        thread.status = Status::Running;
        thread.blocked_on_thread_wait = Some(true);
        assert_eq!(
            resolve_row_status(&thread),
            Some(RowStatus::Goal(GoalBadge::Blocked))
        );
        thread.blocked_on_thread_wait = None;
        thread.pending_background_tasks = Some(Some(vec![
            serde_json::from_value(serde_json::json!({ "kind": "subagent", "taskId": "s" }))
                .expect("task decodes"),
        ]));
        assert_eq!(
            resolve_row_status(&thread),
            Some(RowStatus::Goal(GoalBadge::Blocked))
        );
        thread.pending_background_tasks = None;
        // A failed run.
        thread.status = Status::Failed;
        assert_eq!(
            resolve_row_status(&thread),
            Some(RowStatus::Goal(GoalBadge::Blocked))
        );
    }

    #[test]
    fn the_goal_state_maps_onto_its_badge() {
        let mut thread = quiet_thread();
        thread.status = Status::Running;
        for (wire, live, failed) in [
            ("active", GoalBadge::Checking, GoalBadge::RunFailed),
            ("paused", GoalBadge::Paused, GoalBadge::Paused),
            ("blocked", GoalBadge::Blocked, GoalBadge::Blocked),
            ("usage_limited", GoalBadge::Limited, GoalBadge::Limited),
            ("budget_limited", GoalBadge::Limited, GoalBadge::Limited),
        ] {
            thread.goal = goal(wire);
            thread.status = Status::Running;
            assert_eq!(
                resolve_row_status(&thread),
                Some(RowStatus::Goal(live)),
                "{wire} while a run works"
            );
            thread.status = Status::Failed;
            assert_eq!(
                resolve_row_status(&thread),
                Some(RowStatus::Goal(failed)),
                "{wire} after a failed run"
            );
        }
        // Active with no run: still.
        thread.goal = goal("active");
        thread.status = Status::Completed;
        thread.activity_run_status = None;
        assert_eq!(
            resolve_row_status(&thread),
            Some(RowStatus::Goal(GoalBadge::Active))
        );
        // Cleared: back to the run's status.
        thread.status = Status::Running;
        let blank = Some(Some(
            serde_json::from_value(serde_json::json!({ "objective": "  ", "status": "active" }))
                .expect("goal decodes"),
        ));
        for cleared in [Some(None), None, blank] {
            thread.goal = cleared;
            assert_eq!(resolve_row_status(&thread), Some(RowStatus::Working));
        }
    }

    /// A met goal is news like an unseen Done: it shows until the thread is opened, then the row
    /// has no badge.
    #[test]
    fn a_met_goal_shows_until_the_thread_is_opened() {
        let mut thread = quiet_thread();
        thread.goal = goal("complete");
        unseen(&mut thread);
        assert_eq!(
            resolve_row_status(&thread),
            Some(RowStatus::Goal(GoalBadge::Met))
        );
        // Opened after the run completed.
        thread.last_visited_at = Some(Some("2026-11-21T03:00:00.000Z".to_owned()));
        assert_eq!(resolve_row_status(&thread), None);
        // A new run on a met goal is plain work.
        thread.status = Status::Running;
        assert_eq!(resolve_row_status(&thread), Some(RowStatus::Working));
    }

    #[test]
    fn work_the_agent_waits_on_parks_a_finished_thread_at_waiting() {
        let task =
            |json: serde_json::Value| -> conn_contract::OrchestrationV2PendingBackgroundTask {
                serde_json::from_value(json).expect("task decodes")
            };
        let mut thread = quiet_thread();
        thread.status = Status::Completed;
        thread.activity_run_status = None;
        thread.latest_run_completed_at = Some(Some("2026-11-21T01:00:00.000Z".to_owned()));
        thread.last_visited_at = Some(Some("2026-11-21T02:00:00.000Z".to_owned()));
        assert_eq!(
            resolve_row_status(&thread),
            None,
            "a visited, finished thread is quiet"
        );

        thread.pending_background_tasks = Some(Some(vec![task(
            serde_json::json!({ "kind": "subagent", "taskId": "s" }),
        )]));
        assert_eq!(resolve_row_status(&thread), Some(RowStatus::Waiting));

        thread.pending_background_tasks = Some(Some(vec![task(
            serde_json::json!({ "kind": "command", "taskId": "c" }),
        )]));
        assert_eq!(
            resolve_row_status(&thread),
            None,
            "a command the agent does not wait on holds nothing"
        );
        thread.pending_background_tasks = Some(Some(vec![task(
            serde_json::json!({ "kind": "command", "taskId": "c", "awaited": true }),
        )]));
        assert_eq!(resolve_row_status(&thread), Some(RowStatus::Waiting));

        // A failure is not parked.
        thread.status = Status::Failed;
        assert_eq!(resolve_row_status(&thread), Some(RowStatus::Failed));
    }

    #[test]
    fn an_unseen_finished_run_reads_done_and_draws_no_badge() {
        let mut thread = quiet_thread();
        unseen(&mut thread);
        assert_eq!(resolve_row_status(&thread), Some(RowStatus::Done));
        let tokens = Tokens::derive(&conn_theme::theme_by_id("dark-ocean").expect("a theme"));
        assert_eq!(status_badge(RowStatus::Done, &tokens), None);
    }

    /// Blue is work, green is done, pink is the goal, red is failure or a lost connection, in
    /// light and dark; every glyph ships.
    #[test]
    fn each_badge_has_its_glyph_and_colour_in_light_and_dark() {
        for theme_id in ["dark-ocean", "t3-code-light"] {
            let tokens = Tokens::derive(&conn_theme::theme_by_id(theme_id).expect("a theme"));
            let dashed = "superhero/circle-dashed-dot.svg";
            for (status, label, glyph, color) in [
                (RowStatus::Working, "Working", dashed, tokens.info),
                (
                    RowStatus::Goal(GoalBadge::Checking),
                    "Goal",
                    dashed,
                    tokens.goal,
                ),
                (
                    RowStatus::Goal(GoalBadge::Active),
                    "Goal set",
                    dashed,
                    tokens.goal,
                ),
                (
                    RowStatus::Goal(GoalBadge::Paused),
                    "Goal paused",
                    "superhero/pause.svg",
                    tokens.goal,
                ),
                (
                    RowStatus::Goal(GoalBadge::Limited),
                    "Goal hit a limit",
                    "superhero/warning.svg",
                    tokens.goal,
                ),
                (
                    RowStatus::Goal(GoalBadge::Met),
                    "Goal met",
                    "superhero/check-circle.svg",
                    tokens.success,
                ),
                (
                    RowStatus::Goal(GoalBadge::Blocked),
                    "Goal blocked",
                    "superhero/error-circle.svg",
                    tokens.destructive,
                ),
                (
                    RowStatus::Goal(GoalBadge::RunFailed),
                    "Goal run failed",
                    "superhero/error-circle.svg",
                    tokens.destructive,
                ),
                (
                    RowStatus::Disconnected,
                    "Disconnected",
                    "superhero/fast.svg",
                    tokens.destructive,
                ),
                (
                    RowStatus::Failed,
                    "Failed",
                    "superhero/error-circle.svg",
                    tokens.destructive,
                ),
                (
                    RowStatus::Input,
                    "Question",
                    "superhero/help.svg",
                    tokens.warning,
                ),
                (
                    RowStatus::Waiting,
                    "Waiting",
                    "superhero/clock.svg",
                    tokens.muted_foreground,
                ),
                (
                    RowStatus::Approval,
                    "Waiting",
                    "superhero/clock.svg",
                    tokens.muted_foreground,
                ),
            ] {
                assert_eq!(
                    status_badge(status, &tokens),
                    Some(Badge {
                        label,
                        glyph,
                        color
                    }),
                    "{theme_id} {status:?}"
                );
                assert!(
                    gpui_kit::AssetSource::load(&crate::superhero::AppAssets, glyph)
                        .ok()
                        .flatten()
                        .is_some(),
                    "{glyph} ships"
                );
            }
            assert_ne!(tokens.goal, tokens.info, "{theme_id}");
            assert_ne!(tokens.goal, tokens.success, "{theme_id}");
            assert_ne!(tokens.goal, tokens.destructive, "{theme_id}");
        }
    }

    #[test]
    fn only_work_in_progress_turns() {
        let turning: Vec<_> = [
            RowStatus::Disconnected,
            RowStatus::Working,
            RowStatus::Goal(GoalBadge::Checking),
            RowStatus::Goal(GoalBadge::Active),
            RowStatus::Goal(GoalBadge::Paused),
            RowStatus::Goal(GoalBadge::Met),
            RowStatus::Waiting,
            RowStatus::Approval,
            RowStatus::Input,
            RowStatus::Failed,
            RowStatus::Done,
        ]
        .into_iter()
        .filter(|status| status.turns())
        .collect();
        assert_eq!(
            turning,
            [RowStatus::Working, RowStatus::Goal(GoalBadge::Checking)]
        );
    }

    #[test]
    fn a_thread_is_offline_when_its_own_environment_is_lost() {
        let mut shells = conn_state::environments::LinkedShells::default();
        shells.ensure("mini", "mini");
        shells.restore(
            "mini",
            crate::ui_tests::linked_mini_shell("/tmp/mini", "On mini"),
        );
        let merged = shells.merged("nick", "nick", &conn_state::ShellState::default());
        let mut offline = Offline {
            origins: Some(&merged.origins),
            primary: false,
            linked: HashSet::from(["mini".to_owned()]),
        };
        assert!(offline.holds("thread-mini"));
        assert!(!offline.holds("primary-thread"));
        offline.linked.clear();
        offline.primary = true;
        assert!(!offline.holds("thread-mini"));
        assert!(offline.holds("primary-thread"));
        assert!(!Offline::default().holds("primary-thread"));
    }
}
