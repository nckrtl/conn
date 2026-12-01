//! The link that wakes the target on a removal. The Gateway's `POST /realtime` picks the
//! transport:
//!
//! - With a `relay_url`, Orbit Relay: NATS over a TLS WebSocket that trusts the lab Orbit CA
//!   only, as `conn-target:{environment}:{generation}` with the service credential, reading
//!   this target's `TARGET_NOTICES` consumer (`orbit_relay::client::RelayClient::revocations`).
//!   A `relay_url` that is not `wss://` is refused, and the link stays down: it never falls
//!   back to Reverb or to a plain socket.
//! - Without one, Reverb: the Pusher protocol over a TLS WebSocket with the same CA, on the
//!   private channel of the current generation, signed through the Gateway's target-only
//!   `/broadcasting/auth`.
//!
//! A notice only restricts access: it fences the named edges provisionally and asks for a
//! probe. It never renews the lease or admits anything. Managed access stays closed while this
//! link is down: a closed link fails closed, and recovery needs the link and a fresh snapshot
//! (the fail-closed reading of the contract's "closed control connection").

use std::{sync::Arc, time::Duration};

use futures_core::future::BoxFuture;
use futures_util::{SinkExt, StreamExt};
use orbit_relay::{
    client::{RelayClient, RevocationSubscription},
    events::AuthorityRevokedNotice,
    ids::EnvironmentId,
};
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};

use super::{
    Shared,
    authority::Notice,
    gateway::{Gateway, connect_tls},
};

/// Wait before reconnecting after the link drops.
const RECONNECT_AFTER: Duration = Duration::from_secs(1);
/// The longest wait for the handshake and the subscription.
const SUBSCRIBE_TIMEOUT: Duration = Duration::from_secs(5);
pub const EVENT: &str = "conn.authority.revoked";

/// Runs the link for the life of the process. `credential` is the target's service
/// credential: the relay password. It is never logged.
pub async fn run(
    shared: Arc<Shared>,
    gateway: Arc<dyn Gateway>,
    tls: Arc<rustls::ClientConfig>,
    generation: u64,
    credential: Arc<str>,
) {
    loop {
        let result = link(&shared, &gateway, &tls, generation, &credential).await;
        shared.set_notice_link(false);
        if let Err(reason) = result {
            eprintln!("conn-server: managed notice link closed: {reason}");
        }
        tokio::time::sleep(RECONNECT_AFTER).await;
    }
}

/// Whether `channel` is a target channel of `generation`.
pub fn is_target_channel(channel: &str, generation: u64) -> bool {
    channel
        .strip_prefix("private-conn-target.")
        .and_then(|rest| rest.rsplit_once('.'))
        .is_some_and(|(target, g)| {
            !target.is_empty()
                && target.bytes().all(|b| b.is_ascii_digit())
                && g == generation.to_string()
        })
}

/// The `data` of a Pusher message: a JSON string, or JSON already.
fn data(message: &Value) -> Option<Value> {
    match message.get("data")? {
        Value::String(text) => serde_json::from_str(text).ok(),
        other => Some(other.clone()),
    }
}

/// The relay URL that `/realtime` names. `None` when it names none (absent or `null`): Reverb
/// then carries the notices. Any other value must be a `wss://` URL with a host, no user
/// info, no query and no fragment; everything else is an error, so the link stays down
/// instead of falling back. async-nats logs its server address with the query, so a token
/// there would leak.
pub fn relay_url(realtime: &Value) -> Result<Option<url::Url>, String> {
    let raw = match realtime.get("relay_url") {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::String(raw)) => raw,
        Some(_) => return Err("relay_url is not text".into()),
    };
    let url = url::Url::parse(raw.trim()).map_err(|_| "relay_url is not a URL".to_owned())?;
    if url.scheme() != "wss" {
        return Err("relay_url must be wss".into());
    }
    if url.host_str().is_none_or(str::is_empty) {
        return Err("relay_url has no host".into());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("relay_url must not carry credentials".into());
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err("relay_url must not carry a query or fragment".into());
    }
    Ok(Some(url))
}

/// How often async-nats may reconnect on its own after a disconnect. The link drops the
/// client at the first `Disconnected`, but async-nats's connection task keeps reconnecting
/// without reading its command channel, so a dropped client cannot stop it: only this bound
/// does. Its count restarts at each successful connect. `0` would mean unlimited.
pub const RELAY_MAX_RECONNECTS: usize = 1;

