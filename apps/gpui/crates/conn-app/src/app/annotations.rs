//! Annotations: the project's annotation list, and the pins made in the Browser, Device and Files
//! panels.
//!
//! A pin goes to `annotations.create` in the project of the thread that owns the panel tab it was
//! made in. It queues nowhere: a thread claims it (`annotations.claim`), and the record names that
//! thread in `claimedByThreadId`. The popover's Claim claims it for the thread that owns the
//! panel; Release and Complete act on any claim, so they also free a stuck one.

use conn_client::Connection;
use conn_state::{BrowserTabId, ClaimChange, PanelOwner, QueueRequest};
use gpui_kit::Context;

use super::ConnApp;
use crate::panels::annotations::{AnnotationAction, CreateReply};

/// The project queue the app follows: the open thread's project on the environment that owns
/// it (`None` is the primary server), and the connection it subscribed on.
pub(super) struct AnnotationSubscription {
    environment: Option<String>,
    project_id: String,
    connection: Option<Connection>,
}

impl AnnotationSubscription {
    /// Whether this follows `project_id` of `environment` over `connection`.
    fn is(
        &self,
        environment: Option<&str>,
        project_id: &str,
        connection: Option<&Connection>,
    ) -> bool {
        self.environment.as_deref() == environment
            && self.project_id == project_id
            && match (&self.connection, connection) {
                (Some(a), Some(b)) => a.same_connection(b),
                (None, None) => true,
                _ => false,
            }
    }
}

/// Where an annotation action from a panel goes: the connection and project of the thread (or
/// draft) that owns the panel, and that thread.
struct PinTarget {
    connection: Connection,
    project_id: String,
    /// The thread a Claim claims for. `None` for a new-thread draft: it has no thread yet.
    thread: Option<String>,
}

/// What the app says when a pin cannot be saved because no server is reachable.
const NOT_CONNECTED: &str = "Could not save the annotation: not connected.";

/// What the chat says before the server's reason when `change` fails.
fn claim_failed(change: ClaimChange) -> &'static str {
    match change {
        ClaimChange::Claim => "Could not claim the annotation",
        ClaimChange::Release => "Could not release the annotation",
        ClaimChange::Complete => "Could not complete the annotation",
    }
}

impl ConnApp {
    /// Synchronizes `annotations.subscribe` for the active project on the environment that owns
    /// the open thread, and pushes the list into the Browser and Device panels.
    pub(super) fn sync_annotations_state(
        &mut self,
        project_id: Option<&str>,
        cx: &mut Context<'_, Self>,
    ) {
        let environment = self.context_environment();
        let connection = match environment.as_deref() {
            Some(environment) => self.linked_connection(environment),
            None => self.connection.clone(),
        };
        let current = match (&self.annotation_subscription, project_id) {
            (Some(subscription), Some(project_id)) => {
                subscription.is(environment.as_deref(), project_id, connection.as_ref())
            }
            (None, None) => true,
            _ => false,
        };
        if !current {
            if let Some(old) = self.annotation_subscription.take()
                && let Some(conn) = &old.connection
            {
                conn.unsubscribe_annotations(&old.project_id);
            }
            // Another environment's or project's annotations are never shown for this one.
            self.annotations.clear();
            if let Some(project_id) = project_id {
                if let Some(conn) = &connection {
                    conn.subscribe_annotations(project_id);
                }
                self.annotation_subscription = Some(AnnotationSubscription {
                    environment,
                    project_id: project_id.to_owned(),
                    connection,
                });
            }
        }

        let project_ready = self
            .annotation_subscription
            .as_ref()
            .is_some_and(|subscription| subscription.connection.is_some());
        let claimers = conn_state::claimer_titles(&self.annotations, |thread_id| {
            self.shell
                .find_thread(thread_id)
                .map(|thread| thread.title.clone())
        });

        self.right_panel.update(cx, |panel, cx| {
            panel.set_annotations(self.annotations.clone(), claimers, project_ready, cx);
        });
    }

    /// Whether thread `id` holds a claim on an annotation the panels show, so its title is
    /// drawn as that annotation's claimer.
    pub(super) fn holds_shown_claim(&self, id: &str) -> bool {
        self.annotations.iter().any(|record| {
            record.status == conn_contract::AnnotationStatus::InProgress
                && record.claimed_by_thread_id.as_deref() == Some(id)
        })
    }

