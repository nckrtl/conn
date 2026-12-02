//! Live Tasks and profile updates over Orbit NATS (`EVENTS` + `PROFILE_NOTICES` over WSS), plus a
//! 30 s poll.
//!
//! The flow:
//!
//! 1. `GET /api/v1/realtime` (root call, falling back to `GET /api/v1/conn/realtime` for
//!    Collection-only peers) gives `{ nats_url }`.
//! 2. With a `nats_url` (`wss://` only), record events come from this connection's `EVENTS`
//!    consumer (`orbit_nats::client::NatsClient::events`) and profile notices come from
//!    `PROFILE_NOTICES` (`orbit_nats::client::NatsClient::profile_notices`) over NATS on a
//!    WebSocket, with the platform TLS verifier.
//! 3. If discovery fails or does not return a valid `wss://` `nats_url`, the follower stays in
//!    `Polling` and retries discovery on subsequent periodic ticks.
//! 4. Once the NATS consumer opens the follower is `Live`, and task notices become
//!    [`TasksInvalidation`]s, coalesced over 250 ms.
//!
//! Notices only invalidate: the read that follows is authoritative. A full list refresh also runs
//! every 30 s, live or not, because metric-only changes emit no event. While not live, every
//! second tick tries to connect again. Without either NATS feed, each tick also refreshes the profile.

use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use orbit_nats::client::{EventSubscription, NatsClient, ProfileNoticeSubscription};
use orbit_nats::events::{EventEnvelope, ProfileUpdatedNotice, RecordEventType, RecordId};
use orbit_nats::ids::ProfileEventKey;
use serde_json::{Map, Value, json};
use tokio::sync::{broadcast, mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep_until, timeout};
use url::Url;

use super::client::{OrbitTasksClient, TasksInvalidation};
use super::gateway::{GatewayMethod, GatewayRequest, GatewayTransport, platform_tls_config};

/// How often the follower reads the whole list again.
pub const ORBIT_TASKS_REFRESH: Duration = Duration::from_secs(30);
const BATCH: Duration = Duration::from_millis(250);
const HANDSHAKE: Duration = Duration::from_secs(15);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// NATS events buffered between the subscription task and the follower: bounded, so a slow
/// follower slows the pulls instead of growing a queue.
const NATS_BUFFER: usize = 64;
/// The first wait before the profile subscription is tried again after a failure; each failure
/// doubles it, up to [`PROFILE_RETRY_MAX`].
const PROFILE_RETRY_MIN: Duration = Duration::from_secs(2);
const PROFILE_RETRY_MAX: Duration = Duration::from_secs(60);

/// The follower's clock: the poll period and the profile retry backoff. Tests shorten it.
#[derive(Debug, Clone, Copy)]
struct Timing {
    refresh: Duration,
    profile_retry_min: Duration,
    profile_retry_max: Duration,
}

impl Timing {
    const LIVE: Self = Self {
        refresh: ORBIT_TASKS_REFRESH,
        profile_retry_min: PROFILE_RETRY_MIN,
        profile_retry_max: PROFILE_RETRY_MAX,
    };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TasksLiveStatus {
    Connecting,
    Live,
    Polling,
}

/// App-wide Orbit Gateway realtime notice delivered over Orbit NATS (`EVENTS` +
/// `PROFILE_NOTICES`) so Nodes, Instances, and profiles stay fresh in the background without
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
        "agent_thread.updated" => payload.get("task_group_id"),
        "task_group.updated" | "task_group.created" => payload.get("id"),
        _ => None,
    }?;
    // `Number.isSafeInteger(id) && id > 0`.
    let id = id
        .as_i64()
        .filter(|id| *id > 0 && *id <= 9_007_199_254_740_991)?;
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

/// The `nats_url` that `GET /realtime` or `GET /conn/realtime` names. `Ok(None)` when it names
/// none (absent or `null`). Only `nats_url` is read, never the legacy `relay_url`: a Gateway that
/// names only `relay_url` serves only the old `relay.*` subjects, which `orbit-nats` does not
/// speak. Any other value must be a `wss://` URL with a host, no user info, no query and no
/// fragment, or it is refused (`Err`): never a plain socket. `async-nats` logs its server address
/// with the query, so a token there would leak.
pub fn nats_endpoint(config: &Map<String, Value>) -> Result<Option<Url>, NatsUrlError> {
    let raw = match config.get("nats_url") {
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

/// A `nats_url` that is present but not a usable `wss://` URL.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("nats_url is not a wss:// URL")]
pub struct NatsUrlError;

/// Extracts the 32-lowercase-hex [`ProfileEventKey`] from a `private-conn-profile.<key>` channel
/// name. Returns `None` for any other format.
#[must_use]
pub fn parse_profile_event_key(channel: &str) -> Option<ProfileEventKey> {
    let raw = channel.strip_prefix("private-conn-profile.")?;
    raw.parse().ok()
}

/// The record events of one NATS subscription.
pub trait NatsEvents: Send {
    /// The next event; `Ok(None)` or `Err` end the subscription.
    fn next_event(&mut self) -> BoxFuture<'_, Result<Option<EventEnvelope>, String>>;
}

/// Opens a NATS subscription at a `wss://` URL. Tests swap in a scripted one.
pub type NatsOpener =
    Arc<dyn Fn(Url) -> BoxFuture<'static, Result<Box<dyn NatsEvents>, String>> + Send + Sync>;

/// One delivery from a NATS `PROFILE_NOTICES` subscription.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProfileNoticeDelivery {
    /// A decoded [`ProfileUpdatedNotice`].
    Updated(ProfileUpdatedNotice),
    /// A malformed payload (e.g. JSON decode error) that still invalidates profile state without
    /// reconnecting, since `PROFILE_NOTICES` uses `ack_policy: none`.
    Malformed,
}

/// The profile update notices of one NATS subscription.
pub trait NatsProfileNotices: Send {
    /// The next notice; `Ok(None)` or `Err` end the subscription.
    fn next_notice(&mut self) -> BoxFuture<'_, Result<Option<ProfileNoticeDelivery>, String>>;
}

/// Opens a NATS profile notice subscription at a `wss://` URL for one [`ProfileEventKey`].
/// Tests swap in a scripted one.
pub type ProfileNatsOpener = Arc<
    dyn Fn(Url, ProfileEventKey) -> BoxFuture<'static, Result<Box<dyn NatsProfileNotices>, String>>
        + Send
        + Sync,
>;

/// The live NATS link: the `EVENTS` consumer and the flag async-nats raises when the socket drops.
struct LiveNatsEvents {
    subscription: EventSubscription,
    lost: watch::Receiver<bool>,
}

impl NatsEvents for LiveNatsEvents {
    fn next_event(&mut self) -> BoxFuture<'_, Result<Option<EventEnvelope>, String>> {
        Box::pin(async move {
            loop {
                tokio::select! {
                    _ = self.lost.wait_for(|lost| *lost) => return Err("NATS disconnected".into()),
                    next = self.subscription.next() => match next {
                        Ok(Some((sequenced, _))) => return Ok(Some(sequenced.event)),
                        Ok(None) => return Ok(None),
                        // A record type this build does not know (Orbit adds them) or a body it
                        // cannot read: skip that one event, keep the stream.
                        Err(error) if error.is::<serde_json::Error>() => {}
                        Err(error) => return Err(error.to_string()),
                    },
                }
            }
        })
    }
}

/// How often async-nats may reconnect on its own after a disconnect. The follower drops the
/// client at the first `Disconnected`, but async-nats's connection task keeps reconnecting
/// without reading its command channel, so a dropped client cannot stop it: only this bound
/// does. Its count restarts at each successful connect. `0` would mean unlimited.
const NATS_MAX_RECONNECTS: usize = 1;

/// The connect options of a NATS client: `tls` for `wss://` (async-nats uses it as given,
/// reads no system roots, and refuses a server that does not offer TLS), on top of
/// [`nats_policy`].
fn nats_connect_options(
    tls: rustls::ClientConfig,
    lost: watch::Sender<bool>,
) -> async_nats::ConnectOptions {
    nats_policy(lost).tls_client_config(tls)
}

/// Everything but TLS: only the URL the Gateway named (a server the broker advertises could be
/// `ws://`), the reconnect bound, and `lost` raised when the socket drops or the client closes.
fn nats_policy(lost: watch::Sender<bool>) -> async_nats::ConnectOptions {
    apply_nats_policy(async_nats::ConnectOptions::new(), lost)
}

fn apply_nats_policy(
    options: async_nats::ConnectOptions,
    lost: watch::Sender<bool>,
) -> async_nats::ConnectOptions {
    options
        .ignore_discovered_servers()
        .connection_timeout(HANDSHAKE)
        .max_reconnects(NATS_MAX_RECONNECTS)
        .name("conn")
        .event_callback(move |event| {
            if matches!(
                event,
                async_nats::Event::Disconnected | async_nats::Event::Closed
            ) {
                lost.send_replace(true);
            }
            std::future::ready(())
        })
}

