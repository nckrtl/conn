//! Orbit Omega live invalidations over a single scoped NATS WebSocket.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures::StreamExt as _;
use orbit_nats::events::{EventEnvelope, RecordEventType, RecordId};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use tokio::sync::{broadcast, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep_until, timeout};
use url::Url;

use super::client::{OrbitTasksClient, TasksInvalidation};
use super::gateway::{GatewayRequest, GatewayTransport, platform_tls_config};

const BATCH: Duration = Duration::from_millis(250);
const HANDSHAKE: Duration = Duration::from_secs(15);
const RETRY: Duration = Duration::from_secs(5);
const REFRESH_EARLY: Duration = Duration::from_secs(30);
const GRANT_LIFETIME: Duration = Duration::from_secs(15 * 60);

/// How often the follower reads the whole list again.
pub const ORBIT_TASKS_REFRESH: Duration = Duration::from_secs(30);
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TasksLiveStatus {
    Connecting,
    Live,
    Polling,
}

/// App-wide Orbit Gateway realtime notice delivered over Orbit NATS (`EVENTS`) so Nodes, Instances, and profiles stay fresh in the background without
/// polling.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum OrbitRealtimeEvent {
    /// A Node or Instance was created, updated, woken, stopped, deployed, or removed.
    FleetChanged,
    /// Re-read the bound profile after a notice or a poll without NATS.
    ProfileChanged,
}

/// Classifies non-task Orbit realtime events into app-wide invalidations.
#[must_use]
pub fn orbit_realtime_event(event: &str) -> Option<OrbitRealtimeEvent> {
    match event {
        "node.created"
        | "node.updated"
        | "node.deleted"
        | "instance.created"
        | "instance.updated"
        | "instance.deleted"
        | "conn.environment.updated"
        | "conn.environment.registered"
        | "conn.environment.removed" => Some(OrbitRealtimeEvent::FleetChanged),
        "conn.profile.updated" | "profile.updated" => Some(OrbitRealtimeEvent::ProfileChanged),
        other if other.starts_with("deployment.") => Some(OrbitRealtimeEvent::FleetChanged),
        _ => None,
    }
}

/// A JSON object, also from a string that holds one.
fn realtime_object(value: &Value) -> Option<Map<String, Value>> {
    match value {
        Value::String(text) => realtime_object(&serde_json::from_str(text).ok()?),
        Value::Object(map) => Some(map.clone()),
        _ => None,
    }
}

/// The invalidation a channel event asks for, if any.
pub fn orbit_task_notice(event: &str, data: &Value) -> Option<TasksInvalidation> {
    if event == "tasks.updated" {
        return Some(TasksInvalidation::List);
    }
    let payload = realtime_object(data)?;
    let id = match event {
        "task.created" | "task.updated" | "task.deleted" => payload.get("task_id"),
        "agent_thread.updated" => payload.get("task_group_id"),
        "task_group.updated" | "task_group.created" => payload.get("id"),
        _ => None,
    }?;
    let id = id.as_i64().filter(|id| *id > 0)?;
    Some(TasksInvalidation::Task(id))
}

/// The invalidation a NATS record event asks for, if any, read from the envelope's `data`.
/// A task group's own record ID stands in when its `data` has none.
pub fn nats_task_notice(event: &EventEnvelope) -> Option<TasksInvalidation> {
    let name = event.event_type.as_str();
    orbit_task_notice(name, &event.data).or_else(|| match (event.event_type, &event.id) {
        (
            RecordEventType::TaskGroupCreated | RecordEventType::TaskGroupUpdated,
            RecordId::Integer(id),
        ) => orbit_task_notice(name, &json!({ "id": id })),
        _ => None,
    })
}

/// The app-wide notice a NATS record event asks for, if any.
pub fn nats_realtime_event(event: &EventEnvelope) -> Option<OrbitRealtimeEvent> {
    orbit_realtime_event(event.event_type.as_str())
}

pub fn nats_endpoint(config: &Map<String, Value>) -> Result<Option<Url>, NatsUrlError> {
    let raw = match config.get("url") {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::String(raw)) => raw,
        Some(_) => return Err(NatsUrlError),
    };
    let raw = raw.trim();
    let url = Url::parse(raw).map_err(|_| NatsUrlError)?;
    if url.scheme() != "wss"
        || !explicit_wss_authority(raw)
        || url.host_str().is_none_or(str::is_empty)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(NatsUrlError);
    }
    Ok(Some(url))
}

