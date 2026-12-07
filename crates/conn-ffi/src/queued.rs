//! The queue: its rows (queued messages and queued annotations) and their actions (desktop's
//! `Send now`, `Edit`, `Remove`, reorder).

use conn_contract::{AnnotationStatus, ChatAttachment, OrchestrationV2Command};
use conn_state::QueueRequest;

use crate::FfiError;
use crate::types::FfiAttachment;

/// What a queued run sends.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum, serde::Serialize, serde::Deserialize)]
pub enum FfiQueueRowKind {
    Message,
    Annotation,
}

/// An annotation's state as its queue row shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum, serde::Serialize, serde::Deserialize)]
pub enum FfiAnnotationStatus {
    Todo,
    InProgress,
    Done,
}

impl From<AnnotationStatus> for FfiAnnotationStatus {
    fn from(status: AnnotationStatus) -> Self {
        match status {
            AnnotationStatus::Todo => Self::Todo,
            AnnotationStatus::InProgress => Self::InProgress,
            AnnotationStatus::Done => Self::Done,
        }
    }
}

/// What an annotation row draws (`conn_state::AnnotationRow`).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record, serde::Serialize, serde::Deserialize)]
pub struct FfiQueueAnnotation {
    pub project_id: String,
    pub id: String,
    pub number: i64,
    pub comment: String,
    pub status: FfiAnnotationStatus,
    pub question: bool,
    /// The page or device the pin sits on; `None` until the project's annotation list
    /// ([`crate::ConnCore::follow_annotations`]) holds it.
    pub page_label: Option<String>,
    /// Every annotation id the run sends; bin removes them all.
    pub ids: Vec<String>,
}

/// One queue row (`conn_state::QueueRow`).
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record, serde::Serialize, serde::Deserialize)]
pub struct FfiQueueRow {
    /// The row's `QueuedUser` entry id.
    pub entry_id: String,
    pub run_id: String,
    pub message_id: String,
    pub kind: FfiQueueRowKind,
    /// The message text, or the annotation's comment.
    pub text: String,
    pub created_at: String,
    pub created_by_agent: bool,
    pub attachments: Vec<FfiAttachment>,
    pub annotation: Option<FfiQueueAnnotation>,
}

impl From<&conn_state::QueueRow> for FfiQueueRow {
    fn from(row: &conn_state::QueueRow) -> Self {
        Self {
            entry_id: row.entry_id.clone(),
            run_id: row.run_id.clone(),
            message_id: row.message_id.clone(),
            kind: match row.kind {
                conn_state::QueueRowKind::Message => FfiQueueRowKind::Message,
                conn_state::QueueRowKind::Annotation => FfiQueueRowKind::Annotation,
            },
            text: row.text.clone(),
            created_at: row.created_at.clone(),
            created_by_agent: row.created_by_agent,
            attachments: row.attachments.iter().map(FfiAttachment::from).collect(),
            annotation: row.annotation.as_ref().map(|a| FfiQueueAnnotation {
                project_id: a.project_id.clone(),
                id: a.id.clone(),
                number: a.number,
                comment: a.comment.clone(),
                status: a.status.into(),
                question: a.question,
                page_label: a.page_label.clone(),
                ids: a.ids.clone(),
            }),
        }
    }
}

/// Fills in the annotation rows' page labels from the followed projects' annotation lists.
pub(crate) fn label_pages(
    rows: &mut [FfiQueueRow],
    records: &std::collections::HashMap<String, Vec<conn_contract::AnnotationRecord>>,
) {
    for annotation in rows.iter_mut().filter_map(|row| row.annotation.as_mut()) {
        if let Some(record) = records
            .get(&annotation.project_id)
            .and_then(|list| list.iter().find(|record| record.id == annotation.id))
        {
            annotation.page_label = conn_state::annotation_page_label(record);
        }
    }
}