/// The connect options of the target's relay client: `tls` (the lab CA) for `wss://`, the
/// target's relay user and credential, and `lost` raised when the socket drops or the client
/// closes, so the link fails closed at once instead of waiting for the next pull to time out.
pub fn relay_connect_options(
    tls: &rustls::ClientConfig,
    user: String,
    credential: String,
    lost: watch::Sender<bool>,
) -> async_nats::ConnectOptions {
    async_nats::ConnectOptions::new()
        // async-nats uses this config for `wss://` as given: the lab CA only.
        // async-nats 0.51 still calls `rustls_native_certs::load_native_certs()` first and
        // throws the roots away; only an error from it (a broken `SSL_CERT_FILE` or
        // `SSL_CERT_DIR`) fails the connect, which leaves the link down and retried.
        .tls_client_config(tls.clone())
        .user_and_password(user, credential)
        // Only the URL the Gateway named: a server the broker advertises could be plain `ws://`.
        .ignore_discovered_servers()
        .connection_timeout(SUBSCRIBE_TIMEOUT)
        .max_reconnects(RELAY_MAX_RECONNECTS)
        .name("conn-server")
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

/// The relay user of this target: the Gateway binds it to the serving peer, the credential
/// and the generation.
pub fn relay_user(environment: &EnvironmentId, generation: u64) -> String {
    format!("conn-target:{environment}:{generation}")
}

/// A relay notice as the authority reads it: the same fields as Reverb's
/// `conn.authority.revoked` data.
pub fn notice_from_relay(notice: AuthorityRevokedNotice) -> Notice {
    Notice {
        environment_id: notice.environment_id.as_str().to_owned(),
        generation: notice.generation,
        revision: notice.revision,
        edge_ids: notice.edge_ids,
    }
}

async fn link(
    shared: &Arc<Shared>,
    gateway: &Arc<dyn Gateway>,
    tls: &Arc<rustls::ClientConfig>,
    generation: u64,
    credential: &Arc<str>,
) -> Result<(), String> {
    let realtime = gateway.realtime().await.map_err(|e| e.to_string())?;
    match relay_url(&realtime)? {
        Some(url) => relay_link(shared, &url, tls, generation, credential).await,
        None => reverb_link(shared, gateway, tls, generation, &realtime).await,
    }
}

/// The notices of one relay subscription. Tests feed [`follow`] through it without NATS.
pub trait NoticeSource: Send {
    /// The next notice; `Ok(None)` when the subscription ended.
    fn next_notice(&mut self) -> BoxFuture<'_, Result<Option<AuthorityRevokedNotice>, String>>;
}

impl NoticeSource for RevocationSubscription {
    fn next_notice(&mut self) -> BoxFuture<'_, Result<Option<AuthorityRevokedNotice>, String>> {
        Box::pin(async move {
            self.next()
                .await
                .map(|next| next.map(|(notice, _)| notice))
                .map_err(|e| e.to_string())
        })
    }
}

/// Connects to the relay and follows this target's notices until the link fails.
async fn relay_link(
    shared: &Arc<Shared>,
    url: &url::Url,
    tls: &Arc<rustls::ClientConfig>,
    generation: u64,
    credential: &Arc<str>,
) -> Result<(), String> {
    let environment: EnvironmentId = shared
        .read(|a| a.environment_id().parse())
        .map_err(|_| "the environment ID is not a relay ID".to_owned())?;
    let (lost_tx, lost) = watch::channel(false);
    let options = relay_connect_options(
        tls,
        relay_user(&environment, generation),
        credential.to_string(),
        lost_tx,
    );
    let subscription = tokio::time::timeout(SUBSCRIBE_TIMEOUT, async {
        let client = options
            .connect(url.as_str())
            .await
            .map_err(|e| format!("relay connect: {e}"))?;
        RelayClient::new(client)
            .revocations(&environment, generation)
            .await
            .map_err(|e| format!("relay subscribe: {e}"))
    })
    .await
    .map_err(|_| "relay subscribe timeout".to_owned())??;
    follow(shared, subscription, lost).await
}

/// Raises the link once the subscription is open, applies each notice, and returns when the
/// subscription fails, ends, or the connection drops. The caller lowers the link.
pub async fn follow(
    shared: &Arc<Shared>,
    mut source: impl NoticeSource,
    mut lost: watch::Receiver<bool>,
) -> Result<(), String> {
    if *lost.borrow_and_update() {
        return Err("relay disconnected".into());
    }
    shared.set_notice_link(true);
    loop {
        tokio::select! {
            changed = lost.wait_for(|lost| *lost) => {
                // A dropped sender means the client is gone as well.
                let _ = changed;
                return Err("relay disconnected".into());
            }
            next = source.next_notice() => match next? {
                Some(notice) => shared.notice(&notice_from_relay(notice)),
                None => return Err("relay subscription ended".into()),
            },
        }
    }
}