/// Connects to Orbit NATS with the platform TLS verifier and opens this connection's `EVENTS`
/// consumer. The Gateway admits the caller by its WireGuard peer: no credential.
fn open_nats(url: Url) -> BoxFuture<'static, Result<Box<dyn NatsEvents>, String>> {
    Box::pin(async move {
        let tls = platform_tls_config().map_err(|e| e.to_string())?;
        let (lost_tx, lost) = watch::channel(false);
        let client = nats_connect_options(tls, lost_tx)
            .connect(url.as_str())
            .await
            .map_err(|e| e.to_string())?;
        let subscription = NatsClient::new(client)
            .events()
            .await
            .map_err(|e| e.to_string())?;
        Ok(Box::new(LiveNatsEvents { subscription, lost }) as Box<dyn NatsEvents>)
    })
}

/// The live NATS profile link: the `PROFILE_NOTICES` consumer and the disconnect flag.
struct LiveNatsProfileNotices {
    subscription: ProfileNoticeSubscription,
    lost: watch::Receiver<bool>,
}

impl NatsProfileNotices for LiveNatsProfileNotices {
    fn next_notice(&mut self) -> BoxFuture<'_, Result<Option<ProfileNoticeDelivery>, String>> {
        Box::pin(async move {
            tokio::select! {
                _ = self.lost.wait_for(|lost| *lost) => Err("NATS disconnected".into()),
                next = self.subscription.next() => match next {
                    Ok(Some((notice, _))) => Ok(Some(ProfileNoticeDelivery::Updated(notice))),
                    Ok(None) => Ok(None),
                    // `PROFILE_NOTICES` uses `ack_policy: none`: a malformed notice payload must
                    // still invalidate so the client re-reads authoritative settings over HTTP,
                    // without dropping the subscription.
                    Err(error) if error.is::<serde_json::Error>() => {
                        Ok(Some(ProfileNoticeDelivery::Malformed))
                    }
                    Err(error) => Err(error.to_string()),
                },
            }
        })
    }
}

/// Connect options for a `PROFILE_NOTICES` connection: sets `user = "conn-profile:<key>"` via
/// `with_auth_callback` with `password: None` so the NATS `CONNECT` message carries only `user`
/// and no `pass` credential (required by Orbit Gateway's `NodeBusAccess::realtimeIdentity`).
fn profile_nats_connect_options(
    tls: rustls::ClientConfig,
    lost: watch::Sender<bool>,
    key: &ProfileEventKey,
) -> async_nats::ConnectOptions {
    profile_nats_policy(lost, key).tls_client_config(tls)
}

fn profile_nats_policy(
    lost: watch::Sender<bool>,
    key: &ProfileEventKey,
) -> async_nats::ConnectOptions {
    let user = format!("conn-profile:{key}");
    let options = async_nats::ConnectOptions::with_auth_callback(move |_| {
        let mut auth = async_nats::Auth::new();
        auth.username = Some(user.clone());
        std::future::ready(Ok::<_, async_nats::AuthError>(auth))
    });
    apply_nats_policy(options, lost)
}

/// Connects to Orbit NATS with the platform TLS verifier and `user = "conn-profile:<key>"`
/// (without `pass`) and opens the `PROFILE_NOTICES` consumer for `key`.
fn open_profile_nats(
    url: Url,
    key: ProfileEventKey,
) -> BoxFuture<'static, Result<Box<dyn NatsProfileNotices>, String>> {
    Box::pin(async move {
        let tls = platform_tls_config().map_err(|e| e.to_string())?;
        let (lost_tx, lost) = watch::channel(false);
        let client = profile_nats_connect_options(tls, lost_tx, &key)
            .connect(url.as_str())
            .await
            .map_err(|e| e.to_string())?;
        let subscription = NatsClient::new(client)
            .profile_notices(&key)
            .await
            .map_err(|e| e.to_string())?;
        Ok(Box::new(LiveNatsProfileNotices { subscription, lost }) as Box<dyn NatsProfileNotices>)
    })
}

/// What the NATS profile task tells the follower.
#[derive(Debug)]
enum ProfileNatsItem {
    Open,
    Notice(ProfileNoticeDelivery),
}

/// A running NATS `PROFILE_NOTICES` subscription. Dropping it aborts its pull task and closes
/// the client cleanly.
struct ProfileNatsFeed {
    items: mpsc::Receiver<ProfileNatsItem>,
    task: JoinHandle<()>,
}

impl Drop for ProfileNatsFeed {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl ProfileNatsFeed {
    fn spawn(opener: &ProfileNatsOpener, url: Url, key: ProfileEventKey) -> Self {
        let (sender, items) = mpsc::channel(NATS_BUFFER);
        let open = opener(url, key);
        let task = tokio::spawn(async move {
            let Ok(Ok(mut notices)) = timeout(HANDSHAKE, open).await else {
                return;
            };
            if sender.send(ProfileNatsItem::Open).await.is_err() {
                return;
            }
            while let Ok(Some(notice)) = notices.next_notice().await {
                if sender.send(ProfileNatsItem::Notice(notice)).await.is_err() {
                    return;
                }
            }
        });
        Self { items, task }
    }
}

/// What the NATS task tells the follower.
#[derive(Debug)]
enum NatsItem {
    Open,
    Event(EventEnvelope),
}

/// A running NATS subscription. Its own task pulls, so the follower's `select!` never drops a
/// pull half way (the consumer does not redeliver). Dropping it stops the task and the client.
struct NatsFeed {
    items: mpsc::Receiver<NatsItem>,
    task: JoinHandle<()>,
}

impl Drop for NatsFeed {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl NatsFeed {
    fn spawn(opener: &NatsOpener, url: Url) -> Self {
        let (sender, items) = mpsc::channel(NATS_BUFFER);
        let open = opener(url);
        let task = tokio::spawn(async move {
            let Ok(Ok(mut events)) = timeout(HANDSHAKE, open).await else {
                return;
            };
            if sender.send(NatsItem::Open).await.is_err() {
                return;
            }
            while let Ok(Some(event)) = events.next_event().await {
                if sender.send(NatsItem::Event(event)).await.is_err() {
                    return;
                }
            }
        });
        Self { items, task }
    }
}

/// A running follower. Dropping it stops the connection and the poll.
#[derive(Debug)]
pub struct TasksFollower {
    status: watch::Receiver<TasksLiveStatus>,
    events: broadcast::Sender<OrbitRealtimeEvent>,
    profile_channel: watch::Sender<Option<String>>,
    task: JoinHandle<()>,
}

impl TasksFollower {
    /// The current status, and changes to it.
    pub fn status(&self) -> watch::Receiver<TasksLiveStatus> {
        self.status.clone()
    }

    /// Subscribes to app-wide Orbit Gateway notices (`FleetChanged`, `ProfileChanged`) arriving
    /// over Orbit NATS (`EVENTS` + `PROFILE_NOTICES`).
    pub fn subscribe_events(&self) -> broadcast::Receiver<OrbitRealtimeEvent> {
        self.events.subscribe()
    }

