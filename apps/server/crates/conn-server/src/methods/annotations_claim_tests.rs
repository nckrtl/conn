//! Annotations are claimed, not queued, through the method table on a real engine with the
//! fake provider: `annotations.create` and `annotations.enqueue` start no run, and
//! `annotations.claim`, `annotations.complete` and `annotations.release` are the user's own
//! actions on any claim.

use std::sync::Arc;

use conn_contract::{AnnotationCapture, from_json};
use conn_engine::{Engine, SqliteEngine};
use serde_json::{Value, json};

use super::register;
use crate::{
    laravel_app::AppHandle,
    methods::Deps,
    services::{
        annotations::{Annotations, EngineProjects},
        clock::SystemClock,
    },
    table::{CallContext, Failure, Handler, MethodTable},
};

struct Fixture {
    dir: std::path::PathBuf,
    app: AppHandle,
    engine: Arc<SqliteEngine>,
    annotations: Annotations,
    table: MethodTable,
    project: String,
}

impl Fixture {
    async fn new(name: &str) -> Self {
        Self::with_provider(name, conn_engine::fake::FakeProvider::new("claudeAgent")).await
    }

    async fn with_provider(name: &str, provider: conn_engine::fake::FakeProvider) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "conn-annotation-claim-{name}-{}",
            conn_support::uuid_v4()
        ));
        let root = dir.join("project");
        std::fs::create_dir_all(&root).unwrap();
        let root = root.to_string_lossy().into_owned();
        let mut config = conn_engine::EngineConfig::new(dir.join("engine.sqlite"));
        config.projects = vec![conn_engine::ProjectConfig {
            title: "Project".into(),
            workspace_root: root.clone(),
        }];
        config.providers = vec![Arc::new(provider)];
        let engine = Arc::new(SqliteEngine::open(config).unwrap());
        let app = AppHandle::boot_with_options(&dir, None, None)
            .await
            .expect("boot app");
        let annotations = Annotations::new(
            app.clone(),
            &dir,
            Arc::new(SystemClock),
            Arc::new(EngineProjects(engine.clone())),
        );
        let mut table = MethodTable::new();
        register(
            &mut table,
            &Deps {
                features: crate::feature_ports::ServerFeatures {
                    annotations: Some(annotations.clone()),
                    ..Default::default()
                },
                engine: Some(engine.clone()),
                ..Deps::default()
            },
        );
        Self {
            dir,
            app,
            engine,
            annotations,
            table,
            project: SqliteEngine::project_id_for(&root),
        }
    }

    async fn dispatch(&self, command: Value) {
        self.engine
            .dispatch(from_json(command).unwrap())
            .await
            .unwrap_or_else(|_| panic!("command refused"));
    }

    async fn thread(&self, thread: &str) {
        self.dispatch(
            json!({"type": "thread.create", "commandId": format!("create-{thread}"),
            "threadId": thread, "projectId": self.project, "title": "Thread",
            "modelSelection": {"instanceId": "claudeAgent", "model": "claude-haiku-4-5"},
            "runtimeMode": "full-access", "interactionMode": "default", "branch": null,
            "worktreePath": null, "createdBy": "user", "creationSource": "web"}),
        )
        .await;
    }

    async fn create(&self, id: &str, comment: &str) {
        let capture: AnnotationCapture = from_json(json!({"id": id, "comment": comment})).unwrap();
        self.annotations
            .create(&self.project, capture)
            .await
            .unwrap();
    }

    async fn call(&self, method: &str, input: Value) -> Result<Value, Failure> {
        let Some(Handler::Unary(handler)) = self.table.get(method) else {
            panic!("{method} is not registered");
        };
        handler(CallContext::default(), input).await
    }

    async fn record(&self, id: &str) -> Value {
        self.annotations.list(&self.project).await.unwrap()["annotations"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["id"] == id)
            .unwrap_or_else(|| panic!("no annotation {id}"))
            .clone()
    }

    async fn projection(&self, thread: &str) -> Value {
        self.engine
            .get_thread_projection(thread.into())
            .await
            .unwrap()
    }

    async fn close(self) {
        drop(self.table);
        self.engine.shutdown().await;
        self.app.shutdown().await;
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The failure, checked against the contract's error union.
fn failure(result: Result<Value, Failure>) -> Value {
    match result {
        Err(Failure::Fail(error)) => {
            from_json::<conn_contract::rpc::annotations::release::Error>(error.clone())
                .unwrap_or_else(|e| panic!("{error} decodes: {e}"));
            error
        }
        other => panic!("expected a typed failure, got {other:?}"),
    }
}

/// A pin made with a thread, as older clients send it, queues nothing there: no run, no
/// message. `annotations.enqueue` is retired and queues nothing either.
#[tokio::test(flavor = "current_thread")]
async fn creating_an_annotation_queues_no_engine_run() {
    let f = Fixture::new("create").await;
    f.thread("t1").await;
    let created = f
        .call(
            "annotations.create",
            json!({"projectId": f.project, "threadId": "t1",
                "annotation": {"id": "a-1", "comment": "Tighten padding"}}),
        )
        .await
        .unwrap();
    assert_eq!(created["annotation"]["status"], "todo");
    assert!(
        created["annotation"].get("queuedThreadId").is_none(),
        "{created}"
    );
    let enqueued = f
        .call(
            "annotations.enqueue",
            json!({"projectId": f.project, "threadId": "t1", "annotationIds": ["a-1"]}),
        )
        .await
        .unwrap();
    assert_eq!(enqueued, json!({"runIds": []}));
    let projection = f.projection("t1").await;
    assert_eq!(projection["runs"], json!([]), "{projection}");
    assert_eq!(projection["messages"], json!([]), "{projection}");
    assert_eq!(f.record("a-1").await["status"], "todo");
    f.close().await;
}

/// The user's claim names its thread; complete and release act on any claim, so a stuck one
/// can be freed whoever holds it.
#[tokio::test(flavor = "current_thread")]
async fn client_claim_complete_and_force_release() {
    let f = Fixture::new("client").await;
    f.thread("worker").await;
    f.thread("other").await;
    for id in ["a", "b"] {
        f.create(id, "Fix it").await;
    }
    let claimed = f
        .call(
            "annotations.claim",
            json!({"projectId": f.project, "id": "a", "threadId": "worker"}),
        )
        .await
        .unwrap();
    assert_eq!(
        (
            claimed["annotation"]["status"].clone(),
            claimed["annotation"]["claimedByThreadId"].clone()
        ),
        (json!("in_progress"), json!("worker"))
    );
    from_json::<conn_contract::rpc::annotations::claim::Success>(claimed).unwrap();

    // A claim held by another thread: the user's release frees it.
    let released = f
        .call(
            "annotations.release",
            json!({"projectId": f.project, "id": "a", "summary": "Stuck"}),
        )
        .await
        .unwrap();
    assert_eq!(released["annotation"]["status"], "todo");
    assert_eq!(released["annotation"]["summary"], "Stuck");
    assert!(
        released["annotation"].get("claimedByThreadId").is_none(),
        "{released}"
    );
    from_json::<conn_contract::rpc::annotations::release::Success>(released).unwrap();

    // And the user's complete finishes any claim.
    f.call(
        "annotations.claim",
        json!({"projectId": f.project, "id": "b", "threadId": "other"}),
    )
    .await
    .unwrap();
    let done = f
        .call(
            "annotations.complete",
            json!({"projectId": f.project, "id": "b", "summary": "Checked"}),
        )
        .await
        .unwrap();
    assert_eq!(done["annotation"]["status"], "done");
    assert!(
        done["annotation"].get("claimedByThreadId").is_none(),
        "{done}"
    );
    from_json::<conn_contract::rpc::annotations::complete::Success>(done).unwrap();

    // A claim of one in progress, and of a missing one, fail with the contract's errors.
    f.call(
        "annotations.claim",
        json!({"projectId": f.project, "id": "a", "threadId": "worker"}),
    )
    .await
    .unwrap();
    let busy = failure(
        f.call(
            "annotations.claim",
            json!({"projectId": f.project, "id": "a", "threadId": "other"}),
        )
        .await,
    );
    assert_eq!(busy["_tag"], "AnnotationInvalidError");
    let missing = failure(
        f.call(
            "annotations.complete",
            json!({"projectId": f.project, "id": "zzz"}),
        )
        .await,
    );
    assert_eq!(
        missing,
        json!({"_tag": "AnnotationRemovedError", "id": "zzz"})
    );
    assert!(matches!(
        f.call(
            "annotations.release",
            json!({"projectId": f.project, "id": "../x"})
        )
        .await,
        Err(Failure::Die(_))
    ));
    f.close().await;
}

/// A desktop claim needs a live thread of the annotation's project as its holder.
#[tokio::test(flavor = "current_thread")]
async fn client_claim_needs_a_live_thread_of_the_project() {
    let f = Fixture::new("holder").await;
    f.thread("t1").await;
    f.create("a", "Fix it").await;
    let missing = failure(
        f.call(
            "annotations.claim",
            json!({"projectId": f.project, "id": "a", "threadId": "nope"}),
        )
        .await,
    );
    assert_eq!(
        missing,
        json!({"_tag": "AnnotationInvalidError",
            "reason": "Thread nope is not a thread of this project."})
    );
    f.dispatch(json!({"type": "thread.delete", "commandId": "delete-t1", "threadId": "t1"}))
        .await;
    let deleted = failure(
        f.call(
            "annotations.claim",
            json!({"projectId": f.project, "id": "a", "threadId": "t1"}),
        )
        .await,
    );
    assert_eq!(deleted["_tag"], "AnnotationInvalidError");
    assert!(
        matches!(
            f.call(
                "annotations.claim",
                json!({"projectId": f.project, "id": "a"})
            )
            .await,
            Err(Failure::Die(_))
        ),
        "threadId is required"
    );
    let record = f.record("a").await;
    assert_eq!(record["status"], "todo", "nothing was claimed");
    f.close().await;
}

/// Deleting the thread that holds a claim returns the annotation to `todo`.
#[tokio::test(flavor = "current_thread")]
async fn a_deleted_thread_releases_its_claims() {
    let f = Fixture::new("deleted").await;
    f.thread("t1").await;
    f.create("a", "Fix it").await;
    f.call(
        "annotations.claim",
        json!({"projectId": f.project, "id": "a", "threadId": "t1"}),
    )
    .await
    .unwrap();
    f.dispatch(json!({"type": "thread.delete", "commandId": "delete-t1", "threadId": "t1"}))
        .await;
    // The server's close hook (`Host`) calls this for each deleted thread.
    f.annotations.thread_deleted("t1").await.unwrap();
    let record = f.record("a").await;
    assert_eq!(record["status"], "todo");
    assert!(record.get("claimedByThreadId").is_none(), "{record}");
    f.close().await;
}