/// Whether `raw` starts with an explicit `wss://` authority: the prefix (any ASCII case)
/// followed by a host, not `/` or `\`, and no ASCII control character anywhere. URL parsing
/// normalizes `wss:///host`, `wss://\host` and `wss:host` to `wss://host/`, and strips tabs and
/// newlines before it reads the authority, so the parsed URL alone cannot tell them apart.
fn explicit_wss_authority(raw: &str) -> bool {
    !raw.bytes().any(|byte| byte.is_ascii_control())
        && raw
            .get(..6)
            .is_some_and(|scheme| scheme.eq_ignore_ascii_case("wss://"))
        && raw
            .as_bytes()
            .get(6)
            .is_some_and(|next| *next != b'/' && *next != b'\\')
}

/// A realtime URL that is present but not a usable `wss://` URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("Realtime URL is not a wss:// URL")]
pub struct NatsUrlError;

/// A running follower. Dropping it stops the connection and the poll.
#[derive(Debug)]
pub struct TasksFollower {
    status: watch::Receiver<TasksLiveStatus>,
    events: broadcast::Sender<OrbitRealtimeEvent>,
    profile_channel: watch::Sender<Option<String>>,
    profile_id: watch::Sender<Option<i64>>,
    task: JoinHandle<()>,
}

impl TasksFollower {
    /// The current status, and changes to it.
    pub fn status(&self) -> watch::Receiver<TasksLiveStatus> {
        self.status.clone()
    }

    /// Subscribes to app-wide Orbit Gateway notices (`FleetChanged`, `ProfileChanged`) arriving
    /// over Orbit NATS.
    pub fn subscribe_events(&self) -> broadcast::Receiver<OrbitRealtimeEvent> {
        self.events.subscribe()
    }

    /// Retains the legacy channel value for callers that persist it.
    pub fn set_profile_channel(&self, channel: Option<String>) {
        let normalized = channel
            .map(|c| c.trim().to_owned())
            .filter(|c| !c.is_empty());
        if *self.profile_channel.borrow() != normalized {
            self.profile_channel.send_replace(normalized);
        }
    }

    /// Reconnects when the bound profile changes.
    pub fn set_profile_id(&self, id: Option<i64>) {
        self.profile_id.send_if_modified(|previous| {
            if *previous == id {
                return false;
            }
            *previous = id;
            true
        });
    }

    /// Returns the most recently set private Conn profile channel, if any.
    #[must_use]
    pub fn current_profile_channel(&self) -> Option<String> {
        self.profile_channel.borrow().clone()
    }
}