    /// Takes a list snapshot from `environment` (`None` is the primary server). Only the
    /// followed project on that same environment counts: two environments can share a project id.
    pub(super) fn apply_annotation_snapshot(
        &mut self,
        environment: Option<&str>,
        project_id: &str,
        annotations: Vec<conn_state::AnnotationRecord>,
    ) {
        if self
            .annotation_subscription
            .as_ref()
            .is_some_and(|subscription| {
                subscription.environment.as_deref() == environment
                    && subscription.project_id == project_id
            })
        {
            self.annotations = annotations;
        }
    }

    /// Forgets the followed list, as a new primary connection starts.
    pub(super) fn reset_annotations(&mut self) {
        self.annotation_subscription = None;
        self.annotations.clear();
    }

    /// The thread (or draft) that owns the panel an annotation action came from: the one holding
    /// browser tab `browser`, else the panel on screen (the Device panel, or Files).
    pub(super) fn annotation_owner(&self, browser: Option<BrowserTabId>) -> Option<PanelOwner> {
        match browser {
            Some(id) => self
                .thread_panels
                .owner_of_browser(id, &self.right_panel_tabs),
            None => self.thread_panels.owner().cloned(),
        }
    }

    /// Where an annotation action from `owner`'s panel goes. Only `owner`'s own environment
    /// counts: a thread with the same id elsewhere never gets it.
    fn pin_target(&self, owner: &PanelOwner) -> Result<PinTarget, String> {
        if let Some(draft) = self.draft_session(&owner.thread) {
            if self.panel_owner_of_draft(&draft.draft_id, &draft.project_id) != *owner {
                return Err(NOT_CONNECTED.to_owned());
            }
            let connection = self
                .connection_for_project(&draft.project_id)
                .ok_or_else(|| NOT_CONNECTED.to_owned())?;
            return Ok(PinTarget {
                connection,
                project_id: draft.project_id.clone(),
                thread: None,
            });
        }
        if self.panel_owner_of_thread(&owner.thread) != *owner {
            return Err(NOT_CONNECTED.to_owned());
        }
        let project_id = self
            .shell
            .find_thread(&owner.thread)
            .map(|thread| thread.project_id.clone())
            // A linked thread opened before its environment's list arrived: the followed
            // project is the open thread's.
            .or_else(|| {
                (self.layout.selected_thread_id.as_deref() == Some(owner.thread.as_str()))
                    .then(|| {
                        self.annotation_subscription
                            .as_ref()
                            .map(|subscription| subscription.project_id.clone())
                    })
                    .flatten()
            })
            .ok_or_else(|| "Could not save the annotation: its thread is gone.".to_owned())?;
        let connection = self
            .connection_for_thread(&owner.thread)
            .ok_or_else(|| NOT_CONNECTED.to_owned())?;
        Ok(PinTarget {
            connection,
            project_id,
            thread: Some(owner.thread.clone()),
        })
    }

    /// Shows `error` in the chat when `owner`'s thread or draft is still on screen; the panel
    /// shows it next to the pin either way.
    fn show_annotation_error(
        &mut self,
        owner: Option<&PanelOwner>,
        error: String,
        cx: &mut Context<'_, Self>,
    ) {
        if owner.is_some_and(|owner| self.thread_panels.owner() != Some(owner)) {
            return;
        }
        self.chat
            .update(cx, |chat, cx| chat.set_error(Some(error), cx));
    }

    pub(super) fn handle_annotation_action(
        &mut self,
        action: AnnotationAction,
        owner: Option<PanelOwner>,
        cx: &mut Context<'_, Self>,
    ) {
        match action {
            AnnotationAction::Create { capture, reply } => {
                self.create_annotation(capture, owner, reply, cx);
            }
            AnnotationAction::Remove { ids } => {
                if ids.is_empty() {
                    return;
                }
                let Some(target) = owner.as_ref().and_then(|o| self.pin_target(o).ok()) else {
                    return;
                };
                let request =
                    QueueRequest::RemoveAnnotations(conn_contract::AnnotationRemoveInput {
                        project_id: target.project_id,
                        ids: Some(ids),
                        scope: None,
                    });
                self.send_annotation_request(target.connection, request, None, cx);
            }
            AnnotationAction::ChangeClaim { id, change } => {
                self.change_annotation_claim(&id, change, owner, cx);
            }
        }
    }

