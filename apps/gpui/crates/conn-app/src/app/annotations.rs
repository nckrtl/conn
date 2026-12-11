//! Annotations: the project's annotation list, and the pins made in the Browser and Device panels.
//!
//! An annotation is a queued message. A pin goes to `annotations.create` with the thread that owns
//! the panel tab it was made in, and Conn Server queues it in that thread's queue (starting it at
//! once when the thread is idle). The queue pile draws it as a row. A new-thread draft keeps its
//! pins until the thread launches, then queues them with `annotations.enqueue`.
//!
//! A thread shows only the annotations of what it has open: pages whose origin matches one of its
//! browser tabs, files open in its panel (`conn-file:<path>`), and Device pins while its Device
//! panel is open. The store stays per project. Each environment hears what its threads have open
//! (`annotations.reportOpenScope`), so its agents list and claim only those too.

use std::collections::HashMap;

use conn_client::Connection;
use conn_state::{
    AnnotationThreadOpenScope, BrowserTabId, PanelOwner, PanelSurface, QueueRequest, RightPanelTab,
    RightPanelTabs,
};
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

/// What threads have open, as the app last showed and reported it.
#[derive(Default)]
pub(super) struct AnnotationScopes {
    /// The report each environment (by its panel-owner environment id) took last, and the
    /// connection it went over. Left out, or over another connection: the next sync reports it,
    /// as a new connection may reach a server that never heard it.
    reported: HashMap<String, (Connection, Vec<AnnotationThreadOpenScope>)>,
}

/// Where a new pin goes: the connection and project of the thread (or draft) that owns the panel
/// it was made in.
struct PinTarget {
    connection: Connection,
    project_id: String,
    queue: PinQueue,
}

enum PinQueue {
    /// `annotations.create` queues it in this thread.
    Thread(String),
    /// It waits for this new-thread draft to launch.
    Draft(String),
}

/// What the app says when a pin cannot be saved because no server is reachable.
const NOT_CONNECTED: &str = "Could not save the annotation: not connected.";

