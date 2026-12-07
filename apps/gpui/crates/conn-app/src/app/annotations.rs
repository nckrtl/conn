//! Annotations: the project's annotation state and the actions on it.

use conn_client::Connection;
use gpui_kit::Context;

use super::ConnApp;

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

/// An annotation prompt on its way to a thread: the ids it sends and the ids the thread had
/// before, put back when the server never takes it so the annotations can be sent again.
pub(super) struct AnnotationSend {
    prompt: String,
    previous: Option<Vec<String>>,
}

impl ConnApp {
    /// Synchronizes `annotations.subscribe` for the active project on the environment that owns
    /// the open thread, pushes the queue into the Browser and Device panels and the chat's strip,
    /// and runs Watch auto-dispatch when the active thread is idle.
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
            // Another environment's or project's queue is never shown for this one.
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

        let thread_id = self.layout.selected_thread_id.clone();
        let watching = thread_id
            .as_deref()
            .is_some_and(|id| self.annotation_watching_threads.contains(id));
        let project_ready = self
            .annotation_subscription
            .as_ref()
            .is_some_and(|subscription| subscription.connection.is_some());

        self.right_panel.update(cx, |panel, cx| {
            panel.set_annotations(self.annotations.clone(), watching, project_ready, cx);
        });

        self.maybe_auto_send_annotations(cx);
        self.push_annotation_banner(cx);
    }

    /// Takes a queue snapshot from `environment` (`None` is the primary server). Only the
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

    /// Forgets the followed queue, as a new primary connection starts.
    pub(super) fn reset_annotations(&mut self) {
        self.annotation_subscription = None;
        self.annotations.clear();
        self.annotation_last_sent.clear();
        self.annotation_sends.clear();
    }

    /// Hands the open thread's annotation strip to the chat: hidden without a thread or project,
    /// so switching threads never leaves the previous thread's strip behind.
    fn push_annotation_banner(&mut self, cx: &mut Context<'_, Self>) {
        let banner = self
            .layout
            .selected_thread_id
            .as_deref()
            .filter(|_| self.annotation_subscription.is_some() && self.draft.is_none())
            .and_then(|thread_id| {
                let watching = self.annotation_watching_threads.contains(thread_id);
                let last_sent = self
                    .annotation_last_sent
                    .get(thread_id)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                crate::chat::annotation_banner(watching, None, &self.annotations, last_sent)
            });
        self.chat
            .update(cx, |chat, cx| chat.set_annotation_banner(banner, cx));
    }

    /// `Stop` on the chat's annotation strip: turns Watch off for the open thread.
    pub(super) fn stop_watching_annotations(&mut self, cx: &mut Context<'_, Self>) {
        let watching = self
            .layout
            .selected_thread_id
            .as_deref()
            .is_some_and(|id| self.annotation_watching_threads.contains(id));
        if watching {
            self.handle_annotation_action(
                crate::panels::annotations::AnnotationAction::ToggleWatch,
                cx,
            );
        }
    }

    pub(super) fn maybe_auto_send_annotations(&mut self, cx: &mut Context<'_, Self>) {
        let Some(thread_id) = self.layout.selected_thread_id.clone() else {
            return;
        };
        let watching = self.annotation_watching_threads.contains(&thread_id);
        let thread_idle = !self
            .thread(&thread_id)
            .is_some_and(|timeline| timeline.working);
        let last_sent = self
            .annotation_last_sent
            .get(&thread_id)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let to_send =
            crate::chat::waiting_ids_to_send(watching, thread_idle, &self.annotations, last_sent);
        if to_send.is_empty() {
            return;
        }
        // Watch sends once per set of ids: a refused send is not retried on every sync.
        self.dispatch_annotations(thread_id, to_send, false, cx);
    }

    /// Sends the orchestrator prompt for the waiting annotations `ids` to `thread_id` and marks
    /// them sent, unless one is still on its way to that thread. Without a connection nothing is marked, so they stay waiting. With `retry`, a
    /// send the server refuses or never answers marks them unsent again.
    fn dispatch_annotations(
        &mut self,
        thread_id: String,
        ids: Vec<String>,
        retry: bool,
        cx: &mut Context<'_, Self>,
    ) {
        // One annotation prompt at a time per thread: a second Send (the Browser popover still
        // offers it) while the first waits for the server would overwrite what a refusal puts
        // back, and both prompts carry the same annotations.
        if self.annotation_sends.contains_key(&thread_id) {
            return;
        }
        let Some(connection) = self.context_connection() else {
            if retry {
                self.chat.update(cx, |chat, cx| {
                    chat.set_error(
                        Some("Could not send annotations: not connected.".to_owned()),
                        cx,
                    );
                });
            }
            return;
        };
        let prompt = crate::chat::build_annotation_prompt(&self.annotations);
        let previous = self.annotation_last_sent.insert(thread_id.clone(), ids);
        if retry {
            self.annotation_sends.insert(
                thread_id.clone(),
                AnnotationSend {
                    prompt: prompt.clone(),
                    previous,
                },
            );
        }
        self.dispatch_message(
            connection,
            thread_id,
            prompt,
            Vec::new(),
            crate::chat::SendDispatch::Auto,
            None,
            cx,
        );
    }

    /// The send of `text` to `thread_id` ended. When it was an annotation prompt that did not
    /// reach the thread, its annotations wait to be sent again. Returns whether it was one: the
    /// prompt was never typed, so a failure must not put it in the thread's composer draft.
    pub(super) fn settle_annotation_send(
        &mut self,
        thread_id: &str,
        text: &str,
        sent: bool,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        if self
            .annotation_sends
            .get(thread_id)
            .is_none_or(|send| send.prompt != text)
        {
            return false;
        }
        let Some(send) = self.annotation_sends.remove(thread_id) else {
            return false;
        };
        if sent {
            return true;
        }
        match send.previous {
            Some(previous) => self
                .annotation_last_sent
                .insert(thread_id.to_owned(), previous),
            None => self.annotation_last_sent.remove(thread_id),
        };
        self.push_annotation_banner(cx);
        true
    }

    /// The connection and project of the followed queue, for `annotations.create` / `.remove`.
    fn annotation_target(&self) -> Option<(Connection, String)> {
        let subscription = self.annotation_subscription.as_ref()?;
        Some((
            subscription.connection.clone()?,
            subscription.project_id.clone(),
        ))
    }

    pub(super) fn handle_annotation_action(
        &mut self,
        action: crate::panels::annotations::AnnotationAction,
        cx: &mut Context<'_, Self>,
    ) {
        use crate::panels::annotations::AnnotationAction;

        match action {
            AnnotationAction::Create(annotation) => {
                let Some((conn, project_id)) = self.annotation_target() else {
                    return;
                };
                let input = conn_contract::AnnotationCreateInput {
                    project_id,
                    annotation,
                    thread_id: None,
                };
                cx.spawn(async move |_, _| {
                    let _ = crate::live::RT
                        .spawn(async move {
                            let res = conn
                                .call::<conn_contract::AnnotationCreateInput, conn_contract::AnnotationCreateResult>(
                                    "annotations.create",
                                    &input,
                                )
                                .await;
                            if let Err(err) = res {
                                eprintln!("annotations.create failed: {err}");
                            }
                        })
                        .await;
                })
                .detach();
            }
            AnnotationAction::Remove { ids } => {
                if ids.is_empty() {
                    return;
                }
                let Some((conn, project_id)) = self.annotation_target() else {
                    return;
                };
                let input = conn_contract::AnnotationRemoveInput {
                    project_id,
                    ids: Some(ids),
                    scope: None,
                };
                cx.spawn(async move |_, _| {
                    let _ = crate::live::RT
                        .spawn(async move {
                            let res = conn
                                .call::<conn_contract::AnnotationRemoveInput, conn_contract::AnnotationRemoveResult>(
                                    "annotations.remove",
                                    &input,
                                )
                                .await;
                            if let Err(err) = res {
                                eprintln!("annotations.remove failed: {err}");
                            }
                        })
                        .await;
                })
                .detach();
            }
            AnnotationAction::SendWaiting => {
                let waiting_ids: Vec<String> = self
                    .annotations
                    .iter()
                    .filter(|r| {
                        conn_state::annotation_state(r) == conn_state::AnnotationQueueState::Waiting
                    })
                    .map(|r| r.id.clone())
                    .collect();
                if waiting_ids.is_empty() {
                    return;
                }
                match (self.draft.is_some(), self.layout.selected_thread_id.clone()) {
                    (false, Some(thread_id)) => {
                        self.dispatch_annotations(thread_id, waiting_ids, true, cx);
                        self.push_annotation_banner(cx);
                    }
                    // A new-thread draft launches with the prompt.
                    _ => {
                        let prompt = crate::chat::build_annotation_prompt(&self.annotations);
                        self.send_prompt(prompt, cx);
                    }
                }
            }
            AnnotationAction::ToggleWatch => {
                let Some(thread_id) = self.layout.selected_thread_id.clone() else {
                    return;
                };
                if !self.annotation_watching_threads.remove(&thread_id) {
                    self.annotation_watching_threads.insert(thread_id);
                }
                let project_id = self
                    .annotation_subscription
                    .as_ref()
                    .map(|subscription| subscription.project_id.clone());
                self.sync_annotations_state(project_id.as_deref(), cx);
                cx.notify();
            }
        }
    }
}
