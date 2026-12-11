//! The thread's queue as rows: queued messages and queued annotations in one list, in the
//! server's queue order, and the requests each row's controls send.
//!
//! An annotation is a queued message (Conn Server's `annotation` runs). A row's controls map to
//! existing calls: bin is `queued-run.cancel` for a message and `annotations.remove` for an
//! annotation, edit is `annotations.update`, send now is the promote/steer path and the order
//! controls are `queued-run.reorder`.

use std::collections::BTreeMap;

use conn_contract::{
    AnnotationCapture, AnnotationCreateInput, AnnotationEnqueueInput, AnnotationRecord,
    AnnotationRemoveInput, AnnotationStatus, AnnotationUpdateInput, ChatAttachment,
};
use serde_json::Value;

use crate::thread::{ThreadState, TimelineEntry};

/// `annotations.create`.
pub const ANNOTATIONS_CREATE: &str = "annotations.create";
/// `annotations.enqueue`.
pub const ANNOTATIONS_ENQUEUE: &str = "annotations.enqueue";
/// `annotations.update`.
pub const ANNOTATIONS_UPDATE: &str = "annotations.update";
/// `annotations.remove`.
pub const ANNOTATIONS_REMOVE: &str = "annotations.remove";
/// `annotations.reportOpenScope`: what each thread has open, for its agents' annotation tools.
pub const ANNOTATIONS_REPORT_OPEN_SCOPE: &str = "annotations.reportOpenScope";

/// What a queued run sends.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum QueueRowKind {
    Message,
    Annotation,
}

/// One annotation of a queued annotation run, as the server last read it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueuedAnnotation {
    pub id: String,
    pub number: i64,
    pub comment: String,
    pub status: AnnotationStatus,
    pub question: bool,
}

/// The annotation part of a queued run (`kind: "annotation"`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueuedAnnotationRun {
    /// The project on the thread's server that holds the annotations.
    pub project_id: String,
    /// Every id the run sends, in order.
    pub ids: Vec<String>,
    /// The server's snapshot of `ids`, for the row.
    pub annotations: Vec<QueuedAnnotation>,
}

impl QueuedAnnotationRun {
    /// Reads the annotation fields of `run`, or `None` for a message run.
    #[must_use]
    pub fn from_run(run: &conn_contract::OrchestrationV2Run) -> Option<Self> {
        run.kind?;
        let annotations: Vec<QueuedAnnotation> = run
            .annotations
            .iter()
            .flatten()
            .map(|a| QueuedAnnotation {
                id: a.id.clone(),
                number: a.number,
                comment: a.comment.clone(),
                status: a.status,
                question: a.question == Some(true),
            })
            .collect();
        let ids = run
            .annotation_ids
            .clone()
            .unwrap_or_else(|| annotations.iter().map(|a| a.id.clone()).collect());
        Some(Self {
            project_id: run.annotation_project_id.clone().unwrap_or_default(),
            ids,
            annotations,
        })
    }
}

/// What an annotation row draws: the run's first annotation, with the page it was pinned on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnnotationRow {
    pub project_id: String,
    pub id: String,
    pub number: i64,
    pub comment: String,
    pub status: AnnotationStatus,
    pub question: bool,
    /// The page or device the pin sits on ([`annotation_page_label`]); `None` until the project's
    /// annotation list holds the annotation.
    pub page_label: Option<String>,
    /// Every annotation id the run sends. A queued run normally holds one.
    pub ids: Vec<String>,
}

/// One row of the queue.
#[derive(Clone, Debug, PartialEq)]
pub struct QueueRow {
    /// The timeline entry id.
    pub entry_id: String,
    pub run_id: String,
    pub message_id: String,
    pub kind: QueueRowKind,
    /// The message text, or an annotation's comment (the run's message holds its prompt).
    pub text: String,
    pub attachments: Vec<ChatAttachment>,
    pub created_at: String,
    pub created_by_agent: bool,
    /// Set for an annotation row.
    pub annotation: Option<AnnotationRow>,
}

