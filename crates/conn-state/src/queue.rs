//! The thread's queue as rows, in the server's queue order, and the requests each row's controls
//! send. Also the annotation requests the desktop sends: create, remove and the claim controls.
//!
//! Every queued run is a message row. Annotations no longer queue in threads: a thread claims one
//! (`annotations.claim`). An older server can still hold an `annotation` run; it shows as a
//! message row with the run's message (the server's prompt) as its text. Bin is
//! `queued-run.cancel`, edit is `queued-run.edit`, send now is the promote/steer path and the
//! order controls are `queued-run.reorder`.

use conn_contract::{
    AnnotationCapture, AnnotationClaimInput, AnnotationCompleteInput, AnnotationCreateInput,
    AnnotationReleaseInput, AnnotationRemoveInput, ChatAttachment,
};
use serde_json::Value;

use crate::annotations::ClaimChange;
use crate::thread::{ThreadState, TimelineEntry};

/// `annotations.create`.
pub const ANNOTATIONS_CREATE: &str = "annotations.create";
/// `annotations.claim`.
pub const ANNOTATIONS_CLAIM: &str = "annotations.claim";
/// `annotations.complete`.
pub const ANNOTATIONS_COMPLETE: &str = "annotations.complete";
/// `annotations.release`.
pub const ANNOTATIONS_RELEASE: &str = "annotations.release";
/// `annotations.remove`.
pub const ANNOTATIONS_REMOVE: &str = "annotations.remove";

/// One row of the queue: a queued run's message.
#[derive(Clone, Debug, PartialEq)]
pub struct QueueRow {
    /// The timeline entry id.
    pub entry_id: String,
    pub run_id: String,
    pub message_id: String,
    /// The message text.
    pub text: String,
    pub attachments: Vec<ChatAttachment>,
    pub created_at: String,
    pub created_by_agent: bool,
}

impl ThreadState {
    /// The queue's rows in the server's queue order.
    #[must_use]
    pub fn queue_rows(&self) -> Vec<QueueRow> {
        self.entries
            .iter()
            .filter_map(|entry| match entry {
                TimelineEntry::QueuedUser {
                    id,
                    run_id,
                    message_id,
                    text,
                    attachments,
                    created_at,
                    created_by_agent,
                } => Some(QueueRow {
                    entry_id: id.clone(),
                    run_id: run_id.clone(),
                    message_id: message_id.clone(),
                    text: text.clone(),
                    attachments: attachments.clone(),
                    created_at: created_at.clone(),
                    created_by_agent: *created_by_agent,
                }),
                _ => None,
            })
            .collect()
    }
}

/// A request a queue control sends. Orchestration commands carry their fields; the client turns
/// them into `orchestration.dispatchCommand` calls (`conn_client::commands`).
#[derive(Clone, Debug, PartialEq)]
pub enum QueueRequest {
    /// `queued-run.cancel`.
    CancelRun { thread_id: String, run_id: String },
    /// `queued-run.start`.
    StartRun { thread_id: String, run_id: String },
    /// `queued-message.promote-to-steer`.
    PromoteToSteer {
        thread_id: String,
        run_id: String,
        target_run_id: String,
    },
    /// `queued-run.reorder`: put `run_id` right before `before_run_id`, or last when `None`.
    Reorder {
        thread_id: String,
        run_id: String,
        before_run_id: Option<String>,
    },
    /// `annotations.remove`.
    RemoveAnnotations(AnnotationRemoveInput),
    /// `annotations.create`.
    CreateAnnotation(Box<AnnotationCreateInput>),
    /// `annotations.claim`.
    ClaimAnnotation(AnnotationClaimInput),
    /// `annotations.complete`.
    CompleteAnnotation(AnnotationCompleteInput),
    /// `annotations.release`.
    ReleaseAnnotation(AnnotationReleaseInput),
}

impl QueueRequest {
    /// The RPC method and payload of an annotation request; `None` for an orchestration command.
    #[must_use]
    pub fn rpc(&self) -> Option<(&'static str, Value)> {
        match self {
            Self::RemoveAnnotations(input) => {
                Some((ANNOTATIONS_REMOVE, conn_contract::to_json(input)))
            }
            Self::CreateAnnotation(input) => {
                Some((ANNOTATIONS_CREATE, conn_contract::to_json(input.as_ref())))
            }
            Self::ClaimAnnotation(input) => {
                Some((ANNOTATIONS_CLAIM, conn_contract::to_json(input)))
            }
            Self::CompleteAnnotation(input) => {
                Some((ANNOTATIONS_COMPLETE, conn_contract::to_json(input)))
            }
            Self::ReleaseAnnotation(input) => {
                Some((ANNOTATIONS_RELEASE, conn_contract::to_json(input)))
            }
            Self::CancelRun { .. }
            | Self::StartRun { .. }
            | Self::PromoteToSteer { .. }
            | Self::Reorder { .. } => None,
        }
    }
}