/// How a [`QueueRequest`] reaches the server.
#[derive(Debug)]
pub(crate) enum QueueCall {
    /// `orchestration.dispatchCommand`.
    Command(OrchestrationV2Command),
    /// A unary RPC (`annotations.*`).
    Rpc(&'static str, serde_json::Value),
}

/// Builds the call for a queue control's request.
pub(crate) fn queue_call(request: &QueueRequest) -> Result<QueueCall, serde_json::Error> {
    use conn_client::commands;
    use conn_contract::to_json;
    let command = match request {
        QueueRequest::CancelRun { thread_id, run_id } => {
            commands::cancel_queued_run(thread_id, run_id)
        }
        QueueRequest::StartRun { thread_id, run_id } => {
            commands::start_queued_run(thread_id, run_id)
        }
        QueueRequest::PromoteToSteer {
            thread_id,
            run_id,
            target_run_id,
        } => commands::promote_queued_to_steer(thread_id, run_id, target_run_id),
        QueueRequest::Reorder {
            thread_id,
            run_id,
            before_run_id,
        } => commands::reorder_queued_run(thread_id, run_id, before_run_id.as_deref()),
        QueueRequest::RemoveAnnotations(input) => {
            return Ok(QueueCall::Rpc(
                conn_state::ANNOTATIONS_REMOVE,
                to_json(input),
            ));
        }
        QueueRequest::UpdateAnnotation(input) => {
            return Ok(QueueCall::Rpc(
                conn_state::ANNOTATIONS_UPDATE,
                to_json(input),
            ));
        }
        QueueRequest::CreateAnnotation(input) => {
            return Ok(QueueCall::Rpc(
                conn_state::ANNOTATIONS_CREATE,
                to_json(input.as_ref()),
            ));
        }
        QueueRequest::EnqueueAnnotations(input) => {
            return Ok(QueueCall::Rpc(
                conn_state::ANNOTATIONS_ENQUEUE,
                to_json(input),
            ));
        }
    }?;
    Ok(QueueCall::Command(command))
}

/// `Send now`, as desktop picks it: steer the active run when there is one, else start the queued
/// run (`ConnApp::promote_queued_message`). The same for message and annotation rows.
pub(crate) fn send_now_command(
    thread_id: &str,
    run_id: &str,
    active_run_id: Option<&str>,
) -> Result<OrchestrationV2Command, serde_json::Error> {
    match active_run_id {
        Some(target) => conn_client::commands::promote_queued_to_steer(thread_id, run_id, target),
        None => conn_client::commands::start_queued_run(thread_id, run_id),
    }
}

/// The attachments a `queued-run.edit` sends.
///
/// `None` leaves the message's files as they are (the server keeps them when the field is
/// absent). Otherwise the kept files, in their order, then the new uploads. `existing` is the
/// queued message's files as the core knows them; `None` means the run left the queue.
pub(crate) fn edit_attachments(
    existing: Option<Vec<ChatAttachment>>,
    kept_ids: Option<Vec<String>>,
    uploaded: Vec<ChatAttachment>,
) -> Result<Option<Vec<ChatAttachment>>, FfiError> {
    if kept_ids.is_none() && uploaded.is_empty() {
        return Ok(None);
    }
    let existing = existing.ok_or_else(|| FfiError::InvalidInput {
        message: "This message is no longer queued.".to_owned(),
    })?;
    let mut attachments: Vec<ChatAttachment> = match kept_ids {
        Some(ids) => existing
            .into_iter()
            .filter(|attachment| ids.contains(&FfiAttachment::from(attachment).id))
            .collect(),
        None => existing,
    };
    attachments.extend(uploaded);
    Ok(Some(attachments))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn file(id: &str) -> ChatAttachment {
        conn_contract::from_json(json!({
            "type": "file",
            "id": id,
            "name": format!("{id}.txt"),
            "mimeType": "text/plain",
            "sizeBytes": 4,
        }))
        .expect("valid file attachment")
    }

    fn ids(attachments: &[ChatAttachment]) -> Vec<String> {
        attachments
            .iter()
            .map(|attachment| FfiAttachment::from(attachment).id)
            .collect()
    }

    #[test]
    fn send_now_steers_the_active_run_or_starts_the_queued_one() {
        let steer = conn_contract::to_json(
            &send_now_command("t1", "run-q", Some("run-active")).expect("promote builds"),
        );
        assert_eq!(steer["type"], json!("queued-message.promote-to-steer"));
        assert_eq!(steer["queuedRunId"], json!("run-q"));
        assert_eq!(steer["targetRunId"], json!("run-active"));

        let start =
            conn_contract::to_json(&send_now_command("t1", "run-q", None).expect("start builds"));
        assert_eq!(start["type"], json!("queued-run.start"));
        assert_eq!(start["runId"], json!("run-q"));
    }

    fn annotation_row() -> FfiQueueRow {
        FfiQueueRow::from(&conn_state::QueueRow {
            entry_id: "turn-item:msg-a".to_owned(),
            run_id: "run-a".to_owned(),
            message_id: "msg-a".to_owned(),
            kind: conn_state::QueueRowKind::Annotation,
            text: "Rename the button".to_owned(),
            attachments: Vec::new(),
            created_at: "2026-12-06T12:00:00.000Z".to_owned(),
            created_by_agent: false,
            annotation: Some(conn_state::AnnotationRow {
                project_id: "proj-1".to_owned(),
                id: "ann-4".to_owned(),
                number: 4,
                comment: "Rename the button".to_owned(),
                status: AnnotationStatus::InProgress,
                question: true,
                page_label: None,
                ids: vec!["ann-4".to_owned()],
            }),
        })
    }

    #[test]
    fn annotation_rows_cross_the_bridge_with_their_fields_and_page() {
        let mut rows = vec![annotation_row()];
        assert_eq!(rows[0].kind, FfiQueueRowKind::Annotation);
        let annotation = rows[0].annotation.clone().expect("annotation");
        assert_eq!(
            (
                annotation.number,
                annotation.id.as_str(),
                annotation.status,
                annotation.question
            ),
            (4, "ann-4", FfiAnnotationStatus::InProgress, true)
        );
        let record: conn_contract::AnnotationRecord = conn_contract::from_json(json!({
            "id": "ann-4", "comment": "c", "url": "https://example.test/settings",
            "projectId": "proj-1", "number": 4, "revision": 1, "status": "in_progress",
            "hasScreenshot": false, "createdAt": "2026-12-06T12:00:00Z"
        }))
        .expect("record");
        let other_project =
            std::collections::HashMap::from([("proj-2".to_owned(), vec![record.clone()])]);
        label_pages(&mut rows, &other_project);
        assert_eq!(
            rows[0]
                .annotation
                .as_ref()
                .and_then(|a| a.page_label.clone()),
            None
        );
        let records = std::collections::HashMap::from([("proj-1".to_owned(), vec![record])]);
        label_pages(&mut rows, &records);
        assert_eq!(
            rows[0]
                .annotation
                .as_ref()
                .and_then(|a| a.page_label.as_deref()),
            Some("example.test/settings")
        );
    }

    fn command_json(request: &QueueRequest) -> serde_json::Value {
        match queue_call(request).expect("builds") {
            QueueCall::Command(command) => conn_contract::to_json(&command),
            QueueCall::Rpc(method, _) => panic!("expected a command, got {method}"),
        }
    }

    fn rpc(request: &QueueRequest) -> (&'static str, serde_json::Value) {
        match queue_call(request).expect("builds") {
            QueueCall::Rpc(method, payload) => (method, payload),
            QueueCall::Command(command) => panic!("expected an RPC, got {command:?}"),
        }
    }

    #[test]
    fn queue_requests_become_the_right_calls() {
        let cancel = command_json(&QueueRequest::CancelRun {
            thread_id: "t1".to_owned(),
            run_id: "run-m".to_owned(),
        });
        assert_eq!(cancel["type"], json!("queued-run.cancel"));
        assert_eq!(cancel["runId"], json!("run-m"));

        let reorder = command_json(&QueueRequest::Reorder {
            thread_id: "t1".to_owned(),
            run_id: "run-a".to_owned(),
            before_run_id: Some("run-m".to_owned()),
        });
        assert_eq!(reorder["type"], json!("queued-run.reorder"));
        assert_eq!(reorder["runId"], json!("run-a"));
        assert_eq!(reorder["beforeRunId"], json!("run-m"));

        let steer = command_json(&conn_state::send_now("t1", "run-a", Some("run-active")));
        assert_eq!(steer["type"], json!("queued-message.promote-to-steer"));
        let start = command_json(&conn_state::send_now("t1", "run-a", None));
        assert_eq!(start["type"], json!("queued-run.start"));

        let row = annotation_row();
        let (method, payload) = rpc(&QueueRequest::RemoveAnnotations(
            conn_contract::AnnotationRemoveInput {
                project_id: "proj-1".to_owned(),
                ids: row.annotation.map(|a| a.ids),
                scope: None,
            },
        ));
        assert_eq!(method, "annotations.remove");
        assert_eq!(payload, json!({ "projectId": "proj-1", "ids": ["ann-4"] }));

        let (method, payload) = rpc(&QueueRequest::UpdateAnnotation(
            conn_contract::AnnotationUpdateInput {
                project_id: "proj-1".to_owned(),
                id: "ann-4".to_owned(),
                comment: "New".to_owned(),
            },
        ));
        assert_eq!(method, "annotations.update");
        assert_eq!(payload["comment"], json!("New"));

        let (method, payload) = rpc(&conn_state::enqueue_annotations(
            "proj-1",
            "t1",
            vec!["ann-4".to_owned()],
        ));
        assert_eq!(method, "annotations.enqueue");
        assert_eq!(payload["annotationIds"], json!(["ann-4"]));
    }

    #[test]
    fn edit_attachments_keep_unchanged_files_out_of_the_command() {
        assert_eq!(
            edit_attachments(Some(vec![file("a")]), None, Vec::new()).expect("no change"),
            None
        );
        // Nothing to change means no lookup is needed, even after the run left the queue.
        assert_eq!(
            edit_attachments(None, None, Vec::new()).expect("no change"),
            None
        );
    }

    #[test]
    fn edit_attachments_drop_removed_files_and_append_uploads() {
        let existing = Some(vec![file("a"), file("b"), file("c")]);
        let kept = edit_attachments(
            existing.clone(),
            Some(vec!["c".to_owned(), "a".to_owned()]),
            vec![file("new")],
        )
        .expect("edit attachments")
        .expect("a list is sent");
        assert_eq!(ids(&kept), ["a", "c", "new"]);

        let all_removed = edit_attachments(existing.clone(), Some(Vec::new()), Vec::new())
            .expect("edit attachments")
            .expect("an empty list removes every file");
        assert!(all_removed.is_empty());

        let added = edit_attachments(existing, None, vec![file("new")])
            .expect("edit attachments")
            .expect("a list is sent");
        assert_eq!(ids(&added), ["a", "b", "c", "new"]);
    }

    #[test]
    fn edit_attachments_refuse_a_run_that_left_the_queue() {
        let err = edit_attachments(None, Some(vec!["a".to_owned()]), Vec::new())
            .expect_err("no queued message to edit");
        assert!(matches!(err, FfiError::InvalidInput { .. }), "{err:?}");
    }
}