/// The message for a create or enqueue the server refused. A session without
/// `orchestration:operate` may make pins but not queue them in a thread.
fn queue_error(err: &conn_client::ClientError) -> String {
    let refused_scope = matches!(err, conn_client::ClientError::Rpc(value)
        if value.to_string().contains("EnvironmentAuthorizationError"));
    if refused_scope {
        "Could not queue the annotation: this connection may not run agents \
         (it lacks orchestration:operate)."
            .to_owned()
    } else {
        format!(
            "Could not save the annotation: {}",
            crate::commands::format_client_error(err)
        )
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

        self.push_shown_annotations(cx);
        self.report_annotation_scopes(cx);
    }

    /// Hands the panels the annotations the shown thread has open.
    fn push_shown_annotations(&mut self, cx: &mut Context<'_, Self>) {
        let project_ready = self
            .annotation_subscription
            .as_ref()
            .is_some_and(|subscription| subscription.connection.is_some());
        let scope = self
            .thread_panels
            .owner()
            .cloned()
            .map(|owner| self.thread_open_scope(&owner, &self.right_panel_tabs, cx));
        let shown = conn_state::annotations_in_scope(&self.annotations, scope.as_ref());
        self.right_panel.update(cx, |panel, cx| {
            panel.set_annotations(shown, project_ready, cx);
        });
    }

    /// A tab opened, closed or navigated: the shown thread's annotations and every environment's
    /// report follow. During a thread switch the panel still shows the old thread's pages until
    /// the chat syncs, which then pushes the new thread's list itself: the old thread's page never
    /// gets the new one's.
    pub(super) fn sync_annotation_scopes(&mut self, cx: &mut Context<'_, Self>) {
        if self.right_panel.read(cx).owner() == self.thread_panels.owner() {
            self.push_shown_annotations(cx);
        }
        self.report_annotation_scopes(cx);
    }

    /// What `owner`'s panel, with tabs `tabs`, has open: its browser tabs' pages, its open files
    /// (named from the thread's folder) and its Device panel.
    fn thread_open_scope(
        &self,
        owner: &PanelOwner,
        tabs: &RightPanelTabs,
        cx: &gpui_kit::App,
    ) -> AnnotationThreadOpenScope {
        let panel = self.right_panel.read(cx);
        let urls: Vec<String> = tabs
            .browser_ids()
            .filter_map(|id| panel.browser_address(id, cx))
            .collect();
        let root = self.thread_folder(&owner.thread);
        conn_state::thread_open_scope(
            &owner.thread,
            urls.iter().map(String::as_str),
            tabs.tabs().iter().filter_map(PanelSurface::file_path),
            root.as_deref(),
            tabs.tabs()
                .contains(&PanelSurface::Kind(RightPanelTab::Device)),
        )
    }

    /// The folder thread (or draft) `thread` works in: its worktree, else its project's folder.
    fn thread_folder(&self, thread: &str) -> Option<String> {
        if let Some(draft) = self.draft_session(thread) {
            return self.draft_workspace_path(draft);
        }
        let shell_thread = self.shell.find_thread(thread)?;
        shell_thread.worktree_path.clone().or_else(|| {
            self.shell
                .project_for_thread(&shell_thread.id, &shell_thread.project_id)
                .map(|project| project.workspace_root.clone())
        })
    }

    /// The connection of the environment whose panel owners carry `environment`: the primary's
    /// once it confirmed who it is, or a linked one's.
    /// Only a connected one: a report sent while offline would wait in the connection's queue,
    /// and an older one could land after a newer one when it reconnects. The latest is sent once
    /// it is connected again ([`Self::annotation_scope_connection_changed`]).
    fn scope_connection(&self, environment: &str) -> Option<Connection> {
        if let Some(connection) = self.linked_connection(environment) {
            let connected = matches!(
                self.linked.statuses.get(environment),
                Some(conn_client::ConnectionStatus::Connected)
            );
            return connected.then_some(connection);
        }
        let connected = matches!(self.status, Some(conn_client::ConnectionStatus::Connected));
        (connected && self.primary_confirmed && environment == self.primary_panel_environment())
            .then(|| self.connection.clone())
            .flatten()
    }

    /// Tells each environment what its threads have open, when that changed since it last
    /// heard. A thread left out has nothing open. Drafts are not on the server yet.
    fn report_annotation_scopes(&mut self, cx: &mut Context<'_, Self>) {
        let mut by_environment: HashMap<String, Vec<AnnotationThreadOpenScope>> = HashMap::new();
        for (owner, tabs) in self.thread_panels.open_panels(&self.right_panel_tabs) {
            if self.draft_session(&owner.thread).is_some() {
                continue;
            }
            let scope = self.thread_open_scope(owner, tabs, cx);
            let threads = by_environment.entry(owner.environment.clone()).or_default();
            if !scope.is_empty() {
                threads.push(scope);
            }
        }
        // Every connected environment hears a report, an empty one when none of its threads has
        // anything open: until it hears one, its agents see the whole project. One whose threads
        // all closed their panels hears that too.
        if self.primary_confirmed && self.connection.is_some() {
            by_environment
                .entry(self.primary_panel_environment())
                .or_default();
        }
        for (environment, _, connected) in self.linked_links() {
            if connected {
                by_environment.entry(environment).or_default();
            }
        }
        for environment in self.annotation_scopes.reported.keys() {
            by_environment.entry(environment.clone()).or_default();
        }
        for (environment, mut threads) in by_environment {
            threads.sort_by(|a, b| a.thread_id.cmp(&b.thread_id));
            let Some(connection) = self.scope_connection(&environment) else {
                continue;
            };
            if self
                .annotation_scopes
                .reported
                .get(&environment)
                .is_some_and(|(sent_on, sent)| {
                    sent_on.same_connection(&connection) && *sent == threads
                })
            {
                continue;
            }
            self.annotation_scopes
                .reported
                .insert(environment, (connection.clone(), threads.clone()));
            let payload =
                conn_contract::to_json(&conn_contract::AnnotationOpenScopeInput { threads });
            crate::live::RT.spawn(async move {
                // An older server without the method keeps listing the whole project.
                if let Err(err) = connection
                    .call_json(conn_state::ANNOTATIONS_REPORT_OPEN_SCOPE, payload)
                    .await
                {
                    eprintln!("annotations.reportOpenScope failed: {err}");
                }
            });
        }
    }

    /// An environment's connection changed state. After a reconnect it may be a restarted
    /// server that forgot the report, so it hears it again once connected.
    pub(super) fn annotation_scope_connection_changed(
        &mut self,
        environment: Option<&str>,
        connected: bool,
        cx: &mut Context<'_, Self>,
    ) {
        let environment =
            environment.map_or_else(|| self.primary_panel_environment(), str::to_owned);
        if connected {
            self.report_annotation_scopes(cx);
        } else {
            self.annotation_scopes.reported.remove(&environment);
        }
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

    /// Forgets the followed list, as a new primary connection starts. Launched drafts' threads
    /// were reached over the old connection, so a late pin cannot queue there any more.
    pub(super) fn reset_annotations(&mut self) {
        self.annotation_subscription = None;
        self.annotations.clear();
        self.launched_draft_threads.clear();
        self.annotation_scopes
            .reported
            .remove(&self.primary_panel_environment());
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

    /// Where a pin made in `owner`'s panel goes. Only `owner`'s own environment counts: a thread
    /// with the same id elsewhere never gets it.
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
                queue: PinQueue::Draft(draft.draft_id.clone()),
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
            queue: PinQueue::Thread(owner.thread.clone()),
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
                if let PinQueue::Draft(draft_id) = &target.queue {
                    for id in &ids {
                        self.draft_annotation_pins.remove(draft_id, id);
                    }
                }
                let request =
                    QueueRequest::RemoveAnnotations(conn_contract::AnnotationRemoveInput {
                        project_id: target.project_id,
                        ids: Some(ids),
                        scope: None,
                    });
                self.send_annotation_request(target.connection, request, None, cx);
            }
        }
    }

    /// Saves a pin made in `owner`'s panel: queued in that thread, or kept for the draft.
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
        let request = match &target.queue {
            PinQueue::Thread(thread_id) => {
                conn_state::create_annotation_in_thread(&target.project_id, capture, thread_id)
            }
            // A draft has no thread yet: the pin waits, unqueued, until it launches.
            PinQueue::Draft(_) => {
                QueueRequest::CreateAnnotation(Box::new(conn_contract::AnnotationCreateInput {
                    project_id: target.project_id.clone(),
                    annotation: capture,
                    thread_id: None,
                }))
            }
        };
        let Some((method, payload)) = request.rpc() else {
            return;
        };
        let connection = target.connection.clone();
        let generation = self.connection_gen;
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
                        Err(queue_error(&err))
                    }
                    Err(err) => Err(format!("Could not save the annotation: {err}")),
                };
                match &outcome {
                    Ok(record) => {
                        if let PinQueue::Draft(draft_id) = &target.queue
                            && app.connection_gen == generation
                        {
                            app.keep_draft_pin(draft_id, &target.project_id, &record.id, cx);
                        }
                    }
                    Err(error) => app.show_annotation_error(owner.as_ref(), error.clone(), cx),
                }
                if let Some(reply) = &reply {
                    reply.send(outcome, cx);
                }
            });
        })
        .detach();
    }

    /// A draft's pin was saved: it waits for the draft's thread, or queues there now when the
    /// draft launched while the pin was on its way.
    fn keep_draft_pin(
        &mut self,
        draft_id: &str,
        project_id: &str,
        annotation_id: &str,
        cx: &mut Context<'_, Self>,
    ) {
        match self.launched_draft_threads.get(draft_id).cloned() {
            Some((thread_id, connection)) => {
                let request = conn_state::enqueue_annotations(
                    project_id,
                    &thread_id,
                    vec![annotation_id.to_owned()],
                );
                self.send_annotation_request(connection, request, None, cx);
            }
            None => self
                .draft_annotation_pins
                .add(draft_id, project_id, annotation_id),
        }
    }

    /// Draft `draft_id` launched as `thread_id` over `connection`: its pins queue there, in the
    /// order they were made.
    pub(super) fn queue_draft_pins(
        &mut self,
        draft_id: &str,
        thread_id: &str,
        connection: Connection,
        cx: &mut Context<'_, Self>,
    ) {
        self.launched_draft_threads.insert(
            draft_id.to_owned(),
            (thread_id.to_owned(), connection.clone()),
        );
        if let Some(request) = self.draft_annotation_pins.launched(draft_id, thread_id) {
            self.send_annotation_request(connection, request, None, cx);
        }
    }

    /// Sends an annotation request from the queue (`annotations.remove`, `.update`, `.enqueue`)
    /// and shows a refusal in the chat. `failed` is what the chat says before the server's reason.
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
            let error = match result {
                Ok(Ok(_)) => return,
                Ok(Err(err)) => {
                    eprintln!("{method} failed: {err}");
                    match (method, failed) {
                        (conn_state::ANNOTATIONS_ENQUEUE, _) => queue_error(&err),
                        (_, Some(failed)) => {
                            format!("{failed}: {}", crate::commands::format_client_error(&err))
                        }
                        (_, None) => {
                            format!(
                                "Could not change the annotation: {}",
                                crate::commands::format_client_error(&err)
                            )
                        }
                    }
                }
                Err(err) => format!("Could not change the annotation: {err}"),
            };
            let _ = this.update(cx, |app, cx| {
                if app.connection_gen != generation && method != conn_state::ANNOTATIONS_ENQUEUE {
                    return;
                }
                app.chat
                    .update(cx, |chat, cx| chat.set_error(Some(error), cx));
            });
        })
        .detach();
    }
}