    /// Updates the private Conn profile channel (`private-conn-profile.<key>` returned by
    /// `GET /api/v1/conn/me`) so `PROFILE_NOTICES` arrive live without polling.
    pub fn set_profile_channel(&self, channel: Option<String>) {
        let normalized = channel
            .map(|c| c.trim().to_owned())
            .filter(|c| !c.is_empty());
        if *self.profile_channel.borrow() != normalized {
            let _ = self.profile_channel.send(normalized);
        }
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

/// Starts following Orbit's Tasks (and app-wide Fleet/Profile notices) on `runtime`.
/// Keep one follower per app, shared by all views.
pub fn follow_orbit_tasks(
    runtime: &tokio::runtime::Handle,
    client: OrbitTasksClient,
) -> TasksFollower {
    follow_with_openers(
        runtime,
        client,
        Arc::new(open_nats),
        Arc::new(open_profile_nats),
        Timing::LIVE,
    )
}

/// Runs the production follower with scripted NATS subscriptions for bridge tests.
#[cfg(feature = "testkit")]
pub fn follow_orbit_tasks_with_openers(
    runtime: &tokio::runtime::Handle,
    client: OrbitTasksClient,
    nats_opener: NatsOpener,
    profile_nats_opener: ProfileNatsOpener,
) -> TasksFollower {
    follow_with_openers(
        runtime,
        client,
        nats_opener,
        profile_nats_opener,
        Timing::LIVE,
    )
}

/// [`follow_orbit_tasks`] with the NATS connection and the clock supplied, for tests.
#[cfg(test)]
fn follow_with_nats(
    runtime: &tokio::runtime::Handle,
    client: OrbitTasksClient,
    nats_opener: NatsOpener,
    timing: Timing,
) -> TasksFollower {
    follow_with_openers(
        runtime,
        client,
        nats_opener,
        Arc::new(open_profile_nats),
        timing,
    )
}

/// [`follow_orbit_tasks`] with both NATS openers and the clock supplied, for tests.
fn follow_with_openers(
    runtime: &tokio::runtime::Handle,
    client: OrbitTasksClient,
    nats_opener: NatsOpener,
    profile_nats_opener: ProfileNatsOpener,
    timing: Timing,
) -> TasksFollower {
    let (sender, status) = watch::channel(TasksLiveStatus::Connecting);
    let (events, _) = broadcast::channel(64);
    let (profile_channel_tx, profile_channel_rx) = watch::channel(None);
    let task = runtime.spawn(run(
        client,
        sender,
        events.clone(),
        profile_channel_rx,
        nats_opener,
        profile_nats_opener,
        timing,
    ));
    TasksFollower {
        status,
        events,
        profile_channel: profile_channel_tx,
        task,
    }
}

/// One root GET call; the `data` object of a 2xx answer (or the answer itself when it has none).
async fn request(transport: &dyn GatewayTransport, path: &str) -> Option<Map<String, Value>> {
    let request = GatewayRequest {
        method: GatewayMethod::Get,
        body: None,
        timeout: Some(REQUEST_TIMEOUT),
        ..GatewayRequest::get(path).at_root()
    };
    let response = transport.send(request).await.ok()?;
    if !(200..300).contains(&response.status) {
        return None;
    }
    let envelope = realtime_object(&Value::String(response.body))?;
    envelope
        .get("data")
        .and_then(realtime_object)
        .or(Some(envelope))
}

/// One `/api/v1/conn/*` GET call (for example `GET /api/v1/conn/realtime` for Collection-only
/// peers).
async fn conn_request(transport: &dyn GatewayTransport, path: &str) -> Option<Map<String, Value>> {
    let request = GatewayRequest {
        method: GatewayMethod::Get,
        body: None,
        timeout: Some(REQUEST_TIMEOUT),
        ..GatewayRequest::get(path)
    };
    let response = transport.send(request).await.ok()?;
    if !(200..300).contains(&response.status) {
        return None;
    }
    let envelope = realtime_object(&Value::String(response.body))?;
    envelope
        .get("data")
        .and_then(realtime_object)
        .or(Some(envelope))
}

async fn next_nats(nats: &mut Option<NatsFeed>) -> Option<NatsItem> {
    match nats {
        Some(nats) => nats.items.recv().await,
        None => std::future::pending().await,
    }
}

async fn next_profile_nats(nats: &mut Option<ProfileNatsFeed>) -> Option<ProfileNatsItem> {
    match nats {
        Some(nats) => nats.items.recv().await,
        None => std::future::pending().await,
    }
}

async fn sleep_until_some(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

struct Follow {
    client: OrbitTasksClient,
    transport: Arc<dyn GatewayTransport>,
    status: watch::Sender<TasksLiveStatus>,
    events: broadcast::Sender<OrbitRealtimeEvent>,
    nats_opener: NatsOpener,
    profile_nats_opener: ProfileNatsOpener,
    timing: Timing,
    nats_url: Option<Url>,
    nats: Option<NatsFeed>,
    profile_nats: Option<ProfileNatsFeed>,
    profile_nats_key: Option<ProfileEventKey>,
    profile_nats_open: bool,
    profile_nats_recovering: bool,
    desired_profile_channel: Option<String>,
    /// When to try the profile subscription again after a failure.
    profile_retry_at: Option<Instant>,
    /// The wait before the next profile retry; doubles per failure, resets on success.
    profile_backoff: Duration,
    /// Record events flow: the NATS `EVENTS` consumer is open.
    live: bool,
    batch: Option<TasksInvalidation>,
    fleet_dirty: bool,
    profile_dirty: bool,
    batch_at: Option<Instant>,
}

impl Follow {
    fn publish(&self, status: TasksLiveStatus) {
        self.status.send_replace(status);
    }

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

    fn flush(&mut self) {
        self.batch_at = None;
        if let Some(target) = self.batch.take() {
            self.client.invalidate(target);
        }
        if std::mem::take(&mut self.fleet_dirty) {
            let _ = self.events.send(OrbitRealtimeEvent::FleetChanged);
        }
        if std::mem::take(&mut self.profile_dirty) {
            let _ = self.events.send(OrbitRealtimeEvent::ProfileChanged);
        }
    }

    /// The profile subscription failed: try again after the backoff, which doubles up to its bound.
    fn retry_profile_later(&mut self) {
        self.profile_retry_at = Some(Instant::now() + self.profile_backoff);
        self.profile_backoff = (self.profile_backoff * 2).min(self.timing.profile_retry_max);
    }

    /// Closes the NATS profile notice feed and clears its active key state.
    fn drop_profile_nats(&mut self) {
        self.profile_nats = None;
        self.profile_nats_key = None;
        self.profile_nats_open = false;
    }

    /// Parses the desired `private-conn-profile.<32-hex>` channel into a [`ProfileEventKey`].
    fn desired_profile_event_key(&self) -> Option<ProfileEventKey> {
        self.desired_profile_channel
            .as_deref()
            .and_then(parse_profile_event_key)
    }

    /// The NATS `EVENTS` link failed or refused: record events wait for the next attempt.
    /// `profile_nats` is independent and stays open.
    fn nats_failed(&mut self) {
        self.nats = None;
        self.live = false;
        self.publish(TasksLiveStatus::Polling);
    }

    /// The NATS `PROFILE_NOTICES` link ended or failed to open: back off and emit
    /// [`OrbitRealtimeEvent::ProfileChanged`] so the owning client refreshes `GET /api/v1/conn/me`
    /// (renewing an expired key) and pulls missed profile settings.
    fn profile_nats_failed(&mut self) {
        self.profile_nats_recovering = true;
        self.drop_profile_nats();
        if self.desired_profile_event_key().is_some() {
            self.retry_profile_later();
            self.enqueue_orbit_event(OrbitRealtimeEvent::ProfileChanged);
        }
    }

    /// The NATS `PROFILE_NOTICES` consumer opened, or delivered a profile update notice.
    fn handle_profile_nats(&mut self, item: ProfileNatsItem) {
        match item {
            ProfileNatsItem::Open => {
                self.profile_nats_open = true;
                self.profile_backoff = self.timing.profile_retry_min;
                self.profile_retry_at = None;
                if std::mem::take(&mut self.profile_nats_recovering) {
                    self.enqueue_orbit_event(OrbitRealtimeEvent::ProfileChanged);
                }
            }
            ProfileNatsItem::Notice(_notice) => {
                self.enqueue_orbit_event(OrbitRealtimeEvent::ProfileChanged);
            }
        }
    }

    fn sync_profile_subscription(&mut self) {
        let desired = self.desired_profile_event_key();
        if desired.is_none() {
            self.profile_nats_recovering = false;
        }
        if self.profile_nats_key == desired && (desired.is_none() || self.profile_nats.is_some()) {
            if self.profile_nats_open || desired.is_none() {
                self.profile_retry_at = None;
            }
            return;
        }
        self.drop_profile_nats();
        let Some(key) = desired else {
            self.profile_retry_at = None;
            return;
        };
        let Some(url) = self.nats_url.clone() else {
            return;
        };
        self.profile_nats_key = Some(key.clone());
        self.profile_nats = Some(ProfileNatsFeed::spawn(&self.profile_nats_opener, url, key));
    }

    /// Whether [`Follow::connect`] has anything to check or open: an `EVENTS` link that is neither
    /// live nor opening, or a missing `nats_url` when a profile key is set.
    fn needs_connect(&self) -> bool {
        (!self.live && self.nats.is_none())
            || (self.nats_url.is_none() && self.desired_profile_event_key().is_some())
    }

    /// Reads `GET /api/v1/realtime` (falling back to `GET /api/v1/conn/realtime` for
    /// Collection-only peers) and opens the NATS `EVENTS` and `PROFILE_NOTICES` feeds.
    async fn connect(&mut self) {
        if !self.needs_connect() {
            return;
        }
        let (config, root_realtime) =
            if let Some(config) = request(&*self.transport, "/realtime").await {
                (config, true)
            } else if let Some(config) = conn_request(&*self.transport, "/realtime").await {
                (config, false)
            } else {
                if !self.live {
                    self.nats = None;
                    self.publish(TasksLiveStatus::Polling);
                }
                return;
            };
        match nats_endpoint(&config) {
            Ok(Some(url)) => {
                if self.nats_url.as_ref() != Some(&url) {
                    if self.profile_nats.is_some() {
                        self.profile_nats_recovering = true;
                    }
                    self.nats_url = Some(url.clone());
                    self.drop_profile_nats();
                    self.profile_retry_at = None;
                    self.profile_backoff = self.timing.profile_retry_min;
                }
                if root_realtime && !self.live && self.nats.is_none() {
                    self.nats = Some(NatsFeed::spawn(&self.nats_opener, url));
                } else if !root_realtime && !self.live {
                    self.publish(TasksLiveStatus::Polling);
                }
                if self.profile_retry_at.is_none() {
                    self.sync_profile_subscription();
                }
            }
            Ok(None) | Err(NatsUrlError) => {
                if self.profile_nats.is_some() {
                    self.profile_nats_recovering = true;
                }
                self.nats_url = None;
                self.drop_profile_nats();
                self.nats_failed();
            }
        }
    }

    /// The NATS consumer opened, or brought a record event.
    fn handle_nats(&mut self, item: NatsItem) {
        match item {
            NatsItem::Open => {
                self.live = true;
                self.publish(TasksLiveStatus::Live);
                self.enqueue(TasksInvalidation::List);
            }
            NatsItem::Event(event) => {
                if let Some(target) = nats_task_notice(&event) {
                    self.enqueue(target);
                }
                if let Some(orbit_event) = nats_realtime_event(&event) {
                    self.enqueue_orbit_event(orbit_event);
                }
            }
        }
    }
}

async fn run(
    client: OrbitTasksClient,
    status: watch::Sender<TasksLiveStatus>,
    events: broadcast::Sender<OrbitRealtimeEvent>,
    mut profile_channel_rx: watch::Receiver<Option<String>>,
    nats_opener: NatsOpener,
    profile_nats_opener: ProfileNatsOpener,
    timing: Timing,
) {
    let transport = client.transport();
    let initial_profile_channel = profile_channel_rx.borrow().clone();
    let mut follow = Follow {
        client,
        transport,
        status,
        events,
        nats_opener,
        profile_nats_opener,
        timing,
        nats_url: None,
        nats: None,
        profile_nats: None,
        profile_nats_key: None,
        profile_nats_open: false,
        profile_nats_recovering: false,
        desired_profile_channel: initial_profile_channel,
        profile_retry_at: None,
        profile_backoff: timing.profile_retry_min,
        live: false,
        batch: None,
        fleet_dirty: false,
        profile_dirty: false,
        batch_at: None,
    };
    follow.publish(TasksLiveStatus::Connecting);
    follow.connect().await;
    let mut next_tick = Instant::now() + timing.refresh;
    let mut cycles: u64 = 0;
    loop {
        tokio::select! {
            item = next_nats(&mut follow.nats) => match item {
                Some(item) => follow.handle_nats(item),
                None => follow.nats_failed(),
            },
            item = next_profile_nats(&mut follow.profile_nats) => match item {
                Some(item) => follow.handle_profile_nats(item),
                None => follow.profile_nats_failed(),
            },
            changed = profile_channel_rx.changed() => {
                if changed.is_ok() {
                    follow.desired_profile_channel = profile_channel_rx.borrow().clone();
                    follow.profile_nats_recovering = false;
                    // A new key starts a fresh backoff.
                    follow.profile_backoff = follow.timing.profile_retry_min;
                    follow.profile_retry_at = None;
                    follow.sync_profile_subscription();
                }
            }
            () = sleep_until_some(follow.profile_retry_at) => {
                follow.profile_retry_at = None;
                follow.sync_profile_subscription();
            }
            () = sleep_until_some(follow.batch_at) => follow.flush(),
            () = sleep_until(next_tick) => {
                follow.enqueue(TasksInvalidation::List);
                if !follow.live && !follow.profile_nats_open {
                    follow.enqueue_orbit_event(OrbitRealtimeEvent::ProfileChanged);
                }
                follow.flush();
                cycles += 1;
                if follow.needs_connect() && cycles.is_multiple_of(2) {
                    follow.connect().await;
                }
                next_tick += timing.refresh;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::super::gateway::{GatewayError, GatewayResponse};
    use super::*;

    #[test]
    fn classifies_fleet_and_profile_events() {
        assert_eq!(
            orbit_realtime_event("node.updated"),
            Some(OrbitRealtimeEvent::FleetChanged)
        );
        assert_eq!(
            orbit_realtime_event("instance.updated"),
            Some(OrbitRealtimeEvent::FleetChanged)
        );
        assert_eq!(
            orbit_realtime_event("deployment.finished"),
            Some(OrbitRealtimeEvent::FleetChanged)
        );
        assert_eq!(
            orbit_realtime_event("conn.profile.updated"),
            Some(OrbitRealtimeEvent::ProfileChanged)
        );
        assert_eq!(orbit_realtime_event("tasks.updated"), None);
    }

    #[test]
    fn maps_only_task_notices_to_invalidations() {
        use TasksInvalidation::{List, Task};
        assert_eq!(
            orbit_task_notice("task_group.created", &json!({ "id": 1 })),
            Some(Task(1))
        );
        assert_eq!(
            orbit_task_notice("task_group.updated", &json!(json!({ "id": 2 }).to_string())),
            Some(Task(2))
        );
        assert_eq!(
            orbit_task_notice(
                "agent_thread.updated",
                &json!({ "id": 99, "task_group_id": 3, "task_id": 4 })
            ),
            Some(Task(3))
        );
        assert_eq!(
            orbit_task_notice("tasks.updated", &json!({ "enabled": false })),
            Some(List)
        );
        assert_eq!(
            orbit_task_notice("agent_thread.updated", &json!({ "task_id": 4 })),
            None
        );
        assert_eq!(orbit_task_notice("unrelated", &json!({ "id": 1 })), None);
        assert_eq!(
            orbit_task_notice("task_group.updated", &json!({ "id": "1" })),
            None
        );
    }

    struct Discovery {
        seen: Mutex<Vec<GatewayRequest>>,
        nats_url: Mutex<Option<Value>>,
        /// `GET /realtime` answers 503 while set.
        fail_realtime: AtomicBool,
        /// Root `GET /api/v1/realtime` answers 403 while set (Collection-only peer).
        fail_root_realtime: AtomicBool,
        realtime_calls: AtomicUsize,
    }

    impl Discovery {
        fn new(nats_url: Option<Value>) -> Self {
            Self {
                seen: Mutex::new(Vec::new()),
                nats_url: Mutex::new(nats_url),
                fail_realtime: AtomicBool::new(false),
                fail_root_realtime: AtomicBool::new(false),
                realtime_calls: AtomicUsize::new(0),
            }
        }

        fn set_nats_url(&self, nats_url: Option<Value>) {
            if let Ok(mut guard) = self.nats_url.lock() {
                *guard = nats_url;
            }
        }
    }

    impl GatewayTransport for Discovery {
        fn send(
            &self,
            request: GatewayRequest,
        ) -> BoxFuture<'_, Result<GatewayResponse, GatewayError>> {
            let refused = if request.path == "/realtime" {
                self.realtime_calls.fetch_add(1, Ordering::SeqCst);
                self.fail_realtime.load(Ordering::SeqCst)
                    || (request.root && self.fail_root_realtime.load(Ordering::SeqCst))
            } else {
                false
            };
            if refused {
                if let Ok(mut seen) = self.seen.lock() {
                    seen.push(request);
                }
                return Box::pin(async {
                    Ok(GatewayResponse {
                        status: 503,
                        body: "{}".to_owned(),
                    })
                });
            }
            let body = if request.path == "/realtime" {
                let mut data = json!({});
                if let Some(nats_url) = self.nats_url.lock().ok().and_then(|g| g.clone()) {
                    data["nats_url"] = nats_url;
                }
                json!({ "data": data })
            } else {
                json!({})
            };
            if let Ok(mut seen) = self.seen.lock() {
                seen.push(request);
            }
            Box::pin(async move {
                Ok(GatewayResponse {
                    status: 200,
                    body: body.to_string(),
                })
            })
        }
    }

    #[tokio::test]
    async fn falls_back_to_polling_when_realtime_is_unavailable() {
        struct Refusing;
        impl GatewayTransport for Refusing {
            fn send(
                &self,
                _: GatewayRequest,
            ) -> BoxFuture<'_, Result<GatewayResponse, GatewayError>> {
                Box::pin(async {
                    Ok(GatewayResponse {
                        status: 403,
                        body: "{}".to_owned(),
                    })
                })
            }
        }
        let client = OrbitTasksClient::new(Arc::new(Refusing));
        let follower = follow_orbit_tasks(&tokio::runtime::Handle::current(), client);
        let mut status = follower.status();
        let polling = timeout(
            Duration::from_secs(2),
            status.wait_for(|s| *s == TasksLiveStatus::Polling),
        )
        .await;
        assert!(polling.is_ok_and(|r| r.is_ok()));
    }

    fn envelope(kind: &str, id: Value, data: Value) -> EventEnvelope {
        serde_json::from_value(json!({
            "type": kind, "id": id, "at": "2026-12-01T10:00:00+00:00", "data": data,
        }))
        .unwrap_or_else(|error| panic!("envelope {kind}: {error}"))
    }

    #[test]
    fn maps_nats_record_events() {
        use TasksInvalidation::{List, Task};
        let created = envelope(
            "task_group.created",
            json!(5),
            json!({ "id": 5, "status": "open" }),
        );
        assert_eq!(nats_task_notice(&created), Some(Task(5)));
        // The record ID stands in when `data` has none.
        let updated = envelope("task_group.updated", json!(6), json!({ "status": "done" }));
        assert_eq!(nats_task_notice(&updated), Some(Task(6)));
        let thread = envelope(
            "agent_thread.updated",
            json!(99),
            json!({ "id": 99, "task_group_id": 3, "task_id": 4, "state": "working" }),
        );
        assert_eq!(nats_task_notice(&thread), Some(Task(3)));
        let toggled = envelope("tasks.updated", json!(0), json!({ "enabled": true }));
        assert_eq!(nats_task_notice(&toggled), Some(List));
        let string_id = envelope("task_group.updated", json!("6"), json!({}));
        assert_eq!(nats_task_notice(&string_id), None);
        let comment = envelope(
            "task_comment.created",
            json!(1),
            json!({ "task_group_id": 3 }),
        );
        assert_eq!(nats_task_notice(&comment), None);
        for task_event in [&created, &updated, &thread, &toggled] {
            assert_eq!(nats_realtime_event(task_event), None);
        }

        for kind in [
            "node.created",
            "node.updated",
            "node.deleted",
            "instance.updated",
            "deployment.created",
            "deployment.updated",
            "conn.environment.updated",
        ] {
            let event = envelope(kind, json!(1), json!({}));
            assert_eq!(
                nats_realtime_event(&event),
                Some(OrbitRealtimeEvent::FleetChanged),
                "{kind}"
            );
            assert_eq!(nats_task_notice(&event), None, "{kind}");
        }
        let profile = envelope("conn.profile.updated", json!(1), json!({ "version": 2 }));
        assert_eq!(
            nats_realtime_event(&profile),
            Some(OrbitRealtimeEvent::ProfileChanged)
        );
        let process = envelope("process.status", json!(1), json!({}));
        assert_eq!(nats_realtime_event(&process), None);
        assert_eq!(nats_task_notice(&process), None);
    }

    /// Every record type orbit-nats knows decodes: the follower reads `type` through it.
    #[test]
    fn record_event_types_round_trip() {
        for kind in [
            RecordEventType::TaskGroupCreated,
            RecordEventType::AgentThreadUpdated,
            RecordEventType::TasksUpdated,
            RecordEventType::ConnProfileUpdated,
        ] {
            let event = envelope(kind.as_str(), json!(1), json!({}));
            assert_eq!(event.event_type, kind);
        }
        let unknown = serde_json::from_value::<EventEnvelope>(json!({
            "type": "something.new", "id": 1, "at": "", "data": {},
        }));
        assert!(
            unknown.is_err(),
            "an unknown type is a decode error the NATS link skips"
        );
    }

    fn config(nats_url: Value) -> Map<String, Value> {
        let mut config = json!({});
        config["nats_url"] = nats_url;
        realtime_object(&config).unwrap_or_default()
    }

    /// An older Gateway that names only `relay_url` is ignored (returns `Ok(None)`).
    #[test]
    fn ignores_legacy_relay_url() {
        for legacy in [
            json!("wss://10.44.0.1:4223"),
            json!("ws://10.44.0.1:4223"),
            json!(42),
        ] {
            let answer = json!({ "relay_url": legacy });
            let config = realtime_object(&answer).unwrap_or_default();
            assert_eq!(nats_endpoint(&config), Ok(None), "{legacy}");
        }
    }

    #[test]
    fn reads_the_nats_url() {
        let without = realtime_object(&json!({})).unwrap_or_default();
        assert_eq!(nats_endpoint(&without), Ok(None));
        assert_eq!(nats_endpoint(&config(json!(null))), Ok(None));
        assert_eq!(
            nats_endpoint(&config(json!("wss://10.44.0.1:4223")))
                .ok()
                .flatten()
                .map(|u| u.to_string())
                .as_deref(),
            Some("wss://10.44.0.1:4223/")
        );
        for bad in [
            json!("ws://10.44.0.1:4223"),
            json!("nats://10.44.0.1:4222"),
            json!("https://10.44.0.1:4223"),
            json!(""),
            json!("wss://"),
            json!("wss://conn-client:x@10.44.0.1:4223"),
            // URL parsing would quietly normalize these to `wss://broker.example/`: the Gateway
            // must name an explicit authority.
            json!("wss:///broker.example"),
            json!("wss://\\broker.example"),
            json!("wss:broker.example"),
            // URL parsing strips tabs and newlines anywhere, so these too would normalize to
            // a host that is not the one the Gateway wrote.
            json!("wss://\t/broker.example"),
            json!("wss://\r\n/broker.example"),
            json!("wss://broker\t.example"),
            // async-nats logs the server address with its query: a token there would leak.
            json!("wss://nats.example.test/?token=secret-sentinel"),
            json!("wss://nats.example.test/?"),
            json!("wss://nats.example.test/#frag"),
            json!("wss://nats.example.test/#token=secret-sentinel"),
            json!(4223),
            json!(["wss://10.44.0.1:4223"]),
        ] {
            assert_eq!(
                nats_endpoint(&config(bad.clone())),
                Err(NatsUrlError),
                "{bad}"
            );
        }
    }

    /// A scripted NATS link: the URLs it was asked to open, and the events each opened
    /// subscription yields (a closed script waits, as a quiet subscription does).
    #[derive(Clone, Default)]
    struct ScriptedNats {
        opened: Arc<Mutex<Vec<String>>>,
        feeds: Arc<Mutex<Vec<mpsc::UnboundedReceiver<Result<Option<EventEnvelope>, String>>>>>,
        refuse: bool,
    }

    struct Scripted(mpsc::UnboundedReceiver<Result<Option<EventEnvelope>, String>>);

    impl NatsEvents for Scripted {
        fn next_event(&mut self) -> BoxFuture<'_, Result<Option<EventEnvelope>, String>> {
            Box::pin(async move {
                match self.0.recv().await {
                    Some(item) => item,
                    None => std::future::pending().await,
                }
            })
        }
    }

    impl ScriptedNats {
        /// Queues one subscription; returns its event sender.
        fn feed(&self) -> mpsc::UnboundedSender<Result<Option<EventEnvelope>, String>> {
            let (sender, receiver) = mpsc::unbounded_channel();
            if let Ok(mut feeds) = self.feeds.lock() {
                feeds.push(receiver);
            }
            sender
        }

        fn opener(&self) -> NatsOpener {
            let nats = self.clone();
            Arc::new(move |url: Url| {
                let nats = nats.clone();
                Box::pin(async move {
                    if let Ok(mut opened) = nats.opened.lock() {
                        opened.push(url.to_string());
                    }
                    if nats.refuse {
                        return Err("refused".to_owned());
                    }
                    let feed = nats
                        .feeds
                        .lock()
                        .ok()
                        .and_then(|mut f| (!f.is_empty()).then(|| f.remove(0)));
                    match feed {
                        Some(feed) => Ok(Box::new(Scripted(feed)) as Box<dyn NatsEvents>),
                        None => Err("no scripted subscription".to_owned()),
                    }
                })
            })
        }

        fn opened(&self) -> Vec<String> {
            self.opened.lock().map(|o| o.clone()).unwrap_or_default()
        }
    }

    fn nats_transport(nats_url: Value) -> Arc<Discovery> {
        Arc::new(Discovery::new(Some(nats_url)))
    }

    async fn wait_status(follower: &TasksFollower, wanted: TasksLiveStatus) {
        let mut status = follower.status();
        let reached = timeout(Duration::from_secs(5), status.wait_for(|s| *s == wanted)).await;
        assert!(reached.is_ok_and(|r| r.is_ok()), "never {wanted:?}");
    }

    struct ScriptedProfileNotices {
        items: mpsc::UnboundedReceiver<Result<Option<ProfileNoticeDelivery>, String>>,
    }

    impl NatsProfileNotices for ScriptedProfileNotices {
        fn next_notice(&mut self) -> BoxFuture<'_, Result<Option<ProfileNoticeDelivery>, String>> {
            Box::pin(async move {
                self.items
                    .recv()
                    .await
                    .unwrap_or_else(|| Err("scripted profile stream closed".into()))
            })
        }
    }

    #[derive(Default)]
    struct ScriptedProfileNats {
        opened: Arc<Mutex<Vec<(String, ProfileEventKey)>>>,
        feeds: Arc<
            Mutex<
                std::collections::VecDeque<
                    Result<
                        mpsc::UnboundedReceiver<Result<Option<ProfileNoticeDelivery>, String>>,
                        String,
                    >,
                >,
            >,
        >,
    }

    impl ScriptedProfileNats {
        fn feed(&self) -> mpsc::UnboundedSender<Result<Option<ProfileNoticeDelivery>, String>> {
            let (tx, rx) = mpsc::unbounded_channel();
            if let Ok(mut feeds) = self.feeds.lock() {
                feeds.push_back(Ok(rx));
            }
            tx
        }

        fn refuse_next(&self) {
            if let Ok(mut feeds) = self.feeds.lock() {
                feeds.push_back(Err("profile NATS refused".to_owned()));
            }
        }

        fn opened(&self) -> Vec<(String, ProfileEventKey)> {
            self.opened
                .lock()
                .map(|opened| opened.clone())
                .unwrap_or_default()
        }

        fn opener(&self) -> ProfileNatsOpener {
            let opened = self.opened.clone();
            let feeds = self.feeds.clone();
            Arc::new(move |url, key| {
                let opened = opened.clone();
                let feeds = feeds.clone();
                Box::pin(async move {
                    if let Ok(mut opened) = opened.lock() {
                        opened.push((url.to_string(), key));
                    }
                    let next = feeds.lock().ok().and_then(|mut feeds| feeds.pop_front());
                    match next {
                        Some(Ok(items)) => Ok(Box::new(ScriptedProfileNotices { items })
                            as Box<dyn NatsProfileNotices>),
                        Some(Err(err)) => Err(err),
                        None => Err("no scripted profile NATS feed".to_owned()),
                    }
                })
            })
        }
    }

    const KEY_A: &str = "0123456789abcdef0123456789abcdef";
    const KEY_B: &str = "fedcba9876543210fedcba9876543210";

    #[test]
    fn parses_valid_profile_event_key_and_rejects_invalid() {
        assert_eq!(
            parse_profile_event_key(&format!("private-conn-profile.{KEY_A}"))
                .map(|k| k.to_string()),
            Some(KEY_A.to_owned())
        );
        for invalid in [
            KEY_A,
            "private-conn-profile.",
            "private-conn-profile.abcdef",
            "private-conn-profile.0123456789ABCDEF0123456789ABCDEF",
            "private-orbit",
        ] {
            assert_eq!(
                parse_profile_event_key(invalid),
                None,
                "expected invalid: {invalid}"
            );
        }
    }

    /// With a `nats_url`, both `EVENTS` and `PROFILE_NOTICES` run over NATS.
    #[tokio::test]
    async fn follows_events_and_profile_over_nats() {
        let transport = nats_transport(json!("wss://10.44.0.1:4223"));
        let nats = ScriptedNats::default();
        let events_tx = nats.feed();
        let profile_nats = ScriptedProfileNats::default();
        let profile_tx = profile_nats.feed();
        let client = OrbitTasksClient::new(transport.clone());
        let mut invalidations = client.subscribe();
        let follower = follow_with_openers(
            &tokio::runtime::Handle::current(),
            client,
            nats.opener(),
            profile_nats.opener(),
            Timing::LIVE,
        );
        let mut events = follower.subscribe_events();
        let profile_channel = format!("private-conn-profile.{KEY_A}");
        follower.set_profile_channel(Some(profile_channel));

        wait_status(&follower, TasksLiveStatus::Live).await;
        assert_eq!(nats.opened(), vec!["wss://10.44.0.1:4223/".to_owned()]);
        wait_until("profile NATS opened", || profile_nats.opened().len() == 1).await;
        assert_eq!(profile_nats.opened()[0].0, "wss://10.44.0.1:4223/");
        assert_eq!(profile_nats.opened()[0].1.to_string(), KEY_A);

        // The NATS link's own list refresh.
        let first = timeout(Duration::from_secs(2), invalidations.recv()).await;
        assert_eq!(
            first.ok().and_then(Result::ok),
            Some(TasksInvalidation::List)
        );

        // Incoming ProfileUpdatedNotice emits OrbitRealtimeEvent::ProfileChanged.
        let _ = profile_tx.send(Ok(Some(ProfileNoticeDelivery::Updated(
            ProfileUpdatedNotice {
                profile_id: 1,
                version: 2,
            },
        ))));
        profile_changed(&mut events).await;

        for event in [
            envelope("task_group.updated", json!(7), json!({ "id": 7 })),
            envelope("task_group.updated", json!(7), json!({ "id": 7 })),
        ] {
            let _ = events_tx.send(Ok(Some(event)));
        }
        let task = timeout(Duration::from_secs(2), invalidations.recv()).await;
        assert_eq!(
            task.ok().and_then(Result::ok),
            Some(TasksInvalidation::Task(7))
        );
        let _ = events_tx.send(Ok(Some(envelope("node.updated", json!(1), json!({})))));
        let fleet = timeout(Duration::from_secs(2), events.recv()).await;
        assert_eq!(
            fleet.ok().and_then(Result::ok),
            Some(OrbitRealtimeEvent::FleetChanged)
        );

        // The NATS `EVENTS` link ends: record events wait for the next attempt; profile NATS stays.
        let _ = events_tx.send(Err("NATS pull refused".to_owned()));
        wait_status(&follower, TasksLiveStatus::Polling).await;
        let _ = profile_tx.send(Ok(Some(ProfileNoticeDelivery::Updated(
            ProfileUpdatedNotice {
                profile_id: 1,
                version: 3,
            },
        ))));
        profile_changed(&mut events).await;
        drop(follower);
    }

    /// A NATS link that refuses leaves the follower polling.
    #[tokio::test]
    async fn a_refused_nats_polls() {
        let transport = nats_transport(json!("wss://10.44.0.1:4223"));
        let nats = ScriptedNats {
            refuse: true,
            ..ScriptedNats::default()
        };
        let client = OrbitTasksClient::new(transport.clone());
        let follower = follow_with_nats(
            &tokio::runtime::Handle::current(),
            client,
            nats.opener(),
            Timing::LIVE,
        );
        wait_status(&follower, TasksLiveStatus::Polling).await;
        assert_eq!(nats.opened().len(), 1);
        let seen = transport.seen.lock().map(|s| s.clone()).unwrap_or_default();
        assert!(seen.iter().all(|r| r.path == "/realtime"), "{seen:?}");
        drop(follower);
    }

    /// A plaintext `nats_url` is refused before any NATS connection.
    #[tokio::test]
    async fn refuses_a_plaintext_nats_url() {
        let transport = nats_transport(json!("ws://10.44.0.1:4223"));
        let nats = ScriptedNats::default();
        let _events_tx = nats.feed();
        let client = OrbitTasksClient::new(transport);
        let follower = follow_with_nats(
            &tokio::runtime::Handle::current(),
            client,
            nats.opener(),
            Timing::LIVE,
        );
        wait_status(&follower, TasksLiveStatus::Polling).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(nats.opened().is_empty());
        drop(follower);
    }

    /// Without a `nats_url` the follower stays in `Polling` and retries discovery until a valid
    /// `nats_url` is advertised, then connects to NATS `EVENTS` + `PROFILE_NOTICES`.
    #[tokio::test]
    async fn missing_nats_url_polls_and_recovers_when_nats_url_appears() {
        let transport = Arc::new(Discovery::new(None));
        let nats = ScriptedNats::default();
        let events_tx = nats.feed();
        let profile_nats = ScriptedProfileNats::default();
        let profile_tx = profile_nats.feed();
        let client = OrbitTasksClient::new(transport.clone());
        let follower = follow_with_openers(
            &tokio::runtime::Handle::current(),
            client,
            nats.opener(),
            profile_nats.opener(),
            FAST,
        );
        let mut events = follower.subscribe_events();
        follower.set_profile_channel(Some(format!("private-conn-profile.{KEY_A}")));

        wait_status(&follower, TasksLiveStatus::Polling).await;
        assert!(nats.opened().is_empty());
        assert!(profile_nats.opened().is_empty());

        // Gateway starts advertising `nats_url`.
        transport.set_nats_url(Some(json!("wss://10.44.0.1:4223")));
        wait_status(&follower, TasksLiveStatus::Live).await;
        wait_until("profile NATS opened after recovery", || {
            profile_nats.opened().len() == 1
        })
        .await;

        let _ = events_tx.send(Ok(Some(envelope("node.updated", json!(1), json!({})))));
        // Poll invalidations can already be queued from before the connection opened.
        timeout(Duration::from_secs(2), async {
            while events.recv().await.unwrap() != OrbitRealtimeEvent::FleetChanged {}
        })
        .await
        .unwrap();
        let _ = profile_tx.send(Ok(Some(ProfileNoticeDelivery::Updated(
            ProfileUpdatedNotice {
                profile_id: 1,
                version: 9,
            },
        ))));
        profile_changed(&mut events).await;
        drop(follower);
    }

    /// On a Collection-only peer, if periodic discovery returns a null/missing `nats_url` and
    /// drops an active `PROFILE_NOTICES` subscription, reopening when `nats_url` returns must
    /// emit a catch-up `ProfileChanged` even with no new notice sent after reopening.
    #[tokio::test]
    async fn discovery_outage_drop_emits_catchup_profile_changed_on_reopen() {
        let transport = nats_transport(json!("wss://10.44.0.1:4223"));
        transport.fail_root_realtime.store(true, Ordering::SeqCst);
        let nats = ScriptedNats::default();
        let profile_nats = ScriptedProfileNats::default();
        let first_tx = profile_nats.feed();
        let _reopened_tx = profile_nats.feed();
        let client = OrbitTasksClient::new(transport.clone());
        let follower = follow_with_openers(
            &tokio::runtime::Handle::current(),
            client,
            nats.opener(),
            profile_nats.opener(),
            FAST,
        );
        let mut events = follower.subscribe_events();
        follower.set_profile_channel(Some(format!("private-conn-profile.{KEY_A}")));
        wait_until("initial profile NATS opened", || {
            profile_nats.opened().len() == 1
        })
        .await;
        assert!(
            timeout(BATCH * 2, events.recv()).await.is_err(),
            "initial open must not invalidate"
        );

        // Discovery outage: Gateway returns null `nats_url`, dropping the active profile feed.
        transport.set_nats_url(Some(json!(null)));
        wait_until("profile NATS dropped on discovery outage", || {
            first_tx.is_closed()
        })
        .await;

        // Gateway recovers and advertises `nats_url` again; no notice is sent on `_reopened_tx`.
        transport.set_nats_url(Some(json!("wss://10.44.0.1:4223")));
        wait_until("profile NATS reopened after discovery outage", || {
            profile_nats.opened().len() == 2
        })
        .await;
        profile_changed(&mut events).await;
        drop(follower);
    }

    /// Short clocks, so retries happen within a test.
    const FAST: Timing = Timing {
        refresh: Duration::from_millis(100),
        profile_retry_min: Duration::from_millis(50),
        profile_retry_max: Duration::from_millis(200),
    };

    async fn wait_until(what: &str, check: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !check() {
            assert!(Instant::now() < deadline, "never: {what}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Waits for the next `ProfileChanged`, skipping other notices.
    async fn profile_changed(events: &mut broadcast::Receiver<OrbitRealtimeEvent>) {
        let found = timeout(Duration::from_secs(5), async {
            while let Ok(event) = events.recv().await {
                if event == OrbitRealtimeEvent::ProfileChanged {
                    return true;
                }
            }
            false
        })
        .await;
        assert!(found.is_ok_and(|found| found), "no ProfileChanged");
    }

    /// The NATS `EVENTS` link fails and the next `/realtime` discovery fails too: the
    /// `PROFILE_NOTICES` NATS feed stays open and keeps delivering profile changes.
    #[tokio::test]
    async fn keeps_profile_nats_across_a_failed_rediscovery() {
        let transport = nats_transport(json!("wss://10.44.0.1:4223"));
        let nats = ScriptedNats::default();
        let events_tx = nats.feed();
        let profile_nats = ScriptedProfileNats::default();
        let profile_tx = profile_nats.feed();
        let client = OrbitTasksClient::new(transport.clone());
        let follower = follow_with_openers(
            &tokio::runtime::Handle::current(),
            client,
            nats.opener(),
            profile_nats.opener(),
            FAST,
        );
        let mut events = follower.subscribe_events();
        follower.set_profile_channel(Some(format!("private-conn-profile.{KEY_A}")));
        wait_status(&follower, TasksLiveStatus::Live).await;
        wait_until("profile NATS opened", || profile_nats.opened().len() == 1).await;

        transport.fail_realtime.store(true, Ordering::SeqCst);
        let discoveries = transport.realtime_calls.load(Ordering::SeqCst);
        let _ = events_tx.send(Err("NATS pull refused".to_owned()));
        wait_status(&follower, TasksLiveStatus::Polling).await;
        wait_until("a failed rediscovery", || {
            transport.realtime_calls.load(Ordering::SeqCst) > discoveries
        })
        .await;
        tokio::time::sleep(Duration::from_millis(50)).await;

        let _ = profile_tx.send(Ok(Some(ProfileNoticeDelivery::Updated(
            ProfileUpdatedNotice {
                profile_id: 1,
                version: 4,
            },
        ))));
        profile_changed(&mut events).await;
        assert_eq!(*follower.status().borrow(), TasksLiveStatus::Polling);
        drop(follower);
    }

    /// Key rotation via `set_profile_channel` drops the old `ProfileNatsFeed` and opens a fresh
    /// one for the new `ProfileEventKey` without emitting a spurious `ProfileChanged` loop.
    #[tokio::test]
    async fn rotates_profile_nats_key_cleanly_without_self_trigger_loop() {
        let transport = nats_transport(json!("wss://10.44.0.1:4223"));
        let nats = ScriptedNats::default();
        let _events_tx = nats.feed();
        let profile_nats = ScriptedProfileNats::default();
        let old_tx = profile_nats.feed();
        let new_tx = profile_nats.feed();
        let client = OrbitTasksClient::new(transport);
        let follower = follow_with_openers(
            &tokio::runtime::Handle::current(),
            client,
            nats.opener(),
            profile_nats.opener(),
            FAST,
        );
        let mut events = follower.subscribe_events();
        follower.set_profile_channel(Some(format!("private-conn-profile.{KEY_A}")));
        wait_status(&follower, TasksLiveStatus::Live).await;
        wait_until("first profile NATS opened", || {
            profile_nats.opened().len() == 1
        })
        .await;

        // Rotate to KEY_B: old feed must be dropped and new feed opened for KEY_B.
        follower.set_profile_channel(Some(format!("private-conn-profile.{KEY_B}")));
        wait_until("rotated profile NATS opened", || {
            profile_nats.opened().len() == 2
        })
        .await;
        assert_eq!(profile_nats.opened()[1].1.to_string(), KEY_B);
        wait_until("old profile NATS dropped", || old_tx.is_closed()).await;

        // Rotating the key must NOT emit a spurious ProfileChanged event.
        tokio::time::sleep(Duration::from_millis(350)).await;
        assert!(
            matches!(
                events.try_recv(),
                Err(broadcast::error::TryRecvError::Empty)
            ),
            "key rotation must not trigger a ProfileChanged self-loop"
        );

        // Notices on the new key arrive normally.
        let _ = new_tx.send(Ok(Some(ProfileNoticeDelivery::Updated(
            ProfileUpdatedNotice {
                profile_id: 1,
                version: 5,
            },
        ))));
        profile_changed(&mut events).await;
        drop(follower);
    }

    /// Rediscovery during an outage preserves profile backoff unless the endpoint changes.
    #[tokio::test]
    async fn unchanged_nats_rediscovery_preserves_profile_backoff() {
        let transport = nats_transport(json!("wss://10.44.0.1:4223"));
        // Collection-only discovery keeps periodic rediscovery active without an EVENTS feed.
        transport.fail_root_realtime.store(true, Ordering::SeqCst);
        let nats = ScriptedNats::default();
        let profile_nats = ScriptedProfileNats::default();
        profile_nats.refuse_next();
        let _recovered_tx = profile_nats.feed();
        let retry = Duration::from_secs(30);
        let follower = follow_with_openers(
            &tokio::runtime::Handle::current(),
            OrbitTasksClient::new(transport.clone()),
            nats.opener(),
            profile_nats.opener(),
            Timing {
                profile_retry_min: retry,
                profile_retry_max: retry,
                ..FAST
            },
        );
        let mut events = follower.subscribe_events();
        follower.set_profile_channel(Some(format!("private-conn-profile.{KEY_A}")));
        profile_changed(&mut events).await;
        let failed_at = Instant::now();
        let calls = transport.realtime_calls.load(Ordering::SeqCst);
        wait_until("rediscovery ticks during profile backoff", || {
            transport.realtime_calls.load(Ordering::SeqCst) >= calls + 4
        })
        .await;
        // Let the rediscovery finish and any incorrectly spawned opener run.
        tokio::time::sleep(FAST.refresh).await;
        assert!(failed_at.elapsed() < retry);
        assert_eq!(
            profile_nats.opened().len(),
            1,
            "unchanged discovery must not reopen the profile feed before its retry deadline"
        );

        // A genuine endpoint change must clear the old deadline and reconnect immediately.
        transport.set_nats_url(Some(json!("wss://10.44.0.2:4223")));
        wait_until("new endpoint opens during old backoff", || {
            profile_nats.opened().len() == 2
        })
        .await;
        assert!(failed_at.elapsed() < retry);
        assert_eq!(profile_nats.opened()[1].0, "wss://10.44.0.2:4223/");
        drop(follower);
    }

    /// Failure and recovery both invalidate profile settings, but initial open and key rotation
    /// do not cause a refresh loop.
    #[tokio::test]
    async fn profile_nats_error_backs_off_and_emits_profile_changed_recovery() {
        let transport = nats_transport(json!("wss://10.44.0.1:4223"));
        let nats = ScriptedNats::default();
        let _events_tx = nats.feed();
        let profile_nats = ScriptedProfileNats::default();
        let initial_tx = profile_nats.feed();
        let recovered_tx = profile_nats.feed();
        let _rotated_tx = profile_nats.feed();
        let client = OrbitTasksClient::new(transport);
        let follower = follow_with_openers(
            &tokio::runtime::Handle::current(),
            client,
            nats.opener(),
            profile_nats.opener(),
            Timing {
                // Keep failure and recovery in separate event batches.
                profile_retry_min: Duration::from_secs(1),
                profile_retry_max: Duration::from_secs(1),
                ..FAST
            },
        );
        let mut events = follower.subscribe_events();
        follower.set_profile_channel(Some(format!("private-conn-profile.{KEY_A}")));
        wait_status(&follower, TasksLiveStatus::Live).await;
        wait_until("initial profile NATS opened", || {
            profile_nats.opened().len() == 1
        })
        .await;
        assert!(
            timeout(BATCH * 2, events.recv()).await.is_err(),
            "initial Open must not invalidate"
        );

        // Failure invalidates immediately, before the retry deadline.
        assert!(
            initial_tx
                .send(Err("profile NATS disconnected".into()))
                .is_ok()
        );
        profile_changed(&mut events).await;
        assert_eq!(
            profile_nats.opened().len(),
            1,
            "profile retry must back off"
        );
        wait_until("profile NATS retried", || profile_nats.opened().len() == 2).await;
        // Open itself must invalidate settings missed during the outage, without a notice.
        profile_changed(&mut events).await;

        // Recovered feed also delivers live notices.
        let _ = recovered_tx.send(Ok(Some(ProfileNoticeDelivery::Updated(
            ProfileUpdatedNotice {
                profile_id: 1,
                version: 6,
            },
        ))));
        profile_changed(&mut events).await;

        // Rotating after another failure cancels recovery state for the old key.
        assert!(
            recovered_tx
                .send(Err("profile NATS disconnected again".into()))
                .is_ok()
        );
        profile_changed(&mut events).await;
        follower.set_profile_channel(Some(format!("private-conn-profile.{KEY_B}")));
        wait_until("rotated profile NATS opened", || {
            profile_nats.opened().len() == 3
        })
        .await;
        assert_eq!(profile_nats.opened()[2].1.to_string(), KEY_B);
        assert!(
            timeout(BATCH * 2, events.recv()).await.is_err(),
            "key-rotation Open must not invalidate"
        );
        drop(follower);
    }

    /// A Collection-only peer (403 on `/api/v1/realtime`, 200 with `nats_url` on
    /// `/api/v1/conn/realtime`) discovers `nats_url` via `/api/v1/conn/realtime` and receives
    /// live profile updates over NATS.
    #[tokio::test]
    async fn collection_only_peer_discovers_nats_via_conn_realtime() {
        let transport = nats_transport(json!("wss://10.44.0.1:4223"));
        transport.fail_root_realtime.store(true, Ordering::SeqCst);
        let nats = ScriptedNats::default();
        let profile_nats = ScriptedProfileNats::default();
        let profile_tx = profile_nats.feed();
        let client = OrbitTasksClient::new(transport);
        let follower = follow_with_openers(
            &tokio::runtime::Handle::current(),
            client,
            nats.opener(),
            profile_nats.opener(),
            FAST,
        );
        let mut events = follower.subscribe_events();
        follower.set_profile_channel(Some(format!("private-conn-profile.{KEY_A}")));

        wait_until("profile NATS opened via /conn/realtime", || {
            profile_nats.opened().len() == 1
        })
        .await;
        assert!(
            nats.opened().is_empty(),
            "Collection-only peer does not open root EVENTS"
        );

        let _ = profile_tx.send(Ok(Some(ProfileNoticeDelivery::Updated(
            ProfileUpdatedNotice {
                profile_id: 2,
                version: 1,
            },
        ))));
        profile_changed(&mut events).await;
        drop(follower);
    }

    /// A NATS server stand-in: the first connection completes the handshake and is closed when
    /// `close_first` fires; every later one is closed at once, as a broker that is down. It
    /// counts the connections it accepted.
    async fn fake_nats(close_first: tokio::sync::oneshot::Receiver<()>) -> (u16, Arc<AtomicUsize>) {
        let Ok(listener) = TcpListener::bind("127.0.0.1:0").await else {
            panic!("bind");
        };
        let Ok(address) = listener.local_addr() else {
            panic!("address");
        };
        let port = address.port();
        let accepts = Arc::new(AtomicUsize::new(0));
        let count = accepts.clone();
        tokio::spawn(async move {
            let mut close_first = Some(close_first);
            while let Ok((mut stream, _)) = listener.accept().await {
                if count.fetch_add(1, Ordering::SeqCst) > 0 {
                    continue;
                }
                let info = json!({
                    "server_id": "FAKE", "server_name": "fake", "version": "2.15.2",
                    "go": "go", "host": "127.0.0.1", "port": port, "headers": true,
                    "max_payload": 1_048_576, "proto": 1, "client_id": 1,
                });
                let _ = stream
                    .write_all(format!("INFO {info}\r\n").as_bytes())
                    .await;
                let mut seen = Vec::new();
                let mut buffer = [0u8; 1024];
                while !seen.windows(6).any(|w| w == b"PING\r\n") {
                    match stream.read(&mut buffer).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => seen.extend_from_slice(buffer.get(..n).unwrap_or_default()),
                    }
                }
                let _ = stream.write_all(b"PONG\r\n").await;
                if let Some(close) = close_first.take() {
                    let _ = close.await;
                }
                drop(stream);
            }
        });
        (port, accepts)
    }

    /// How many connections a client makes after its server drops it and the client is
    /// dropped at the `Disconnected` event, as the follower does.
    async fn reconnects_after_drop(
        options: async_nats::ConnectOptions,
        lost: &mut watch::Receiver<bool>,
    ) -> usize {
        let (close_tx, close_rx) = tokio::sync::oneshot::channel();
        let (port, accepts) = fake_nats(close_rx).await;
        let client = timeout(
            Duration::from_secs(5),
            options.connect(format!("nats://127.0.0.1:{port}")),
        )
        .await;
        let Ok(Ok(client)) = client else {
            panic!("the fake server handshake failed");
        };
        let _ = close_tx.send(());
        let disconnected = timeout(Duration::from_secs(5), lost.wait_for(|lost| *lost)).await;
        assert!(disconnected.is_ok(), "no Disconnected event");
        drop(client);
        tokio::time::sleep(Duration::from_millis(1500)).await;
        accepts.load(Ordering::SeqCst).saturating_sub(1)
    }

    fn no_roots() -> rustls::ClientConfig {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let Ok(builder) = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
        else {
            panic!("tls versions");
        };
        builder
            .with_root_certificates(rustls::RootCertStore::empty())
            .with_no_client_auth()
    }

    /// With the platform TLS config, async-nats refuses a server that does not offer TLS.
    #[tokio::test]
    async fn the_nats_client_refuses_a_plaintext_server() {
        let (_close, close_rx) = tokio::sync::oneshot::channel();
        let (port, _) = fake_nats(close_rx).await;
        let (lost_tx, _lost) = watch::channel(false);
        let connected = nats_connect_options(no_roots(), lost_tx)
            .connect(format!("nats://127.0.0.1:{port}"))
            .await;
        assert_eq!(
            connected.err().map(|e| e.kind()),
            Some(async_nats::ConnectErrorKind::Tls)
        );
    }

    /// A NATS client dropped while disconnected stops reconnecting: async-nats's connection
    /// task does not see the drop, so only `max_reconnects` ends it. Without the bound
    /// (async-nats's default) the same scenario keeps reconnecting. The stand-in speaks plain
    /// NATS, so this runs the NATS policy without its TLS config.
    #[tokio::test]
    async fn a_dropped_nats_client_stops_reconnecting() {
        let (lost_tx, mut lost) = watch::channel(false);
        let bounded = reconnects_after_drop(nats_policy(lost_tx), &mut lost).await;
        assert!(
            bounded <= NATS_MAX_RECONNECTS,
            "{bounded} reconnects after the drop"
        );

        let (lost_tx, mut lost) = watch::channel(false);
        let unbounded = async_nats::ConnectOptions::new().event_callback(move |event| {
            if matches!(event, async_nats::Event::Disconnected) {
                lost_tx.send_replace(true);
            }
            std::future::ready(())
        });
        let runaway = reconnects_after_drop(unbounded, &mut lost).await;
        assert!(runaway > 3, "the default keeps reconnecting: {runaway}");
    }

    /// Verifies that the production `profile_nats_policy` emits
    /// `user = "conn-profile:<key>"` with `pass = null` (never `pass = ""`) in the NATS
    /// `CONNECT` JSON.
    #[tokio::test]
    async fn profile_nats_connect_sends_user_without_pass() {
        let Ok(listener) = TcpListener::bind("127.0.0.1:0").await else {
            panic!("bind");
        };
        let Ok(address) = listener.local_addr() else {
            panic!("address");
        };
        let port = address.port();
        let (connect_tx, connect_rx) = tokio::sync::oneshot::channel::<String>();
        tokio::spawn(async move {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let info = json!({
                "server_id": "FAKE", "server_name": "fake", "version": "2.15.2",
                "go": "go", "host": "127.0.0.1", "port": port, "headers": true,
                "max_payload": 1_048_576, "proto": 1, "client_id": 1,
            });
            let _ = stream
                .write_all(format!("INFO {info}\r\n").as_bytes())
                .await;
            let mut seen = Vec::new();
            let mut buffer = [0u8; 2048];
            while !seen.windows(6).any(|w| w == b"PING\r\n") {
                match stream.read(&mut buffer).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => seen.extend_from_slice(buffer.get(..n).unwrap_or_default()),
                }
            }
            let _ = stream.write_all(b"PONG\r\n").await;
            let text = String::from_utf8_lossy(&seen).into_owned();
            let _ = connect_tx.send(text);
        });

        let key: ProfileEventKey = match KEY_A.parse() {
            Ok(key) => key,
            Err(err) => panic!("key: {err}"),
        };
        let (lost_tx, _lost) = watch::channel(false);
        let options = profile_nats_policy(lost_tx, &key);
        let client = timeout(
            Duration::from_secs(5),
            options.connect(format!("nats://127.0.0.1:{port}")),
        )
        .await;
        assert!(client.is_ok_and(|r| r.is_ok()), "connect failed");
        let raw = timeout(Duration::from_secs(5), connect_rx)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default();
        let connect_line = raw
            .lines()
            .find(|line| line.starts_with("CONNECT "))
            .unwrap_or_default();
        let payload: Value =
            serde_json::from_str(connect_line.strip_prefix("CONNECT ").unwrap_or_default())
                .unwrap_or_default();
        assert_eq!(payload["user"], format!("conn-profile:{KEY_A}"));
        assert!(
            payload["pass"].is_null(),
            "expected pass to be null: {payload}"
        );
        assert!(
            payload["auth_token"].is_null(),
            "expected auth_token to be null: {payload}"
        );
    }

    /// Because `PROFILE_NOTICES` uses `ack_policy: none`, a malformed payload must emit
    /// `OrbitRealtimeEvent::ProfileChanged` and keep the existing subscription alive so
    /// subsequent notices still arrive without reconnecting.
    #[tokio::test]
    async fn malformed_profile_notice_invalidates_without_dropping_subscription() {
        let transport = nats_transport(json!("wss://10.44.0.1:4223"));
        let nats = ScriptedNats::default();
        let _events_tx = nats.feed();
        let profile_nats = ScriptedProfileNats::default();
        let profile_tx = profile_nats.feed();
        let client = OrbitTasksClient::new(transport);
        let follower = follow_with_openers(
            &tokio::runtime::Handle::current(),
            client,
            nats.opener(),
            profile_nats.opener(),
            FAST,
        );
        let mut events = follower.subscribe_events();
        follower.set_profile_channel(Some(format!("private-conn-profile.{KEY_A}")));
        wait_status(&follower, TasksLiveStatus::Live).await;
        wait_until("profile NATS opened", || profile_nats.opened().len() == 1).await;

        // Malformed payload emits ProfileChanged and keeps the subscription open.
        let _ = profile_tx.send(Ok(Some(ProfileNoticeDelivery::Malformed)));
        profile_changed(&mut events).await;
        assert_eq!(
            profile_nats.opened().len(),
            1,
            "must not reconnect on malformed payload"
        );

        // Subsequent valid notice arrives on the same subscription.
        let _ = profile_tx.send(Ok(Some(ProfileNoticeDelivery::Updated(
            ProfileUpdatedNotice {
                profile_id: 1,
                version: 10,
            },
        ))));
        profile_changed(&mut events).await;
        assert_eq!(profile_nats.opened().len(), 1);
        drop(follower);
    }
}