impl ThreadState {
    /// The queue's rows in the server's queue order. `records` is the project's annotation list
    /// (`annotations.subscribe`); it only supplies page labels.
    #[must_use]
    pub fn queue_rows(&self, records: &[AnnotationRecord]) -> Vec<QueueRow> {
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
                } => {
                    let annotation = self
                        .queued_annotation_run(run_id)
                        .and_then(|run| annotation_row(run, records));
                    Some(QueueRow {
                        entry_id: id.clone(),
                        run_id: run_id.clone(),
                        message_id: message_id.clone(),
                        kind: if annotation.is_some() {
                            QueueRowKind::Annotation
                        } else {
                            QueueRowKind::Message
                        },
                        text: annotation
                            .as_ref()
                            .map_or_else(|| text.clone(), |a| a.comment.clone()),
                        attachments: attachments.clone(),
                        created_at: created_at.clone(),
                        created_by_agent: *created_by_agent,
                        annotation,
                    })
                }
                _ => None,
            })
            .collect()
    }
}

fn annotation_row(
    run: &QueuedAnnotationRun,
    records: &[AnnotationRecord],
) -> Option<AnnotationRow> {
    let first = run.annotations.first()?;
    let page_label = records
        .iter()
        .find(|record| record.id == first.id)
        .and_then(annotation_page_label);
    Some(AnnotationRow {
        project_id: run.project_id.clone(),
        id: first.id.clone(),
        number: first.number,
        comment: first.comment.clone(),
        status: first.status,
        question: first.question,
        page_label,
        ids: run.ids.clone(),
    })
}

/// The page an annotation was pinned on, short: host and path for a browser pin
/// (`localhost:3000/settings`), the file's path for a pin on a project file, else its path or
/// device label.
#[must_use]
pub fn annotation_page_label(record: &AnnotationRecord) -> Option<String> {
    fn non_empty(s: &Option<String>) -> Option<&str> {
        s.as_deref().map(str::trim).filter(|s| !s.is_empty())
    }
    if let Some(url) = non_empty(&record.url) {
        if let Some(path) = crate::annotations::file_annotation_path(url) {
            return Some(path.to_owned());
        }
        let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
        let rest = rest.split(['?', '#']).next().unwrap_or(rest);
        let rest = rest.strip_suffix('/').unwrap_or(rest);
        return (!rest.is_empty()).then(|| rest.to_owned());
    }
    non_empty(&record.pathname)
        .or_else(|| non_empty(&record.element))
        .map(str::to_owned)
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
    /// `annotations.update`.
    UpdateAnnotation(AnnotationUpdateInput),
    /// `annotations.create`.
    CreateAnnotation(Box<AnnotationCreateInput>),
    /// `annotations.enqueue`.
    EnqueueAnnotations(AnnotationEnqueueInput),
}

impl QueueRequest {
    /// The RPC method and payload of an annotation request; `None` for an orchestration command.
    #[must_use]
    pub fn rpc(&self) -> Option<(&'static str, Value)> {
        match self {
            Self::RemoveAnnotations(input) => {
                Some((ANNOTATIONS_REMOVE, conn_contract::to_json(input)))
            }
            Self::UpdateAnnotation(input) => {
                Some((ANNOTATIONS_UPDATE, conn_contract::to_json(input)))
            }
            Self::CreateAnnotation(input) => {
                Some((ANNOTATIONS_CREATE, conn_contract::to_json(input.as_ref())))
            }
            Self::EnqueueAnnotations(input) => {
                Some((ANNOTATIONS_ENQUEUE, conn_contract::to_json(input)))
            }
            Self::CancelRun { .. }
            | Self::StartRun { .. }
            | Self::PromoteToSteer { .. }
            | Self::Reorder { .. } => None,
        }
    }
}

impl QueueRow {
    /// Bin: removes an annotation (which cancels its run) or cancels a message's run.
    #[must_use]
    pub fn bin(&self, thread_id: &str) -> QueueRequest {
        match &self.annotation {
            Some(annotation) => QueueRequest::RemoveAnnotations(AnnotationRemoveInput {
                project_id: annotation.project_id.clone(),
                ids: Some(annotation.ids.clone()),
                scope: None,
            }),
            None => QueueRequest::CancelRun {
                thread_id: thread_id.to_owned(),
                run_id: self.run_id.clone(),
            },
        }
    }

