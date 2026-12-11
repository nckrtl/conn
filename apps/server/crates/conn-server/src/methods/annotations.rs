//! `annotations.*`: the store in `services::annotations`, as the T3 server mounts it
//! (`apps/server/src/wsFork.ts`). Owner: the Conn-only areas track.
//!
//! Scopes: `scopes.rs` (subscribe needs `orchestration:read`, the writes `preview:operate`,
//! `enqueue` `orchestration:operate`). A `create` with `threadId` also needs
//! `orchestration:operate`: it queues, and may start, an agent turn. `reportOpenScope`
//! (`preview:operate`) is the desktop saying what each thread has open; agents' annotation
//! tools list and claim only that.

use conn_contract::{
    AnnotationCreateInput, AnnotationEnqueueInput, AnnotationOpenScopeInput,
    AnnotationProjectInput, AnnotationRemoveInput, AnnotationUpdateInput,
};
use serde_json::json;
use tokio::sync::mpsc;

use super::Deps;
use crate::{
    services::annotations::{AnnotationError, Annotations, is_annotation_id},
    table::{CallContext, Failure, MethodTable},
};

fn fail(error: &AnnotationError) -> Failure {
    Failure::Fail(error.to_contract())
}

/// For `enqueue` and `update`, whose union has no not-found or conflict error.
fn fail_rpc(error: &AnnotationError) -> Failure {
    Failure::Fail(error.to_rpc_contract())
}

/// Fails with `EnvironmentAuthorizationError` unless the call's session holds `scope`. A call
/// without a session (tests, fixtures) passes.
fn require_scope(ctx: &CallContext, scope: &str) -> Result<(), Failure> {
    match &ctx.principal {
        Some(principal) if !principal.has_scope(scope) => Err(Failure::Fail(json!({
            "_tag": "EnvironmentAuthorizationError",
            "message": format!("The authenticated token is missing required scope: {scope}."),
            "requiredScope": crate::auth::legacy_parent(scope),
            "requiredPermission": scope,
        }))),
        _ => Ok(()),
    }
}

/// `AnnotationId`'s pattern is part of the schema: an id outside it does not decode.
fn require_ids<'a>(mut ids: impl Iterator<Item = &'a String>) -> Result<(), Failure> {
    match ids.find(|id| !is_annotation_id(id)) {
        Some(id) => Err(Failure::die(format!(
            "Expected a string matching the RegExp ^[a-zA-Z0-9][a-zA-Z0-9_-]{{0,199}}$, got {id:?}"
        ))),
        None => Ok(()),
    }
}