async fn reverb_link(
    shared: &Arc<Shared>,
    gateway: &Arc<dyn Gateway>,
    tls: &Arc<rustls::ClientConfig>,
    generation: u64,
    realtime: &Value,
) -> Result<(), String> {
    let text = |key: &str| {
        realtime
            .get(key)
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| format!("realtime has no {key}"))
    };
    let (url, key, channel) = (text("url")?, text("key")?, text("channel")?);
    if !is_target_channel(&channel, generation) {
        return Err("realtime named another generation's channel".into());
    }
    let parsed = url::Url::parse(&url).map_err(|e| e.to_string())?;
    if !matches!(parsed.scheme(), "wss" | "https") {
        return Err("realtime must be TLS".into());
    }
    let host = parsed.host_str().ok_or("realtime has no host")?.to_owned();
    let port = parsed.port_or_known_default().unwrap_or(443);
    let path = format!(
        "wss://{host}:{port}{}/app/{key}?protocol=7&client=conn-server&version=1&flash=false",
        parsed.path().trim_end_matches('/')
    );
    let request = path.into_client_request().map_err(|e| e.to_string())?;
    // One deadline for TCP, TLS and the WebSocket handshake: a peer that stalls any of them
    // cannot hold the reconnect loop.
    let (mut socket, _) = tokio::time::timeout(SUBSCRIBE_TIMEOUT, async {
        let stream = connect_tls(&host, port, tls.clone())
            .await
            .map_err(|e| e.to_string())?;
        tokio_tungstenite::client_async(request, stream)
            .await
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|_| "handshake timeout".to_owned())??;

    let next_json = |message: Option<Result<Message, tokio_tungstenite::tungstenite::Error>>| -> Result<Option<Value>, String> {
        match message {
            Some(Ok(Message::Text(text))) => Ok(serde_json::from_str(text.as_str()).ok()),
            Some(Ok(Message::Close(_))) | None => Err("closed".into()),
            Some(Ok(_)) => Ok(None),
            Some(Err(e)) => Err(e.to_string()),
        }
    };
    let subscribe = async {
        let mut activity = 30u64;
        loop {
            let Some(message) = next_json(socket.next().await)? else {
                continue;
            };
            match message.get("event").and_then(Value::as_str) {
                Some("pusher:connection_established") => {
                    let established = data(&message).ok_or("no connection data")?;
                    let socket_id = established
                        .get("socket_id")
                        .and_then(Value::as_str)
                        .ok_or("no socket id")?
                        .to_owned();
                    activity = established
                        .get("activity_timeout")
                        .and_then(Value::as_u64)
                        .unwrap_or(30)
                        .clamp(5, 120);
                    let auth = gateway
                        .broadcasting_auth(socket_id, channel.clone())
                        .await
                        .map_err(|e| e.to_string())?;
                    let auth = auth
                        .get("auth")
                        .and_then(Value::as_str)
                        .ok_or("no channel auth")?
                        .to_owned();
                    let frame = json!({
                        "event": "pusher:subscribe",
                        "data": { "channel": channel, "auth": auth },
                    });
                    socket
                        .send(Message::Text(frame.to_string().into()))
                        .await
                        .map_err(|e| e.to_string())?;
                }
                Some("pusher_internal:subscription_succeeded")
                    if message.get("channel").and_then(Value::as_str) == Some(&channel) =>
                {
                    return Ok::<u64, String>(activity);
                }
                Some("pusher:error") => return Err("reverb refused".to_owned()),
                _ => {}
            }
        }
    };
    let activity = tokio::time::timeout(SUBSCRIBE_TIMEOUT, subscribe)
        .await
        .map_err(|_| "subscribe timeout".to_owned())??;
    shared.set_notice_link(true);

    let mut ping = crate::http::check_every(Duration::from_secs(activity));
    ping.tick().await;
    let mut awaiting_pong = false;
    loop {
        tokio::select! {
            message = socket.next() => {
                let Some(message) = next_json(message)? else { continue };
                match message.get("event").and_then(Value::as_str) {
                    Some(EVENT) if message.get("channel").and_then(Value::as_str) == Some(&channel) => {
                        if let Some(notice) = data(&message).and_then(|d| serde_json::from_value::<Notice>(d).ok()) {
                            shared.notice(&notice);
                        }
                    }
                    Some("pusher:ping") => {
                        let pong = json!({"event": "pusher:pong", "data": {}});
                        socket.send(Message::Text(pong.to_string().into())).await.map_err(|e| e.to_string())?;
                    }
                    Some("pusher:pong") => awaiting_pong = false,
                    Some("pusher:error") => return Err("reverb error".into()),
                    _ => {}
                }
            }
            _ = ping.tick() => {
                if awaiting_pong {
                    return Err("reverb stopped answering".into());
                }
                awaiting_pong = true;
                let frame = json!({"event": "pusher:ping", "data": {}});
                socket.send(Message::Text(frame.to_string().into())).await.map_err(|e| e.to_string())?;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    use tokio::sync::mpsc;

    use super::super::gateway::GatewayError;
    use super::*;

    const ENV: &str = "0b1c2d3e-4f50-4a6b-8c7d-9e0f1a2b3c4d";

    #[test]
    fn channels_of_the_current_generation_only() {
        assert!(is_target_channel("private-conn-target.7.3", 3));
        assert!(!is_target_channel("private-conn-target.7.2", 3));
        assert!(!is_target_channel("private-conn-target..3", 3));
        assert!(!is_target_channel("private-orbit.7.3", 3));
    }

    #[test]
    fn no_relay_url_means_reverb() {
        let reverb = json!({"url": "wss://reverb.lab", "key": "k", "channel": "c"});
        assert_eq!(relay_url(&reverb), Ok(None));
        let null = json!({"url": "wss://reverb.lab", "relay_url": null});
        assert_eq!(relay_url(&null), Ok(None));
    }

    #[test]
    fn a_relay_url_must_be_wss() {
        let url = relay_url(&json!({"relay_url": "wss://10.44.0.2:4223"}));
        assert_eq!(
            url.ok().flatten().map(|u| u.to_string()).as_deref(),
            Some("wss://10.44.0.2:4223/")
        );
        let host = relay_url(&json!({"relay_url": "wss://relay.lab"}));
        assert!(host.is_ok_and(|u| u.is_some()));
        // Present but unusable: an error, never Reverb and never a plain socket.
        for bad in [
            json!("ws://10.44.0.2:4223"),
            json!("nats://10.44.0.2:4222"),
            json!("tls://10.44.0.2:4222"),
            json!("https://10.44.0.2:4223"),
            json!(""),
            json!("   "),
            json!("wss://"),
            json!("not a url"),
            json!("wss://user:secret@10.44.0.2:4223"),
            json!("wss://user@10.44.0.2:4223"),
            // async-nats logs the server address with its query: a token there would leak.
            json!("wss://relay.example.test/?token=secret-sentinel"),
            json!("wss://relay.example.test/?"),
            json!("wss://relay.example.test/#frag"),
            json!("wss://relay.example.test/#token=secret-sentinel"),
            json!(4223),
            json!({"url": "wss://10.44.0.2:4223"}),
            json!(true),
        ] {
            let answer = json!({"url": "wss://reverb.lab", "relay_url": bad.clone()});
            let refused = relay_url(&answer);
            assert!(refused.is_err(), "{bad} was accepted");
            // The reason is logged: it never repeats the URL or its token.
            assert!(
                refused.is_err_and(|reason| !reason.contains("secret-sentinel")),
                "{bad}"
            );
        }
    }

    #[test]
    fn the_relay_user_names_environment_and_generation() {
        let environment: EnvironmentId = ENV.parse().unwrap();
        assert_eq!(relay_user(&environment, 3), format!("conn-target:{ENV}:3"));
    }

    /// The relay notice and the Reverb `conn.authority.revoked` data are the same JSON, and
    /// map to the same authority notice.
    #[test]
    fn relay_notices_map_as_reverb_notices() {
        let wire =
            json!({"environment_id": ENV, "generation": 2, "revision": 7, "edge_ids": [11, 12]});
        let relay: AuthorityRevokedNotice = serde_json::from_value(wire.clone()).unwrap();
        let reverb: Notice = serde_json::from_value(wire).unwrap();
        let mapped = notice_from_relay(relay);
        assert_eq!(mapped, reverb);
        assert_eq!(
            mapped,
            Notice {
                environment_id: ENV.into(),
                generation: 2,
                revision: 7,
                edge_ids: vec![11, 12],
            }
        );
    }

    /// A scripted subscription: each item is what one `next` returns; a closed channel waits
    /// forever, as a quiet subscription does.
    struct Script(mpsc::UnboundedReceiver<Result<Option<AuthorityRevokedNotice>, String>>);

    impl NoticeSource for Script {
        fn next_notice(&mut self) -> BoxFuture<'_, Result<Option<AuthorityRevokedNotice>, String>> {
            Box::pin(async move {
                match self.0.recv().await {
                    Some(item) => item,
                    None => std::future::pending().await,
                }
            })
        }
    }

    fn revoked(revision: u64, edges: Vec<u64>) -> AuthorityRevokedNotice {
        serde_json::from_value(json!({
            "environment_id": ENV, "generation": 1, "revision": revision, "edge_ids": edges,
        }))
        .unwrap()
    }

    fn link_up(shared: &Shared) -> bool {
        shared.read(|a| a.notice_link())
    }

    async fn until(what: &str, check: impl Fn() -> bool) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while !check() {
            assert!(tokio::time::Instant::now() < deadline, "never: {what}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    #[tokio::test]
    async fn follow_raises_the_link_applies_notices_and_fails_on_error() {
        let shared = Shared::new(ENV.into(), 1);
        let (items, source) = mpsc::unbounded_channel();
        let (_lost_tx, lost) = watch::channel(false);
        assert!(!link_up(&shared));
        let task = tokio::spawn({
            let shared = shared.clone();
            async move { follow(&shared, Script(source), lost).await }
        });
        until("link up", || link_up(&shared)).await;
        items.send(Ok(Some(revoked(1, vec![11])))).unwrap();
        until("edge 11 fenced", || shared.read(|a| a.is_fenced(11))).await;
        assert!(!shared.read(|a| a.is_fenced(12)));
        items.send(Err("relay pull refused".into())).unwrap();
        let ended = tokio::time::timeout(Duration::from_secs(3), task).await;
        assert_eq!(
            ended.unwrap().unwrap(),
            Err("relay pull refused".to_owned())
        );
    }

    #[tokio::test]
    async fn follow_ends_when_the_subscription_ends() {
        let shared = Shared::new(ENV.into(), 1);
        let (items, source) = mpsc::unbounded_channel();
        let (_lost_tx, lost) = watch::channel(false);
        items.send(Ok(None)).unwrap();
        let ended = follow(&shared, Script(source), lost).await;
        assert_eq!(ended, Err("relay subscription ended".to_owned()));
    }

    /// Opens `shared` as a probe with a snapshot does (edges 11 and 12, revision 0), and
    /// admits a handler on edge 12. Returns the handler's closed flag.
    fn open_with_handler(shared: &Shared) -> watch::Receiver<bool> {
        use super::super::authority::{AuthorityReply, SnapshotEdge};
        let now = tokio::time::Instant::now();
        let wall = conn_support::time::now_ms();
        shared.with(|a| {
            let probe = a.begin_probe("nonce-1".into(), now, wall).unwrap();
            let reply = AuthorityReply {
                nonce: probe.nonce,
                environment_id: ENV.into(),
                generation: 1,
                head_revision: 0,
                server_time: Some(conn_support::time::iso_from_ms(wall)),
                kind: "snapshot".into(),
                edges: Some(vec![
                    SnapshotEdge {
                        edge_id: 11,
                        consumer_node_id: 111,
                    },
                    SnapshotEdge {
                        edge_id: 12,
                        consumer_node_id: 112,
                    },
                ]),
                revisions: None,
                owed: vec![],
            };
            let effects = a.apply_reply(&reply, now, wall);
            assert!(a.available(now), "the snapshot opens the authority");
            let epoch = a.epoch();
            let far = now + Duration::from_secs(3600);
            let (_, closed) = a.admit(12, 0, far, epoch, None, now, wall).unwrap();
            (closed, effects)
        })
    }

    /// With the link up, an open authority and an admitted handler, a relay notice for another
    /// environment or generation fails everything closed: the authority closes with
    /// `WrongIdentity` and the handler is closed.
    #[tokio::test]
    async fn a_foreign_relay_notice_closes_an_open_authority_and_its_handlers() {
        use super::super::authority::Loss;
        for (environment, generation) in [("another", 1), (ENV, 2)] {
            let shared = Shared::new(ENV.into(), 1);
            let (items, source) = mpsc::unbounded_channel();
            let (_lost_tx, lost) = watch::channel(false);
            let task = tokio::spawn({
                let shared = shared.clone();
                async move { follow(&shared, Script(source), lost).await }
            });
            until("link up", || link_up(&shared)).await;
            let mut closed = open_with_handler(&shared);
            assert!(!*closed.borrow());

            let foreign: AuthorityRevokedNotice = serde_json::from_value(json!({
                "environment_id": environment, "generation": generation,
                "revision": 1, "edge_ids": [11],
            }))
            .unwrap();
            items.send(Ok(Some(foreign))).unwrap();
            let handler_closed =
                tokio::time::timeout(Duration::from_secs(3), closed.wait_for(|c| *c)).await;
            assert!(
                handler_closed.is_ok(),
                "{environment}/{generation}: handler stayed open"
            );
            assert!(!shared.read(|a| a.is_open()));
            assert_eq!(
                shared.read(|a| a.last_loss),
                Some(Loss::WrongIdentity),
                "{environment}/{generation}"
            );
            task.abort();
        }
    }

    /// A NATS server stand-in on loopback for the relay protocol `orbit_relay` speaks: it
    /// answers `relay.open.*` with the consumer name and the first `relay.MSG.NEXT.*` with
    /// `notice`, and never answers later pulls. The first connection lives until `close`
    /// fires; every later connection is closed at once, as a broker that is down. It counts
    /// the connections it accepted.
    async fn fake_relay(
        notice: Option<Value>,
    ) -> (u16, Arc<AtomicUsize>, tokio::sync::oneshot::Sender<()>) {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accepts = Arc::new(AtomicUsize::new(0));
        let (close_tx, close_rx) = tokio::sync::oneshot::channel::<()>();
        let count = accepts.clone();
        tokio::spawn(async move {
            let mut close = Some(close_rx);
            while let Ok((stream, _)) = listener.accept().await {
                if count.fetch_add(1, Ordering::SeqCst) > 0 {
                    continue;
                }
                let Some(mut close) = close.take() else {
                    continue;
                };
                let notice = notice.clone();
                let (read, mut write) = stream.into_split();
                let info = json!({
                    "server_id": "FAKE", "server_name": "fake", "version": "2.15.2",
                    "go": "go", "host": "127.0.0.1", "port": port, "headers": true,
                    "max_payload": 1_048_576, "proto": 1, "client_id": 7,
                });
                let _ = write.write_all(format!("INFO {info}\r\n").as_bytes()).await;
                let mut lines = BufReader::new(read);
                let mut subscriptions = std::collections::HashMap::new();
                let mut pulls = 0;
                loop {
                    let mut line = String::new();
                    let read = tokio::select! {
                        _ = &mut close => break,
                        read = lines.read_line(&mut line) => read,
                    };
                    if !matches!(read, Ok(n) if n > 0) {
                        break;
                    }
                    let parts: Vec<String> = line.split_whitespace().map(str::to_owned).collect();
                    match parts.first().map(String::as_str) {
                        Some("PING") => {
                            let _ = write.write_all(b"PONG\r\n").await;
                        }
                        Some("SUB") if parts.len() >= 3 => {
                            subscriptions.insert(parts[1].clone(), parts[parts.len() - 1].clone());
                        }
                        Some("PUB") if parts.len() == 4 => {
                            let (subject, reply) = (&parts[1], &parts[2]);
                            let len: usize = parts[3].parse().unwrap();
                            let mut payload = vec![0; len + 2];
                            if lines.read_exact(&mut payload).await.is_err() {
                                break;
                            }
                            let answer = if subject.starts_with("relay.open.") {
                                let name = subject.split('.').nth(3).unwrap_or_default();
                                Some(json!({ "name": name }))
                            } else if subject.starts_with("relay.MSG.NEXT.") {
                                pulls += 1;
                                if pulls == 1 { notice.clone() } else { None }
                            } else {
                                None
                            };
                            if let (Some(answer), Some(sid)) = (answer, subscriptions.get(reply)) {
                                let body = answer.to_string();
                                let message =
                                    format!("MSG {reply} {sid} {}\r\n{body}\r\n", body.len());
                                let _ = write.write_all(message.as_bytes()).await;
                            }
                        }
                        _ => {}
                    }
                }
            }
        });
        (port, accepts, close_tx)
    }

    /// No roots: plain `nats://` to the stand-in never uses TLS.
    fn no_roots() -> rustls::ClientConfig {
        rustls::ClientConfig::clone(&untrusting_tls())
    }

    /// The real `RevocationSubscription` over a real async-nats client. Returns the
    /// subscription and the lost flag.
    async fn subscribe_through(
        port: u16,
    ) -> (
        RevocationSubscription,
        watch::Receiver<bool>,
        async_nats::Client,
    ) {
        let environment: EnvironmentId = ENV.parse().unwrap();
        let (lost_tx, lost) = watch::channel(false);
        let client = relay_connect_options(
            &no_roots(),
            relay_user(&environment, 1),
            "conn_ms_secret".into(),
            lost_tx,
        )
        .connect(format!("nats://127.0.0.1:{port}"))
        .await
        .unwrap();
        let subscription = RelayClient::new(client.clone())
            .revocations(&environment, 1)
            .await
            .unwrap();
        (subscription, lost, client)
    }

    /// The real relay stack end to end: a matching notice from `TARGET_NOTICES` fences its
    /// edge.
    #[tokio::test]
    async fn a_relay_notice_through_orbit_relay_fences_its_edge() {
        let notice =
            json!({"environment_id": ENV, "generation": 1, "revision": 1, "edge_ids": [11]});
        let (port, _, _close) = fake_relay(Some(notice)).await;
        let (subscription, lost, _client) = subscribe_through(port).await;
        let shared = Shared::new(ENV.into(), 1);
        let task = tokio::spawn({
            let shared = shared.clone();
            async move { follow(&shared, subscription, lost).await }
        });
        until("edge 11 fenced", || shared.read(|a| a.is_fenced(11))).await;
        assert!(link_up(&shared));
        task.abort();
    }

    /// Transport level: `RevocationSubscription` itself refuses a notice for another
    /// environment, before `Authority::notice` sees it. The link ends with that error; the
    /// open authority is not touched by the notice (no `WrongIdentity`, no fence) and is
    /// closed only by the link going down.
    #[tokio::test]
    async fn orbit_relay_refuses_a_foreign_notice_before_the_authority() {
        use super::super::authority::Loss;
        let foreign =
            json!({"environment_id": "another", "generation": 1, "revision": 1, "edge_ids": [11]});
        let (port, _, _close) = fake_relay(Some(foreign)).await;
        let (subscription, lost, _client) = subscribe_through(port).await;
        let shared = Shared::new(ENV.into(), 1);
        shared.set_notice_link(true);
        let closed = open_with_handler(&shared);
        let ended =
            tokio::time::timeout(Duration::from_secs(5), follow(&shared, subscription, lost))
                .await
                .unwrap();
        let reason = ended.unwrap_err();
        assert!(reason.contains("does not match"), "{reason}");
        assert!(!shared.read(|a| a.is_fenced(11)));
        assert!(
            shared.read(|a| a.is_open()),
            "the notice never reached the authority"
        );
        assert_eq!(shared.read(|a| a.last_loss), None);
        assert!(!*closed.borrow());
        // What `run` does next: the link goes down, and access fails closed.
        shared.set_notice_link(false);
        assert_eq!(shared.read(|a| a.last_loss), Some(Loss::NoticeLinkClosed));
        assert!(*closed.borrow());
    }

    /// How many connections a client makes after its server drops it and the client is
    /// dropped at the `Disconnected` event, as the link does.
    async fn reconnects_after_drop(
        options: async_nats::ConnectOptions,
        lost: &mut watch::Receiver<bool>,
    ) -> usize {
        let (port, accepts, close) = fake_relay(None).await;
        let client = tokio::time::timeout(
            Duration::from_secs(5),
            options.connect(format!("nats://127.0.0.1:{port}")),
        )
        .await
        .unwrap()
        .unwrap();
        let _ = close.send(());
        tokio::time::timeout(Duration::from_secs(5), lost.wait_for(|l| *l))
            .await
            .unwrap()
            .unwrap();
        drop(client);
        tokio::time::sleep(Duration::from_millis(1500)).await;
        accepts.load(Ordering::SeqCst).saturating_sub(1)
    }

    /// A relay client dropped while disconnected stops reconnecting: async-nats's connection
    /// task does not see the drop, so only `max_reconnects` ends it. Without the bound
    /// (async-nats's default) the same scenario keeps reconnecting.
    #[tokio::test]
    async fn a_dropped_relay_client_stops_reconnecting() {
        let (lost_tx, mut lost) = watch::channel(false);
        let options = relay_connect_options(&no_roots(), "u".into(), "p".into(), lost_tx);
        let bounded = reconnects_after_drop(options, &mut lost).await;
        assert!(
            bounded <= RELAY_MAX_RECONNECTS,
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

    #[tokio::test]
    async fn a_dropped_connection_ends_follow_at_once() {
        let shared = Shared::new(ENV.into(), 1);
        let (_items, source) = mpsc::unbounded_channel();
        let (lost_tx, lost) = watch::channel(false);
        let task = tokio::spawn({
            let shared = shared.clone();
            async move { follow(&shared, Script(source), lost).await }
        });
        until("link up", || link_up(&shared)).await;
        // The subscription is quiet; only the disconnect event can end it.
        lost_tx.send_replace(true);
        let ended = tokio::time::timeout(Duration::from_millis(500), task).await;
        assert_eq!(
            ended.unwrap().unwrap(),
            Err("relay disconnected".to_owned())
        );
    }

    #[tokio::test]
    async fn a_connection_lost_before_the_subscription_never_raises_the_link() {
        let shared = Shared::new(ENV.into(), 1);
        let (items, source) = mpsc::unbounded_channel();
        let (_lost_tx, lost) = watch::channel(true);
        items.send(Ok(Some(revoked(1, vec![11])))).unwrap();
        let ended = follow(&shared, Script(source), lost).await;
        assert_eq!(ended, Err("relay disconnected".to_owned()));
        assert!(!link_up(&shared));
        assert!(!shared.read(|a| a.is_fenced(11)));
    }

    /// A Gateway whose `/realtime` answers `realtime`, and that counts Reverb's channel
    /// authorizations.
    struct RealtimeGateway {
        realtime: Value,
        auths: AtomicUsize,
    }

    fn refused() -> BoxFuture<'static, Result<Value, GatewayError>> {
        Box::pin(async {
            Err(GatewayError::Refused {
                status: 404,
                code: "unused".into(),
            })
        })
    }

    impl Gateway for RealtimeGateway {
        fn authority(
            &self,
            _: String,
            _: Option<u64>,
        ) -> BoxFuture<'static, Result<Value, GatewayError>> {
            refused()
        }
        fn introspect(
            &self,
            _: String,
            _: String,
            _: String,
        ) -> BoxFuture<'static, Result<Value, GatewayError>> {
            refused()
        }
        fn ack(&self, _: Value) -> BoxFuture<'static, Result<Value, GatewayError>> {
            refused()
        }
        fn realtime(&self) -> BoxFuture<'static, Result<Value, GatewayError>> {
            let realtime = self.realtime.clone();
            Box::pin(async move { Ok(realtime) })
        }
        fn broadcasting_auth(
            &self,
            _: String,
            _: String,
        ) -> BoxFuture<'static, Result<Value, GatewayError>> {
            self.auths.fetch_add(1, Ordering::SeqCst);
            refused()
        }
        fn attention(&self, _: Value) -> BoxFuture<'static, Result<Value, GatewayError>> {
            refused()
        }
    }

    /// A loopback listener that counts connections and sends `greeting` to each (bytes that
    /// are neither TLS nor a WebSocket), then closes it.
    async fn listener(greeting: &'static [u8]) -> (std::net::SocketAddr, Arc<AtomicUsize>) {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let accepted = Arc::new(AtomicUsize::new(0));
        let count = accepted.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                count.fetch_add(1, Ordering::SeqCst);
                let _ = stream.write_all(greeting).await;
                let _ = stream.shutdown().await;
            }
        });
        (address, accepted)
    }

    /// No roots: every certificate fails, as one outside the lab CA does.
    fn untrusting_tls() -> Arc<rustls::ClientConfig> {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        Arc::new(
            rustls::ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(rustls::RootCertStore::empty())
                .with_no_client_auth(),
        )
    }

    struct Run {
        shared: Arc<Shared>,
        gateway: Arc<RealtimeGateway>,
        task: tokio::task::JoinHandle<()>,
        ups: Arc<Mutex<Vec<bool>>>,
    }

    impl Drop for Run {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    /// Starts [`run`] against `realtime`, and records every value the link takes.
    fn start(realtime: Value) -> Run {
        let shared = Shared::new(ENV.into(), 1);
        let gateway = Arc::new(RealtimeGateway {
            realtime,
            auths: AtomicUsize::new(0),
        });
        let ups = Arc::new(Mutex::new(Vec::new()));
        let mut changes = shared.wait_change();
        tokio::spawn({
            let (shared, ups) = (shared.clone(), ups.clone());
            async move {
                while changes.changed().await.is_ok() {
                    ups.lock().unwrap().push(shared.read(|a| a.notice_link()));
                }
            }
        });
        let task = tokio::spawn(run(
            shared.clone(),
            gateway.clone(),
            untrusting_tls(),
            1,
            Arc::from("conn_ms_secret"),
        ));
        Run {
            shared,
            gateway,
            task,
            ups,
        }
    }

    /// A `ws://` relay is refused before any connection: no relay socket, no Reverb socket,
    /// and the link stays down.
    #[tokio::test]
    async fn a_plaintext_relay_url_fails_closed_without_falling_back() {
        let (relay, relay_hits) = listener(b"INFO {}\r\n").await;
        let (reverb, reverb_hits) = listener(b"").await;
        let run = start(json!({
            "url": format!("wss://127.0.0.1:{}", reverb.port()), "key": "k",
            "channel": "private-conn-target.7.1",
            "relay_url": format!("ws://127.0.0.1:{}", relay.port()),
        }));
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert_eq!(relay_hits.load(Ordering::SeqCst), 0);
        assert_eq!(reverb_hits.load(Ordering::SeqCst), 0);
        assert_eq!(run.gateway.auths.load(Ordering::SeqCst), 0);
        assert!(!link_up(&run.shared));
        assert!(run.ups.lock().unwrap().iter().all(|up| !up));
    }

    /// A `wss://` relay whose TLS fails (here: not TLS at all) keeps the link down and is
    /// retried; Reverb is never tried in its place.
    #[tokio::test]
    async fn a_relay_tls_failure_fails_closed_and_retries_the_relay() {
        let (relay, relay_hits) = listener(b"HTTP/1.1 400 Bad Request\r\n\r\n").await;
        let (reverb, reverb_hits) = listener(b"").await;
        let run = start(json!({
            "url": format!("wss://127.0.0.1:{}", reverb.port()), "key": "k",
            "channel": "private-conn-target.7.1",
            "relay_url": format!("wss://127.0.0.1:{}", relay.port()),
        }));
        until("two relay attempts", || {
            relay_hits.load(Ordering::SeqCst) >= 2
        })
        .await;
        assert_eq!(reverb_hits.load(Ordering::SeqCst), 0);
        assert_eq!(run.gateway.auths.load(Ordering::SeqCst), 0);
        assert!(!link_up(&run.shared));
        assert!(run.ups.lock().unwrap().iter().all(|up| !up));
    }

    /// Without `relay_url` the Reverb link runs as before: it connects to the Reverb URL and
    /// never to the relay.
    #[tokio::test]
    async fn without_a_relay_url_reverb_carries_the_notices() {
        let (relay, relay_hits) = listener(b"").await;
        let (reverb, reverb_hits) = listener(b"").await;
        let run = start(json!({
            "url": format!("wss://127.0.0.1:{}", reverb.port()), "key": "k",
            "channel": "private-conn-target.7.1",
        }));
        until("a Reverb attempt", || {
            reverb_hits.load(Ordering::SeqCst) >= 1
        })
        .await;
        let _ = relay;
        assert_eq!(relay_hits.load(Ordering::SeqCst), 0);
        assert!(!link_up(&run.shared));
    }
}