    /// Edit for an annotation row: replaces its comment. `None` for a message row, which edits
    /// with `queued-run.edit`, or for a blank comment.
    #[must_use]
    pub fn edit_annotation(&self, comment: &str) -> Option<QueueRequest> {
        let annotation = self.annotation.as_ref()?;
        let comment = comment.trim();
        (!comment.is_empty()).then(|| {
            QueueRequest::UpdateAnnotation(AnnotationUpdateInput {
                project_id: annotation.project_id.clone(),
                id: annotation.id.clone(),
                comment: comment.to_owned(),
            })
        })
    }

    /// Send now: steers the active run when there is one, else starts this run.
    #[must_use]
    pub fn send_now(&self, thread_id: &str, active_run_id: Option<&str>) -> QueueRequest {
        send_now(thread_id, &self.run_id, active_run_id)
    }
}

/// Send now for queued run `run_id` of either kind.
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

/// `annotations.create` that also queues the pin in `thread_id`. The session needs
/// `orchestration:operate` (a create without a thread needs only `preview:operate`), or the
/// server refuses it with `EnvironmentAuthorizationError` before writing anything. A retry of a
/// create whose pin already queued only updates the pin; it does not queue it again.
#[must_use]
pub fn create_annotation_in_thread(
    project_id: &str,
    annotation: AnnotationCapture,
    thread_id: &str,
) -> QueueRequest {
    QueueRequest::CreateAnnotation(Box::new(AnnotationCreateInput {
        project_id: project_id.to_owned(),
        annotation,
        thread_id: Some(thread_id.to_owned()),
    }))
}

/// `annotations.enqueue`: queues existing annotations in `thread_id`, one run each, in order.
/// Needs `orchestration:operate`. An annotation that is done or already queued gets no run.
#[must_use]
pub fn enqueue_annotations(project_id: &str, thread_id: &str, ids: Vec<String>) -> QueueRequest {
    QueueRequest::EnqueueAnnotations(AnnotationEnqueueInput {
        project_id: project_id.to_owned(),
        thread_id: thread_id.to_owned(),
        annotation_ids: ids,
    })
}

/// Pins made in new-thread drafts, waiting for their thread. The thread's launch takes them and
/// queues them with `annotations.enqueue`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DraftAnnotationPins {
    by_draft: BTreeMap<String, DraftPins>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DraftPins {
    project_id: String,
    ids: Vec<String>,
}

impl DraftAnnotationPins {
    /// Keeps `id` (in `project_id`) for `draft_id`. A draft holds pins of one project: a pin
    /// from another project replaces them.
    pub fn add(&mut self, draft_id: &str, project_id: &str, id: &str) {
        let pins = self
            .by_draft
            .entry(draft_id.to_owned())
            .or_insert_with(|| DraftPins {
                project_id: project_id.to_owned(),
                ids: Vec::new(),
            });
        if pins.project_id != project_id {
            pins.project_id = project_id.to_owned();
            pins.ids.clear();
        }
        if !pins.ids.iter().any(|known| known == id) {
            pins.ids.push(id.to_owned());
        }
    }

    /// Forgets a pin, as it is binned before launch.
    pub fn remove(&mut self, draft_id: &str, id: &str) {
        if let Some(pins) = self.by_draft.get_mut(draft_id) {
            pins.ids.retain(|known| known != id);
            if pins.ids.is_empty() {
                self.by_draft.remove(draft_id);
            }
        }
    }

    /// The pin ids `draft_id` holds, in order.
    #[must_use]
    pub fn ids(&self, draft_id: &str) -> &[String] {
        self.by_draft
            .get(draft_id)
            .map_or(&[], |pins| pins.ids.as_slice())
    }

    /// Forgets a discarded draft's pins.
    pub fn discard(&mut self, draft_id: &str) {
        self.by_draft.remove(draft_id);
    }

    /// `draft_id` launched as `thread_id`: takes its pins and returns the `annotations.enqueue`
    /// that queues them there, or `None` without pins.
    pub fn launched(&mut self, draft_id: &str, thread_id: &str) -> Option<QueueRequest> {
        let pins = self.by_draft.remove(draft_id)?;
        Some(enqueue_annotations(&pins.project_id, thread_id, pins.ids))
    }
}

#[cfg(test)]
#[path = "queue_tests.rs"]
mod tests;