pub(super) fn register(table: &mut MethodTable, deps: &Deps) {
    let Some(store) = deps.features.annotations.clone() else {
        return;
    };

    let annotations = store.clone();
    table.stream(
        "annotations.subscribe",
        move |_, input: AnnotationProjectInput| {
            let annotations = annotations.clone();
            async move {
                let mut lists = annotations
                    .subscribe(&input.project_id)
                    .await
                    .map_err(|e| fail(&e))?;
                let (tx, rx) = mpsc::channel(1);
                tokio::spawn(async move {
                    while let Some(list) = lists.recv().await {
                        if tx.send(list.map_err(|e| fail(&e))).await.is_err() {
                            return;
                        }
                    }
                });
                Ok(rx)
            }
        },
    );

    let annotations = store.clone();
    table.unary(
        "annotations.create",
        move |ctx, input: AnnotationCreateInput| {
            let annotations = annotations.clone();
            // A pin with a thread queues a run there, which can start an agent turn: that
            // takes `orchestration:operate`, as `annotations.enqueue` does, not only the
            // table's `preview:operate`.
            let allowed = if input.thread_id.is_some() {
                require_scope(&ctx, "orchestration:operate")
            } else {
                Ok(())
            };
            async move {
                allowed?;
                require_ids(std::iter::once(&input.annotation.id))?;
                // With a thread, the new pin queues there in the same call.
                let created = match input.thread_id {
                    Some(thread_id) => {
                        annotations
                            .create_in_thread(&input.project_id, input.annotation, thread_id)
                            .await
                    }
                    None => {
                        annotations
                            .create(&input.project_id, input.annotation)
                            .await
                    }
                };
                created
                    .map(|annotation| json!({ "annotation": annotation }))
                    .map_err(|e| fail_rpc(&e))
            }
        },
    );

    let annotations = store.clone();
    table.unary(
        "annotations.update",
        move |_, input: AnnotationUpdateInput| {
            let annotations = annotations.clone();
            async move {
                require_ids(std::iter::once(&input.id))?;
                annotations
                    .update(&input.project_id, input.id, input.comment)
                    .await
                    .map(|annotation| json!({ "annotation": annotation }))
                    .map_err(|e| fail_rpc(&e))
            }
        },
    );

    // An annotation is a queued message: one run per id in the thread's queue on this server.
    let annotations = store.clone();
    table.unary(
        "annotations.enqueue",
        move |_, input: AnnotationEnqueueInput| {
            let annotations = annotations.clone();
            async move {
                require_ids(input.annotation_ids.iter())?;
                annotations
                    .enqueue(&input.project_id, input.thread_id, input.annotation_ids)
                    .await
                    .map(|run_ids| json!({ "runIds": run_ids }))
                    .map_err(|e| fail_rpc(&e))
            }
        },
    );

    // What each thread has open on the desktop. It replaces the last report.
    let annotations = store.clone();
    table.unary(
        "annotations.reportOpenScope",
        move |ctx, input: AnnotationOpenScopeInput| {
            // This desktop's report: it replaces its last one and leaves with its connection.
            annotations.report_open_scope(ctx.connection_id, input.threads);
            async move { Ok::<_, Failure>(json!({})) }
        },
    );
    let annotations = store.clone();
    table.on_disconnect(move |connection| annotations.forget_open_scope(connection));

    let annotations: Annotations = store;
    table.unary(
        "annotations.remove",
        move |_, input: AnnotationRemoveInput| {
            let annotations = annotations.clone();
            async move {
                require_ids(input.ids.iter().flatten())?;
                annotations
                    .remove(&input.project_id, input.ids, input.scope)
                    .await
                    .map(|removed| json!({ "removedIds": removed }))
                    .map_err(|e| fail(&e))
            }
        },
    );
}