impl QueueRow {
    /// Bin: cancels the run (`queued-run.cancel`).
    #[must_use]
    pub fn bin(&self, thread_id: &str) -> QueueRequest {
        QueueRequest::CancelRun {
            thread_id: thread_id.to_owned(),
            run_id: self.run_id.clone(),
        }
    }

    /// Send now: steers the active run when there is one, else starts this run.
    #[must_use]
    pub fn send_now(&self, thread_id: &str, active_run_id: Option<&str>) -> QueueRequest {
        send_now(thread_id, &self.run_id, active_run_id)
    }
}

/// Send now for queued run `run_id`.
#[must_use]
pub fn send_now(thread_id: &str, run_id: &str, active_run_id: Option<&str>) -> QueueRequest {
    match active_run_id {
        Some(target) => QueueRequest::PromoteToSteer {
            thread_id: thread_id.to_owned(),
            run_id: run_id.to_owned(),
            target_run_id: target.to_owned(),
        },
        None => QueueRequest::StartRun {
            thread_id: thread_id.to_owned(),
            run_id: run_id.to_owned(),
        },
    }
}

/// Moves `run_id` to index `to` of `rows` (drag reorder; `to` is clamped). `None` when the row
/// is missing or already there.
#[must_use]
pub fn reorder_to(
    thread_id: &str,
    rows: &[QueueRow],
    run_id: &str,
    to: usize,
) -> Option<QueueRequest> {
    let from = rows.iter().position(|row| row.run_id == run_id)?;
    let to = to.min(rows.len().saturating_sub(1));
    if from == to {
        return None;
    }
    // The run lands before the row now at `to` when moving up, or after it when moving down.
    let anchor = if to < from { to } else { to + 1 };
    let before_run_id = rows.get(anchor).map(|row| row.run_id.clone());
    Some(QueueRequest::Reorder {
        thread_id: thread_id.to_owned(),
        run_id: run_id.to_owned(),
        before_run_id,
    })
}

/// Move up one place. `None` for the first row.
#[must_use]
pub fn move_up(thread_id: &str, rows: &[QueueRow], run_id: &str) -> Option<QueueRequest> {
    let from = rows.iter().position(|row| row.run_id == run_id)?;
    reorder_to(thread_id, rows, run_id, from.checked_sub(1)?)
}

/// Move down one place. `None` for the last row.
#[must_use]
pub fn move_down(thread_id: &str, rows: &[QueueRow], run_id: &str) -> Option<QueueRequest> {
    let from = rows.iter().position(|row| row.run_id == run_id)?;
    if from + 1 >= rows.len() {
        return None;
    }
    reorder_to(thread_id, rows, run_id, from + 1)
}

/// `annotations.create`: saves a pin in `project_id`. It queues nowhere; a thread claims it.
#[must_use]
pub fn create_annotation(project_id: &str, annotation: AnnotationCapture) -> QueueRequest {
    QueueRequest::CreateAnnotation(Box::new(AnnotationCreateInput {
        project_id: project_id.to_owned(),
        annotation,
        thread_id: None,
    }))
}

/// The request for `change` to annotation `id` of `project_id`. Claim takes the claiming
/// thread, `thread_id`, and is `None` without one (a new-thread draft has no thread yet).
/// Release and Complete act on any claim, so they ignore it.
#[must_use]
pub fn claim_change_request(
    project_id: &str,
    id: &str,
    change: ClaimChange,
    thread_id: Option<&str>,
) -> Option<QueueRequest> {
    let project_id = project_id.to_owned();
    let id = id.to_owned();
    Some(match change {
        ClaimChange::Claim => QueueRequest::ClaimAnnotation(AnnotationClaimInput {
            project_id,
            id,
            thread_id: thread_id?.to_owned(),
        }),
        ClaimChange::Release => QueueRequest::ReleaseAnnotation(AnnotationReleaseInput {
            project_id,
            id,
            summary: None,
            question: None,
        }),
        ClaimChange::Complete => QueueRequest::CompleteAnnotation(AnnotationCompleteInput {
            project_id,
            id,
            summary: None,
        }),
    })
}

#[cfg(test)]
#[path = "queue_tests.rs"]
mod tests;
