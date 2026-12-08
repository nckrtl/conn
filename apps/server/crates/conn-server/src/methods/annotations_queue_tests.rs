//! Annotations as queued runs, through the method table on a real engine with the fake
//! provider: `annotations.create` with a thread, `annotations.enqueue`, `annotations.update`,
//! `annotations.remove`, claim scoping and thread deletion.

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
            "conn-annotation-queue-{name}-{}",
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
        annotations.set_runs(Arc::new(EngineProjects(engine.clone())));
        let mut table = MethodTable::new();
        register(
            &mut table,
            &Deps {
                features: crate::feature_ports::ServerFeatures {
                    annotations: Some(annotations.clone()),
                    ..Default::default()
                },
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

    /// A thread whose first turn hangs, so annotation runs queue behind it.
    async fn busy_thread(&self, thread: &str) {
        self.thread(thread).await;
        self.dispatch(
            json!({"type": "message.dispatch", "commandId": format!("hang-{thread}"),
            "threadId": thread, "messageId": format!("message:hang-{thread}"),
            "text": "hang", "attachments": [],
            "dispatchMode": {"type": "start_immediately"}, "createdBy": "user",
            "creationSource": "web"}),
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

    /// The call as a session that holds only `scopes`.
    async fn call_as(&self, scopes: &[&str], method: &str, input: Value) -> Result<Value, Failure> {
        let Some(Handler::Unary(handler)) = self.table.get(method) else {
            panic!("{method} is not registered");
        };
        let ctx = CallContext {
            principal: Some(Arc::new(crate::auth::Principal {
                session_id: "session".into(),
                subject: "test".into(),
                scopes: scopes.iter().map(|s| (*s).to_owned()).collect(),
                expires_at_ms: u64::MAX,
            })),
            ..CallContext::default()
        };
        handler(ctx, input).await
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

    async fn run(&self, thread: &str, id: &str) -> Value {
        self.projection(thread).await["runs"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == id)
            .unwrap_or_else(|| panic!("no run {id}"))
            .clone()
    }

    async fn message_text(&self, thread: &str, run_id: &str) -> String {
        let p = self.projection(thread).await;
        let run = self.run(thread, run_id).await;
        p["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == run["userMessageId"])
            .unwrap()["text"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    /// Waits until `run_id` leaves `queued`, `starting` and `running`.
    async fn until_ended(&self, thread: &str, run_id: &str) -> Value {
        for _ in 0..200 {
            let run = self.run(thread, run_id).await;
            if !matches!(
                run["status"].as_str(),
                Some("queued" | "starting" | "running")
            ) {
                return run;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("{run_id} did not end");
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
            from_json::<conn_contract::rpc::annotations::enqueue::Error>(error.clone())
                .unwrap_or_else(|e| panic!("{error} decodes: {e}"));
            error
        }
        other => panic!("expected a typed failure, got {other:?}"),
    }
}

/// A pin made with its thread queues there in the same call; on an idle thread it starts at
/// once, and pins made right after merge into the next prompt.
#[tokio::test(flavor = "current_thread")]
async fn create_with_a_thread_queues_the_pin_and_starts_an_idle_thread() {
    // The first run answers only once both later pins are queued behind it.
    let answers = Arc::new(tokio::sync::Semaphore::new(0));
    let provider =
        conn_engine::fake::FakeProvider::new("claudeAgent").with_answer_gate(answers.clone());
    let f = Fixture::with_provider("create", provider).await;
    f.thread("t1").await;
    let created = f
        .call(
            "annotations.create",
            json!({"projectId": f.project, "threadId": "t1",
                   "annotation": {"id": "a1", "comment": "Tighten padding"}}),
        )
        .await
        .unwrap();
    let created: conn_contract::AnnotationCreateResult = from_json(created).unwrap();
    assert_eq!(created.annotation.queued_thread_id.as_deref(), Some("t1"));
    let started = f.run("t1", "run:t1:1").await;
    assert_eq!(started["kind"], "annotation");
    assert_ne!(
        started["status"], "queued",
        "an idle thread starts it at once"
    );
    from_json::<conn_contract::OrchestrationV2Run>(started).unwrap();

    // Two more pins while it runs: they queue, then go out together.
    for (id, comment) in [("a2", "Bigger title"), ("a3", "Fix the icon")] {
        f.call(
            "annotations.create",
            json!({"projectId": f.project, "threadId": "t1",
                   "annotation": {"id": id, "comment": comment}}),
        )
        .await
        .unwrap();
    }
    answers.add_permits(1);
    f.until_ended("t1", "run:t1:1").await;
    let merged = f.until_ended("t1", "run:t1:2").await;
    assert_eq!(merged["status"], "completed");
    assert_eq!(merged["annotationIds"], json!(["a2", "a3"]));
    assert_eq!(f.run("t1", "run:t1:3").await["status"], "cancelled");
    let text = f.message_text("t1", "run:t1:2").await;
    assert!(
        text.starts_with("2 annotations are waiting (#2, #3).")
            && text.contains("- #2 (id a2): Bigger title")
            && text.contains("Claim by id only"),
        "{text}"
    );
    f.close().await;
}

/// A pin with a thread starts agent work, so it needs `orchestration:operate`, as
/// `annotations.enqueue` does. A narrower grant is refused before anything is written; it can
/// still create a pin without a thread.
#[tokio::test(flavor = "current_thread")]
async fn create_with_a_thread_needs_orchestration_operate() {
    let f = Fixture::new("create-scope").await;
    f.thread("t1").await;
    let narrow = ["orchestration:read", "preview:operate"];
    let refused = f
        .call_as(
            &narrow,
            "annotations.create",
            json!({"projectId": f.project, "threadId": "t1",
                   "annotation": {"id": "a1", "comment": "Tighten padding"}}),
        )
        .await;
    let error = failure(refused);
    assert_eq!(error["_tag"], "EnvironmentAuthorizationError");
    assert_eq!(error["requiredPermission"], "orchestration:operate");
    assert!(
        f.projection("t1").await["runs"]
            .as_array()
            .unwrap()
            .is_empty(),
        "no run starts"
    );
    let listed = f.annotations.list(&f.project).await.unwrap();
    assert!(
        listed["annotations"].as_array().unwrap().is_empty(),
        "nothing is created"
    );

    // Without a thread, the narrow grant creates the pin and queues nothing.
    let created = f
        .call_as(
            &narrow,
            "annotations.create",
            json!({"projectId": f.project,
                   "annotation": {"id": "a1", "comment": "Tighten padding"}}),
        )
        .await
        .unwrap();
    assert!(created["annotation"]["queuedThreadId"].is_null());
    assert!(
        f.projection("t1").await["runs"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    // With `orchestration:operate`, the same call queues and starts it.
    f.call_as(
        &["orchestration:operate", "preview:operate"],
        "annotations.create",
        json!({"projectId": f.project, "threadId": "t1",
               "annotation": {"id": "a2", "comment": "Bigger title"}}),
    )
    .await
    .unwrap();
    assert_eq!(f.run("t1", "run:t1:1").await["kind"], "annotation");
    f.close().await;
}

/// A retried create of a pin that already queued only updates it: it is not queued again while
/// its run is active, nor while it is held as a steer.
#[tokio::test(flavor = "current_thread")]
async fn a_retried_create_does_not_queue_the_pin_again() {
    let f = Fixture::new("create-retry").await;
    f.busy_thread("t1").await;
    let create = json!({"projectId": f.project, "threadId": "t1",
                        "annotation": {"id": "a1", "comment": "Tighten padding"}});
    f.call("annotations.create", create.clone()).await.unwrap();
    assert_eq!(f.run("t1", "run:t1:2").await["status"], "queued");
    // ↑: the queued run is cancelled and its annotation steered into the running turn.
    f.dispatch(
        json!({"type": "queued-message.promote-to-steer", "commandId": "steer-a1",
        "threadId": "t1", "queuedRunId": "run:t1:2", "targetRunId": "run:t1:1"}),
    )
    .await;
    let retried = f.call("annotations.create", create).await.unwrap();
    assert_eq!(retried["annotation"]["queuedThreadId"], "t1");
    let runs = f.projection("t1").await["runs"].as_array().unwrap().clone();
    assert!(
        !runs
            .iter()
            .any(|r| r["status"] == "queued" && r["kind"] == "annotation"),
        "the retry queued the pin again: {runs:?}"
    );
    f.close().await;
}

/// The enqueue call for recovery and for a new thread's draft pins, plus edit and bin.
#[tokio::test(flavor = "current_thread")]
async fn enqueue_update_and_remove_drive_the_queued_runs() {
    let f = Fixture::new("drive").await;
    // Pins made in a draft, before its thread exists, queue once it launches.
    f.create("a1", "Tighten padding").await;
    f.create("a2", "Bin me").await;
    assert!(f.record("a1").await["queuedThreadId"].is_null());
    f.busy_thread("t1").await;

    let queued = f
        .call(
            "annotations.enqueue",
            json!({"projectId": f.project, "threadId": "t1", "annotationIds": ["a1", "a2"]}),
        )
        .await
        .unwrap();
    let decoded: conn_contract::AnnotationEnqueueResult = from_json(queued).unwrap();
    assert_eq!(decoded.run_ids, ["run:t1:2", "run:t1:3"]);
    assert_eq!(f.record("a1").await["queuedThreadId"], "t1");
    let run = f.run("t1", "run:t1:2").await;
    assert_eq!(run["status"], "queued");
    assert_eq!(run["kind"], "annotation");
    assert_eq!(run["annotationProjectId"], f.project.as_str());
    assert_eq!(run["annotationIds"], json!(["a1"]));
    // A repeated enqueue (a retry) queues nothing twice.
    let again = f
        .call(
            "annotations.enqueue",
            json!({"projectId": f.project, "threadId": "t1", "annotationIds": ["a1"]}),
        )
        .await
        .unwrap();
    assert_eq!(again, json!({"runIds": []}));

    // Edit: the queued run's prompt names the new comment.
    let updated = f
        .call(
            "annotations.update",
            json!({"projectId": f.project, "id": "a1", "comment": "Tighten padding to 8px"}),
        )
        .await
        .unwrap();
    let updated: conn_contract::AnnotationCreateResult = from_json(updated).unwrap();
    assert_eq!(updated.annotation.comment, "Tighten padding to 8px");
    assert_eq!(
        f.run("t1", "run:t1:2").await["annotations"][0]["comment"],
        "Tighten padding to 8px"
    );
    let text = f.message_text("t1", "run:t1:2").await;
    assert!(
        text.contains("- #1 (id a1): Tighten padding to 8px"),
        "{text}"
    );

    // Bin: the annotation is removed and its run cancelled.
    let removed = f
        .call(
            "annotations.remove",
            json!({"projectId": f.project, "ids": ["a2"]}),
        )
        .await
        .unwrap();
    assert_eq!(removed, json!({"removedIds": ["a2"]}));
    let binned = f.run("t1", "run:t1:3").await;
    assert_eq!(binned["status"], "cancelled");
    assert!(binned["startedAt"].is_null());

    // An agent's claim and completion reach the queued run's snapshot.
    f.annotations
        .claim(&f.project, Some("a1".into()))
        .await
        .unwrap();
    assert_eq!(
        f.run("t1", "run:t1:2").await["annotations"][0]["status"],
        "in_progress"
    );
    f.annotations
        .complete(&f.project, "a1".into(), None)
        .await
        .unwrap();
    assert_eq!(
        f.run("t1", "run:t1:2").await["annotations"][0]["status"],
        "done"
    );
    f.close().await;
}

/// A claim without an id takes only annotations no other thread queued; by id, any.
#[tokio::test(flavor = "current_thread")]
async fn a_claim_without_an_id_skips_another_threads_annotations() {
    let f = Fixture::new("claim-scope").await;
    f.busy_thread("t1").await;
    f.busy_thread("t2").await;
    f.create("a1", "For t1").await;
    f.create("a2", "For t2").await;
    f.create("a3", "Unqueued, from before").await;
    f.annotations
        .enqueue(&f.project, "t1".into(), vec!["a1".into()])
        .await
        .unwrap();
    f.annotations
        .enqueue(&f.project, "t2".into(), vec!["a2".into()])
        .await
        .unwrap();

    let claim = |caller: &'static str| {
        let annotations = f.annotations.clone();
        let project = f.project.clone();
        async move {
            annotations
                .claim_as(&project, None, Some(caller.into()))
                .await
                .unwrap()
                .map(|a| a["id"].as_str().unwrap().to_owned())
        }
    };
    // t2 skips t1's #1 and takes its own #2, then the unqueued #3.
    assert_eq!(claim("t2").await.as_deref(), Some("a2"));
    assert_eq!(claim("t2").await.as_deref(), Some("a3"));
    assert_eq!(
        claim("t2").await,
        None,
        "t1's annotation is not t2's to take"
    );
    assert_eq!(claim("t1").await.as_deref(), Some("a1"));

    // By id, a thread can still take another thread's annotation (and old unqueued ones).
    f.create("a4", "Queued in t1").await;
    f.annotations
        .enqueue(&f.project, "t1".into(), vec!["a4".into()])
        .await
        .unwrap();
    let by_id = f
        .annotations
        .claim_as(&f.project, Some("a4".into()), Some("t2".into()))
        .await
        .unwrap();
    assert_eq!(by_id.unwrap()["status"], "in_progress");
    f.close().await;
}

/// Deleting a thread cancels its queued annotation runs as it cancels queued messages. The
/// annotations stay, without its `queuedThreadId`, and can queue elsewhere.
#[tokio::test(flavor = "current_thread")]
async fn deleting_a_thread_cancels_its_annotation_runs_and_keeps_the_annotations() {
    let f = Fixture::new("delete").await;
    f.busy_thread("t1").await;
    f.create("a1", "Keep me").await;
    f.annotations
        .enqueue(&f.project, "t1".into(), vec!["a1".into()])
        .await
        .unwrap();
    assert_eq!(f.run("t1", "run:t1:2").await["status"], "queued");
    f.dispatch(json!({"type": "thread.delete", "commandId": "delete-t1", "threadId": "t1"}))
        .await;
    // The host calls this on the thread's close (`Host::thread_closed`, `Deleted`).
    f.annotations.thread_deleted("t1").await.unwrap();
    let kept = f.record("a1").await;
    assert_eq!(kept["status"], "todo");
    assert!(kept["queuedThreadId"].is_null(), "{kept}");
    assert!(
        f.engine.annotation_run_projects().await.unwrap().is_empty(),
        "no queued annotation run is left"
    );

    f.busy_thread("t2").await;
    let runs = f
        .annotations
        .enqueue(&f.project, "t2".into(), vec!["a1".into()])
        .await
        .unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(f.record("a1").await["queuedThreadId"], "t2");
    f.close().await;
}

/// A thread queues only annotations of its own server: an id this server does not hold, a
/// project it does not have, or a thread it does not run is refused, with a contract error.
#[tokio::test(flavor = "current_thread")]
async fn enqueue_accepts_only_this_servers_annotations_and_threads() {
    let f = Fixture::new("isolation").await;
    f.busy_thread("t1").await;
    f.create("a1", "Mine").await;

    let ghost = failure(
        f.call(
            "annotations.enqueue",
            json!({"projectId": f.project, "threadId": "t1", "annotationIds": ["a1", "ghost"]}),
        )
        .await,
    );
    assert_eq!(
        ghost,
        json!({"_tag": "AnnotationRemovedError", "id": "ghost"})
    );
    let elsewhere = failure(
        f.call(
            "annotations.enqueue",
            json!({"projectId": "project:elsewhere", "threadId": "t1", "annotationIds": ["a1"]}),
        )
        .await,
    );
    assert_eq!(elsewhere["_tag"], "AnnotationProjectNotFoundError");
    let no_thread = failure(
        f.call(
            "annotations.enqueue",
            json!({"projectId": f.project, "threadId": "remote-thread", "annotationIds": ["a1"]}),
        )
        .await,
    );
    assert_eq!(no_thread["_tag"], "AnnotationInvalidError");
    let create_elsewhere = failure(
        f.call(
            "annotations.create",
            json!({"projectId": f.project, "threadId": "remote-thread",
                   "annotation": {"id": "a2", "comment": "x"}}),
        )
        .await,
    );
    assert_eq!(create_elsewhere["_tag"], "AnnotationInvalidError");
    // Nothing queued on the way, and the refused pin stays unqueued for a later enqueue.
    assert_eq!(
        f.projection("t1").await["runs"].as_array().unwrap().len(),
        1
    );
    assert!(f.record("a2").await["queuedThreadId"].is_null());

    let missing = failure(
        f.call(
            "annotations.update",
            json!({"projectId": f.project, "id": "ghost", "comment": "x"}),
        )
        .await,
    );
    assert_eq!(
        missing,
        json!({"_tag": "AnnotationRemovedError", "id": "ghost"})
    );
    f.close().await;
}

/// A change made while nothing refreshed the runs (a crash between the two) reaches them at
/// the next start.
#[tokio::test(flavor = "current_thread")]
async fn a_start_refresh_repairs_a_missed_change() {
    let f = Fixture::new("start-refresh").await;
    f.busy_thread("t1").await;
    f.create("a1", "Before").await;
    f.annotations
        .enqueue(&f.project, "t1".into(), vec!["a1".into()])
        .await
        .unwrap();
    // Another handle on the same store, without the queues: its change refreshes nothing.
    let unhooked = Annotations::new(
        f.app.clone(),
        &f.dir,
        Arc::new(SystemClock),
        Arc::new(EngineProjects(f.engine.clone())),
    );
    unhooked
        .update(&f.project, "a1".into(), "After".into())
        .await
        .unwrap();
    assert_eq!(
        f.run("t1", "run:t1:2").await["annotations"][0]["comment"],
        "Before"
    );
    let projects = f.engine.annotation_run_projects().await.unwrap();
    assert_eq!(projects, std::slice::from_ref(&f.project));
    f.annotations.refresh_all_runs(projects).await;
    assert_eq!(
        f.run("t1", "run:t1:2").await["annotations"][0]["comment"],
        "After"
    );
    f.close().await;
}