#[cfg(test)]
#[path = "annotations_queue_tests.rs"]
mod queue_tests;

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use conn_engine::BoxFuture;
    use serde_json::json;

    use super::register;
    use crate::{
        laravel_app::AppHandle,
        methods::Deps,
        services::{
            annotations::{Annotations, ProjectLookup},
            clock::SystemClock,
        },
        table::{CallContext, Failure, Handler, MethodTable},
    };

    #[derive(Debug)]
    struct OneProject(String);

    impl ProjectLookup for OneProject {
        fn exists(&self, project_id: String) -> BoxFuture<'_, Result<bool, String>> {
            let ok = self.0 == project_id;
            Box::pin(std::future::ready(Ok(ok)))
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn rpc_create_subscribe_and_remove_round_trip_through_app_sqlite() {
        let dir =
            std::env::temp_dir().join(format!("conn-annotations-rpc-{}", conn_support::uuid_v4()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let app = AppHandle::boot_with_options(&dir, None, None)
            .await
            .expect("boot app");
        let store = Annotations::new(
            app.clone(),
            &dir,
            Arc::new(SystemClock),
            Arc::new(OneProject("proj-1".into())),
        );
        let mut table = MethodTable::new();
        register(
            &mut table,
            &Deps {
                features: crate::feature_ports::ServerFeatures {
                    annotations: Some(store),
                    ..Default::default()
                },
                ..Deps::default()
            },
        );
        let Some(Handler::Stream(subscribe)) = table.get("annotations.subscribe") else {
            panic!("missing annotations.subscribe");
        };
        let Some(Handler::Unary(create)) = table.get("annotations.create") else {
            panic!("missing annotations.create");
        };
        let Some(Handler::Unary(remove)) = table.get("annotations.remove") else {
            panic!("missing annotations.remove");
        };

        let mut stream = subscribe(CallContext::default(), json!({"projectId": "proj-1"}))
            .await
            .expect("subscribe");
        assert_eq!(
            stream.recv().await.expect("first").expect("ok"),
            json!({"annotations": []}),
            "initial list is empty"
        );

        let created = create(
            CallContext::default(),
            json!({
                "projectId": "proj-1",
                "annotation": {"id": "a-1", "comment": "Tighten padding"}
            }),
        )
        .await
        .expect("create");
        assert_eq!(created["annotation"]["number"], 1, "first number is 1");
        let live = stream.recv().await.expect("live").expect("ok");
        assert_eq!(
            live["annotations"][0]["id"], "a-1",
            "subscriber receives live create"
        );

        let removed = remove(
            CallContext::default(),
            json!({"projectId": "proj-1", "ids": ["a-1"]}),
        )
        .await
        .expect("remove");
        assert_eq!(
            removed,
            json!({"removedIds": ["a-1"]}),
            "remove returns removedIds"
        );
        let live_after = stream.recv().await.expect("live after remove").expect("ok");
        assert_eq!(
            live_after,
            json!({"annotations": []}),
            "subscriber receives live removal"
        );

        assert!(
            matches!(
                create(
                    CallContext::default(),
                    json!({"projectId": "proj-1", "annotation": {"id": "../bad", "comment": "x"}})
                )
                .await,
                Err(Failure::Die(_))
            ),
            "invalid annotation id fails decoding"
        );

        drop(stream);
        drop(table);
        app.shutdown().await;
        let _ = std::fs::remove_dir_all(dir);
    }

    /// `annotations.reportOpenScope` replaces what each thread has open on that desktop: a thread
    /// the report leaves out has nothing open there. Desktops' reports add up, and one leaves
    /// with its connection. Before any report, no scope applies.
    #[tokio::test(flavor = "current_thread")]
    async fn report_open_scope_replaces_each_threads_scope() {
        let dir = std::env::temp_dir().join(format!(
            "conn-annotations-open-scope-{}",
            conn_support::uuid_v4()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let app = AppHandle::boot_with_options(&dir, None, None)
            .await
            .expect("boot app");
        let store = Annotations::new(
            app.clone(),
            &dir,
            Arc::new(SystemClock),
            Arc::new(OneProject("proj-1".into())),
        );
        let mut table = MethodTable::new();
        register(
            &mut table,
            &Deps {
                features: crate::feature_ports::ServerFeatures {
                    annotations: Some(store.clone()),
                    ..Default::default()
                },
                ..Deps::default()
            },
        );
        let Some(Handler::Unary(report)) = table.get("annotations.reportOpenScope") else {
            panic!("missing annotations.reportOpenScope");
        };
        assert_eq!(store.open_scope("t-a"), None, "no report yet");
        let reply = report(
            CallContext::default(),
            json!({"threads": [
                {"threadId": "t-a", "origins": ["http://localhost:3000"], "files": []},
                {"threadId": "t-b", "origins": [], "files": ["docs/a.mmd"], "device": true},
            ]}),
        )
        .await
        .expect("report");
        assert_eq!(reply, json!({}));
        let a = store.open_scope("t-a").expect("reported");
        assert!(a.covers(Some("http://localhost:3000/x"), false));
        assert!(!a.covers(Some("conn-file:docs/a.mmd"), false));
        let b = store.open_scope("t-b").expect("reported");
        assert!(b.covers(Some("conn-file:docs/a.mmd"), false));
        assert!(b.covers(None, true));
        assert!(store.open_scope("t-c").expect("reported").is_empty());

        // Another desktop's report stands beside this one's, and leaves with its connection.
        let other_desktop = CallContext {
            connection_id: 7,
            ..CallContext::default()
        };
        report(
            other_desktop,
            json!({"threads": [{"threadId": "t-a", "origins": [], "files": ["docs/b.mmd"]}]}),
        )
        .await
        .expect("second desktop");
        let a = store.open_scope("t-a").expect("reported");
        assert!(a.covers(Some("http://localhost:3000/x"), false));
        assert!(a.covers(Some("conn-file:docs/b.mmd"), false));
        table.disconnect(7);
        let a = store.open_scope("t-a").expect("still reported");
        assert!(a.covers(Some("http://localhost:3000/x"), false));
        assert!(!a.covers(Some("conn-file:docs/b.mmd"), false));

        report(CallContext::default(), json!({"threads": []}))
            .await
            .expect("empty report");
        assert!(store.open_scope("t-a").expect("reported").is_empty());

        drop(table);
        app.shutdown().await;
        let _ = std::fs::remove_dir_all(dir);
    }
}
