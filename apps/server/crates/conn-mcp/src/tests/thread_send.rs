//! `conn_thread_send` against a run whose provider turn is not running yet, as T3's
//! `ThreadManagementService.sendToThread` resolves it: steer and restart need a running turn
//! (`latestSteerableRun`), and auto queues its own run behind a starting one.

use super::*;
use crate::view;

async fn projection(f: &Fixture, thread: &str) -> Value {
    f.service
        .config
        .engine
        .get_thread_projection(thread.into())
        .await
        .unwrap()
}

#[tokio::test(flavor = "current_thread")]
async fn a_send_to_a_starting_run_queues_its_own_run() {
    let f = fixture("send-starting");
    let mut c = Client::open(&f.service, client(true)).await;
    // `slowstart`: the provider takes 300 ms to start the turn, so run 1 stays `starting`.
    let launched = c
        .ok(
            "conn_thread_launch",
            json!({
                "projectId": project_id(), "title": "Starting", "message": "slowstart",
                "modelSelection": {"instanceId": "claudeAgent", "model": "claude-haiku-5-5"},
            }),
        )
        .await;
    let thread = launched["threadId"].as_str().unwrap().to_owned();
    let first = launched["runId"].as_str().unwrap().to_owned();
    // No provider turn runs yet: run 1 is still preparing or starting its turn.
    let p = projection(&f, &thread).await;
    assert!(
        view::steerable_run(&p).is_none(),
        "run 1 has a running turn: {}",
        p["runs"]
    );

    for mode in ["steer", "restart"] {
        let (code, message) = c
            .failure(
                "conn_thread_send",
                json!({"threadId": thread, "message": "nudge", "mode": mode}),
            )
            .await;
        assert_eq!(code, "thread_not_sendable", "{mode}: {message}");
    }

    let sent = c
        .ok(
            "conn_thread_send",
            json!({"threadId": thread, "message": "after", "mode": "auto"}),
        )
        .await;
    assert_eq!(sent["delivery"], "queued");
    assert_eq!(sent["status"], "queued");
    let second = sent["runId"].as_str().unwrap().to_owned();
    assert_ne!(second, first);
    let p = projection(&f, &thread).await;
    assert!(
        view::run_by_id(&p, &second).unwrap()["steerWhenReadyRunId"].is_null(),
        "an auto send never becomes a deferred steer"
    );

    // The caller waits on the run it was given, which runs its own turn after run 1.
    let waited = c
        .ok(
            "conn_thread_wait",
            json!({"threadId": thread, "runId": second, "timeoutMs": 10_000}),
        )
        .await;
    assert_eq!(
        (waited["status"].as_str(), waited["timedOut"].as_bool()),
        (Some("completed"), Some(false)),
        "{waited}"
    );
    let p = projection(&f, &thread).await;
    assert_eq!(view::run_by_id(&p, &first).unwrap()["status"], "completed");
    let read = c
        .ok(
            "conn_thread_read",
            json!({"threadId": thread, "view": "activity", "afterPosition": -1, "limit": 100}),
        )
        .await;
    assert!(read.to_string().contains("echo: after"), "{read}");
}

#[tokio::test(flavor = "current_thread")]
async fn a_send_steers_a_running_turn() {
    let f = fixture("send-running");
    let mut c = Client::open(&f.service, client(true)).await;
    // One thread each: the fake provider ends its turn once a steer reaches it.
    for mode in ["steer", "auto"] {
        let launched = c
            .ok(
                "conn_thread_launch",
                json!({
                    "projectId": project_id(), "title": mode, "message": "hang",
                    "modelSelection": {"instanceId": "claudeAgent", "model": "claude-haiku-5-5"},
                }),
            )
            .await;
        let thread = launched["threadId"].as_str().unwrap().to_owned();
        super::until_provider_turn(&f, &thread).await;
        let send = json!({"threadId": thread, "message": "steered", "mode": mode,
            "clientRequestId": format!("steer-{mode}")});
        let sent = c.ok("conn_thread_send", send.clone()).await;
        assert_eq!(
            (sent["delivery"].as_str(), sent["runId"].as_str()),
            (Some("steered"), launched["runId"].as_str()),
            "{mode}: {sent}"
        );
        // A retry after the turn ended replays the first send (T3's `hasReceipt`).
        let ended = c
            .ok(
                "conn_thread_wait",
                json!({"threadId": thread, "runId": sent["runId"], "timeoutMs": 10_000}),
            )
            .await;
        assert_eq!(ended["status"], "completed", "{mode}: {ended}");
        let again = c.ok("conn_thread_send", send).await;
        assert_eq!(
            (again["messageId"].as_str(), again["runId"].as_str()),
            (sent["messageId"].as_str(), sent["runId"].as_str()),
            "{mode}: {again}"
        );
    }
}