impl Drop for TasksFollower {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Starts one follower for Tasks, Fleet and the caller's bound profile.
pub fn follow_orbit_tasks(
    runtime: &tokio::runtime::Handle,
    client: OrbitTasksClient,
) -> TasksFollower {
    let (sender, status) = watch::channel(TasksLiveStatus::Connecting);
    let (events, _) = broadcast::channel(64);
    let (profile_channel, _) = watch::channel(None);
    let (profile_id, profile_rx) = watch::channel(None);
    let task = runtime.spawn(run(client, sender, events.clone(), profile_rx));
    TasksFollower {
        status,
        events,
        profile_channel,
        profile_id,
        task,
    }
}

#[derive(Deserialize)]
struct Grant {
    token: String,
    expires_at: u64,
    replay: Option<Replay>,
}

#[derive(Deserialize)]
struct Replay {
    stream: String,
    subject: String,
    inbox_prefix: String,
    after: u64,
}

async fn get_config(transport: &dyn GatewayTransport) -> Option<Map<String, Value>> {
    let response = transport
        .send(GatewayRequest::get("/realtime").at_root())
        .await
        .ok()?;
    if response.status != 200 {
        return None;
    }
    let body: Value = serde_json::from_str(&response.body).ok()?;
    body.get("data")?.as_object().cloned()
}

enum GrantError {
    CursorUnavailable,
    Unavailable,
}

async fn get_grant(
    transport: &dyn GatewayTransport,
    profile: Option<i64>,
    after: Option<u64>,
) -> Result<Grant, GrantError> {
    let body = profile.map_or_else(
        || json!({}),
        |profile| json!({"profile": profile, "replay": {"after": after}}),
    );
    let response = transport
        .send(
            GatewayRequest::post("/realtime/auth")
                .at_root()
                .with_body(body.to_string()),
        )
        .await
        .map_err(|_| GrantError::Unavailable)?;
    let value: Value = serde_json::from_str(&response.body).map_err(|_| GrantError::Unavailable)?;
    if response.status != 200 {
        return Err(
            if response.status == 409 && value["error"]["code"] == "realtime.cursor_unavailable" {
                GrantError::CursorUnavailable
            } else {
                GrantError::Unavailable
            },
        );
    }
    serde_json::from_value(value["data"].clone()).map_err(|_| GrantError::Unavailable)
}

#[derive(Default)]
struct Cursor {
    scope: Option<(String, i64)>,
    after: Option<u64>,
}

struct Live {
    client: async_nats::Client,
    subscription: async_nats::Subscriber,
    lost: watch::Receiver<bool>,
    replay: Option<Replay>,
    inbox: Option<String>,
    remaining: u16,
    refresh_at: Instant,
}

async fn open(transport: &dyn GatewayTransport, cursor: &mut Cursor) -> Option<Live> {
    let config = get_config(transport).await?;
    if config.get("auth_endpoint")?.as_str()? != "/api/v1/realtime/auth" {
        return None;
    }
    let url = nats_endpoint(&config).ok()??;
    let fleet = config.get("subjects")?.get("fleet")?.as_str()?;
    let prefix = fleet.strip_suffix(".events.>")?;
    let profile = config["subjects"]["profile"].as_str().and_then(|subject| {
        subject
            .strip_prefix(prefix)?
            .strip_prefix(".profiles.")?
            .strip_suffix(".>")?
            .parse()
            .ok()
    });
    let scope = profile.map(|id| (prefix.to_owned(), id));
    if cursor.scope != scope {
        *cursor = Cursor { scope, after: None };
    }
    let grant = match get_grant(transport, profile, cursor.after).await {
        Ok(grant) => grant,
        Err(GrantError::CursorUnavailable) => {
            cursor.after = None;
            get_grant(transport, profile, None).await.ok()?
        }
        Err(GrantError::Unavailable) => return None,
    };
    if grant.token.is_empty() || grant.replay.is_some() != profile.is_some() {
        return None;
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
    let refresh_at = Instant::now()
        + Duration::from_secs(grant.expires_at)
            .checked_sub(now)?
            .min(GRANT_LIFETIME)
            .checked_sub(REFRESH_EARLY)?;
    let (lost_tx, lost) = watch::channel(false);
    // Give each socket one CONNECT credential. The follower issues a fresh grant after a
    // disconnect, even if async-nats attempts to reconnect the old client first.
    let token = std::sync::Mutex::new(Some(grant.token));
    let mut options = async_nats::ConnectOptions::with_auth_callback(move |_| {
        let auth = token
            .lock()
            .ok()
            .and_then(|mut token| token.take())
            .map(|token| {
                let mut auth = async_nats::Auth::new();
                auth.token = Some(token);
                auth
            })
            .ok_or_else(|| async_nats::AuthError::new("A fresh Orbit realtime grant is required"));
        std::future::ready(auth)
    })
    .tls_client_config(platform_tls_config().ok()?)
    .ignore_discovered_servers()
    .connection_timeout(HANDSHAKE)
    .max_reconnects(1)
    .name("conn")
    .event_callback(move |event| {
        if matches!(
            event,
            async_nats::Event::Disconnected | async_nats::Event::Closed
        ) {
            lost_tx.send_replace(true);
        }
        std::future::ready(())
    });
    if let Some(replay) = &grant.replay {
        options = options.custom_inbox_prefix(&replay.inbox_prefix);
    }
    let client = options.connect(url.as_str()).await.ok()?;
    let (subscription, inbox) = if let Some(replay) = &grant.replay {
        let inbox = client.new_inbox();
        let subscription = client.subscribe(inbox.clone()).await.ok()?;
        cursor.after = Some(replay.after);
        (subscription, Some(inbox))
    } else {
        (client.subscribe(fleet.to_owned()).await.ok()?, None)
    };
    client.flush().await.ok()?;
    Some(Live {
        client,
        subscription,
        lost,
        replay: grant.replay,
        inbox,
        remaining: 0,
        refresh_at,
    })
}

const PULL_BATCH: u16 = 64;

impl Live {
    /// Reads one frame. A pull's count stays on the connection across select cancellations.
    async fn next(&mut self) -> Option<(Option<u64>, Option<RecordNotice>)> {
        loop {
            if self.remaining == 0
                && let (Some(replay), Some(inbox)) = (&self.replay, &self.inbox)
            {
                self.client
                    .publish_with_reply(
                        replay.subject.clone(),
                        inbox.clone(),
                        json!({"batch": PULL_BATCH}).to_string().into(),
                    )
                    .await
                    .ok()?;
                self.remaining = PULL_BATCH;
            }
            let message = self.subscription.next().await?;
            match message.status {
                Some(async_nats::StatusCode::TIMEOUT | async_nats::StatusCode::NOT_FOUND) => {
                    self.remaining = 0;
                    continue;
                }
                Some(_) => return None,
                None => {}
            }
            let Some(replay) = &self.replay else {
                return Some((None, serde_json::from_slice(&message.payload).ok()));
            };
            self.remaining = self.remaining.checked_sub(1)?;
            let message = async_nats::jetstream::Message {
                message,
                context: async_nats::jetstream::new(self.client.clone()),
            };
            let info = message.info().ok()?;
            if info.stream != replay.stream {
                return None;
            }
            return Some((
                Some(info.stream_sequence),
                serde_json::from_slice(&message.payload).ok(),
            ));
        }
    }
}

#[derive(Deserialize)]
struct RecordNotice {
    #[serde(rename = "type")]
    kind: String,
    id: Value,
    data: Value,
}

impl RecordNotice {
    fn apply(self, pending: &mut Pending) {
        let mut task = orbit_task_notice(&self.kind, &self.data);
        if task.is_none()
            && matches!(
                self.kind.as_str(),
                "task.created" | "task.updated" | "task.deleted"
            )
        {
            task = orbit_task_notice(&self.kind, &json!({"task_id": self.id}));
        }
        if let Some(task) = task {
            pending.enqueue(task);
        }
        if let Some(event) = orbit_realtime_event(&self.kind) {
            pending.enqueue_orbit_event(event);
        }
    }
}

#[derive(Default)]
struct Pending {
    batch: Option<TasksInvalidation>,
    fleet_dirty: bool,
    profile_dirty: bool,
    batch_at: Option<Instant>,
}

impl Pending {
    fn enqueue(&mut self, target: TasksInvalidation) {
        self.batch = Some(match self.batch {
            None => target,
            Some(current) if current == target => current,
            Some(_) => TasksInvalidation::List,
        });
        if self.batch_at.is_none() {
            self.batch_at = Some(Instant::now() + BATCH);
        }
    }

    fn enqueue_orbit_event(&mut self, event: OrbitRealtimeEvent) {
        match event {
            OrbitRealtimeEvent::FleetChanged => self.fleet_dirty = true,
            OrbitRealtimeEvent::ProfileChanged => self.profile_dirty = true,
        }
        if self.batch_at.is_none() {
            self.batch_at = Some(Instant::now() + BATCH);
        }
    }

    fn flush(&mut self, client: &OrbitTasksClient, events: &broadcast::Sender<OrbitRealtimeEvent>) {
        self.batch_at = None;
        if let Some(target) = self.batch.take() {
            client.invalidate(target);
        }
        if std::mem::take(&mut self.fleet_dirty) {
            let _ = events.send(OrbitRealtimeEvent::FleetChanged);
        }
        if std::mem::take(&mut self.profile_dirty) {
            let _ = events.send(OrbitRealtimeEvent::ProfileChanged);
        }
    }

    fn refresh_all(&mut self) {
        self.enqueue(TasksInvalidation::List);
        self.enqueue_orbit_event(OrbitRealtimeEvent::FleetChanged);
        self.enqueue_orbit_event(OrbitRealtimeEvent::ProfileChanged);
    }
}

async fn run(
    client: OrbitTasksClient,
    status: watch::Sender<TasksLiveStatus>,
    events: broadcast::Sender<OrbitRealtimeEvent>,
    mut profile: watch::Receiver<Option<i64>>,
) {
    let transport = client.transport();
    let mut cursor = Cursor::default();
    let mut pending = Pending::default();
    let mut poll =
        tokio::time::interval_at(Instant::now() + ORBIT_TASKS_REFRESH, ORBIT_TASKS_REFRESH);
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        let mut live = tokio::select! {
            result = timeout(HANDSHAKE, open(&*transport, &mut cursor)) => result.ok().flatten(),
            Ok(()) = profile.changed() => continue,
        };
        status.send_replace(if live.is_some() {
            TasksLiveStatus::Live
        } else {
            TasksLiveStatus::Polling
        });
        if live.is_some() {
            pending.refresh_all();
        }
        let retry = live
            .as_ref()
            .map_or_else(|| Instant::now() + RETRY, |live| live.refresh_at);
        let mut lost = live.as_ref().map(|live| live.lost.clone());
        let disconnected = loop {
            tokio::select! {
                () = sleep_until(retry) => break false,
                Ok(()) = profile.changed() => break false,
                () = async {
                    if let Some(lost) = &mut lost {
                        let _ = lost.wait_for(|lost| *lost).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => break true,
                frame = async {
                    match &mut live {
                        Some(live) if live.replay.is_some() => {
                            timeout(Duration::from_secs(12), live.next()).await.ok().flatten()
                        }
                        Some(live) => live.next().await,
                        None => std::future::pending().await,
                    }
                } => match frame {
                    Some((sequence, event)) => {
                        if let Some(event) = event {
                            event.apply(&mut pending);
                        }
                        if sequence.is_some() {
                            cursor.after = sequence;
                        }
                    }
                    None => break true,
                },
                () = async {
                    if let Some(deadline) = pending.batch_at {
                        sleep_until(deadline).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => pending.flush(&client, &events),
                _ = poll.tick() => {
                    pending.enqueue(TasksInvalidation::List);
                    if live.is_none() {
                        pending.enqueue_orbit_event(OrbitRealtimeEvent::ProfileChanged);
                    }
                    pending.flush(&client, &events);
                }
            }
        };
        drop(live);
        pending.flush(&client, &events);
        if disconnected {
            status.send_replace(TasksLiveStatus::Polling);
            tokio::select! {
                () = tokio::time::sleep(RETRY) => {}
                _ = profile.changed() => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::gateway::{BoxFuture, GatewayError, GatewayMethod, GatewayResponse};

    struct Gateway(Mutex<Vec<GatewayRequest>>);

    impl GatewayTransport for Gateway {
        fn send(
            &self,
            request: GatewayRequest,
        ) -> BoxFuture<'_, Result<GatewayResponse, GatewayError>> {
            let mut requests = self.0.lock().unwrap();
            assert!(request.root);
            let result = match requests.len() {
                0 => {
                    assert_eq!(request.method, GatewayMethod::Get);
                    assert_eq!(request.path, "/realtime");
                    (
                        200,
                        json!({"data":{
                            "url":"wss://nats.example.test:4223/", "subjects":{"fleet":"omega.events.>","profile":"omega.profiles.7.>"},
                            "auth_endpoint":"/api/v1/realtime/auth",
                        }}),
                    )
                }
                1 | 2 => {
                    assert_eq!(request.method, GatewayMethod::Post);
                    assert_eq!(request.path, "/realtime/auth");
                    let body: Value =
                        serde_json::from_str(request.body.as_deref().unwrap()).unwrap();
                    assert_eq!(body["profile"], 7);
                    if requests.len() == 1 {
                        assert_eq!(body["replay"]["after"], 41);
                        (409, json!({"error":{"code":"realtime.cursor_unavailable"}}))
                    } else {
                        assert!(body["replay"]["after"].is_null());
                        // A grant with no replay payload must be refused for a bound profile.
                        (
                            200,
                            json!({"data":{"token":"signed","expires_at":u64::MAX}}),
                        )
                    }
                }
                _ => panic!("unexpected call"),
            };
            requests.push(request);
            Box::pin(async move {
                Ok(GatewayResponse {
                    status: result.0,
                    body: result.1.to_string(),
                })
            })
        }
    }

    #[tokio::test]
    async fn a_stale_scoped_cursor_is_replaced_through_the_grant_endpoint() {
        let transport = Gateway(Mutex::new(Vec::new()));
        let mut cursor = Cursor {
            scope: Some(("omega".to_owned(), 7)),
            after: Some(41),
        };
        assert!(open(&transport, &mut cursor).await.is_none());
        assert_eq!(transport.0.lock().unwrap().len(), 3);
        assert!(cursor.after.is_none());
    }

    #[test]
    fn decodes_omega_events_and_refuses_insecure_or_secret_urls() {
        let mut pending = Pending::default();
        for event in [
            json!({"type":"task.updated","id":4,"data":{"task_id":4}}),
            json!({"type":"instance.updated","id":5,"data":{}}),
            json!({"type":"conn.profile.updated","id":7,"data":{"profile_id":7,"version":8}}),
        ] {
            serde_json::from_value::<RecordNotice>(event)
                .unwrap()
                .apply(&mut pending);
        }
        assert_eq!(pending.batch, Some(TasksInvalidation::Task(4)));
        assert!(pending.fleet_dirty && pending.profile_dirty);
        for bad in [
            "ws://nats.test",
            "wss://nats.test?token=bad",
            "wss:///nats.test",
            "wss://user@nats.test",
        ] {
            let config = Map::from_iter([("url".to_owned(), json!(bad))]);
            assert_eq!(nats_endpoint(&config), Err(NatsUrlError), "{bad}");
        }
    }
}