    /// Claims annotation `id` for the thread that owns the panel, or releases or completes it.
    fn change_annotation_claim(
        &mut self,
        id: &str,
        change: ClaimChange,
        owner: Option<PanelOwner>,
        cx: &mut Context<'_, Self>,
    ) {
        let failed = claim_failed(change);
        let target = owner
            .as_ref()
            .ok_or_else(|| format!("{failed}: not connected."))
            .and_then(|owner| {
                self.pin_target(owner)
                    .map_err(|_| format!("{failed}: not connected."))
            });
        let target = match target {
            Ok(target) => target,
            Err(error) => {
                self.show_annotation_error(owner.as_ref(), error, cx);
                return;
            }
        };
        let Some(request) = conn_state::claim_change_request(
            &target.project_id,
            id,
            change,
            target.thread.as_deref(),
        ) else {
            // Only Claim needs a thread, and a new-thread draft has none until it sends.
            self.show_annotation_error(
                owner.as_ref(),
                format!("{failed}: send this thread's first message, then claim it."),
                cx,
            );
            return;
        };
        self.send_annotation_request(target.connection, request, Some(failed), cx);
    }

    /// Saves a pin made in `owner`'s panel in that thread's project.
    fn create_annotation(
        &mut self,
        capture: conn_contract::AnnotationCapture,
        owner: Option<PanelOwner>,
        reply: Option<CreateReply>,
        cx: &mut Context<'_, Self>,
    ) {
        let target = owner
            .as_ref()
            .ok_or_else(|| NOT_CONNECTED.to_owned())
            .and_then(|owner| self.pin_target(owner));
        let target = match target {
            Ok(target) => target,
            Err(error) => {
                if let Some(reply) = &reply {
                    reply.send(Err(error.clone()), cx);
                }
                self.show_annotation_error(owner.as_ref(), error, cx);
                return;
            }
        };
        let request = conn_state::create_annotation(&target.project_id, capture);
        let Some((method, payload)) = request.rpc() else {
            return;
        };
        let connection = target.connection;
        cx.spawn(async move |this, cx| {
            let result = crate::live::RT
                .spawn(async move { connection.call_json(method, payload).await })
                .await;
            let _ = this.update(cx, |app, cx| {
                let outcome = match result {
                    Ok(Ok(value)) => {
                        conn_contract::from_json::<conn_contract::AnnotationCreateResult>(value)
                            .map(|created| created.annotation)
                            .map_err(|err| format!("Could not save the annotation: {err}"))
                    }
                    Ok(Err(err)) => {
                        eprintln!("annotations.create failed: {err}");
                        Err(format!(
                            "Could not save the annotation: {}",
                            crate::commands::format_client_error(&err)
                        ))
                    }
                    Err(err) => Err(format!("Could not save the annotation: {err}")),
                };
                if let Err(error) = &outcome {
                    app.show_annotation_error(owner.as_ref(), error.clone(), cx);
                }
                if let Some(reply) = &reply {
                    reply.send(outcome, cx);
                }
            });
        })
        .detach();
    }

    /// Sends an annotation request (`annotations.remove`, `.update`, `.claim`, `.release`,
    /// `.complete`) and shows a refusal in the chat. `failed` is what the chat says before the
    /// server's reason.
    pub(super) fn send_annotation_request(
        &mut self,
        connection: Connection,
        request: QueueRequest,
        failed: Option<&'static str>,
        cx: &mut Context<'_, Self>,
    ) {
        let Some((method, payload)) = request.rpc() else {
            return;
        };
        let generation = self.connection_gen;
        cx.spawn(async move |this, cx| {
            let result = crate::live::RT
                .spawn(async move { connection.call_json(method, payload).await })
                .await;
            let failed = failed.unwrap_or("Could not change the annotation");
            let error = match result {
                Ok(Ok(_)) => return,
                Ok(Err(err)) => {
                    eprintln!("{method} failed: {err}");
                    format!("{failed}: {}", crate::commands::format_client_error(&err))
                }
                Err(err) => format!("{failed}: {err}"),
            };
            let _ = this.update(cx, |app, cx| {
                if app.connection_gen != generation {
                    return;
                }
                app.chat
                    .update(cx, |chat, cx| chat.set_error(Some(error), cx));
            });
        })
        .detach();
    }
}
