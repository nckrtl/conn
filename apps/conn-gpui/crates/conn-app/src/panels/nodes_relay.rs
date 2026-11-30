//! One explicit desktop selection, owned by a mounted Orbit Panel WebBridge.
use std::{
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex},
    time::Duration,
};

use futures::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::{
    sync::oneshot,
    time::{Instant, sleep_until, timeout},
};
use tokio_tungstenite::{
    Connector, connect_async_tls_with_config,
    tungstenite::{Message, client::IntoClientRequest, protocol::WebSocketConfig},
};
use uuid::Uuid;

const ENDPOINT: &str = "wss://panel-dev.orbit-panel.test:5173/__conn/nodes-v1";
const LEASE: Duration = Duration::from_secs(8);
const PAIRING: Duration = Duration::from_secs(120);

#[derive(Clone, Default, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
enum Phase {
    #[default]
    Detached,
    AwaitingBrowser,
    Connecting,
    Offered,
    Ready,
}

#[derive(Clone, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Status {
    state: Phase,
    selection_id: Option<Uuid>,
    browser: Option<Uuid>,
    desktop: Option<Uuid>,
    reason: Option<&'static str>,
    receipt: Option<Value>,
}

#[derive(Default)]
struct State {
    gesture: Option<Instant>,
    status: Status,
    stop: Option<oneshot::Sender<()>>,
}

#[derive(Clone, Default)]
pub(super) struct Relay(Arc<Mutex<State>>);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Selection {
    project_id: u64,
    instance_id: u64,
    browser_id: Option<Uuid>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Pair {
    selection_id: Uuid,
    browser_id: Uuid,
}

type Rejection = (u16, &'static str);
type ReadFuture = Pin<Box<dyn Future<Output = (Value, Value)> + Send>>;

impl Relay {
    pub(super) fn user_input(&self) {
        self.0.lock().unwrap().gesture = Some(Instant::now());
    }

    pub(super) fn status(&self) -> Status {
        self.0.lock().unwrap().status.clone()
    }

    pub(super) fn revoke(&self, reason: &'static str) {
        let mut state = self.0.lock().unwrap();
        state.gesture = None;
        state.stop.take();
        state.status = Status {
            reason: Some(reason),
            ..Status::default()
        };
    }

    pub(super) fn command(
        &self,
        path: &str,
        body: &[u8],
        origin: &str,
    ) -> Result<Status, Rejection> {
        let mut state = self.0.lock().unwrap();
        match path {
            "/api/desktop-nodes/detach" => {
                if serde_json::from_slice::<Value>(body).ok() != Some(json!({})) {
                    return Err((400, "Expected an empty object"));
                }
                state.gesture = None;
                state.stop.take();
                state.status = Status {
                    reason: Some("Detached"),
                    ..Status::default()
                };
            }
            "/api/desktop-nodes/select" => {
                let input: Selection =
                    serde_json::from_slice(body).map_err(|_| (400, "Invalid target selection"))?;
                if !state
                    .gesture
                    .take()
                    .is_some_and(|t| t.elapsed() < Duration::from_secs(5))
                {
                    return Err((403, "Select a target in the Orbit Panel"));
                }
                state.stop.take();
                state.status = Status::default();
                if (input.project_id, input.instance_id) != (89, 4197) {
                    return Err((400, "Unsupported target"));
                }
                let selection = Uuid::new_v4();
                state.status = Status {
                    state: Phase::AwaitingBrowser,
                    selection_id: Some(selection),
                    ..Status::default()
                };
                if let Some(browser) = input.browser_id {
                    self.start(&mut state, selection, browser, origin);
                }
            }
            "/api/desktop-nodes/pair" => {
                let pair: Pair =
                    serde_json::from_slice(body).map_err(|_| (400, "Invalid browser pairing"))?;
                if state.status.state != Phase::AwaitingBrowser
                    || state.status.selection_id != Some(pair.selection_id)
                {
                    return Err((409, "Selection expired or already paired"));
                }
                self.start(&mut state, pair.selection_id, pair.browser_id, origin);
            }
            _ => return Err((404, "Unknown Nodes relay control")),
        }
        Ok(state.status.clone())
    }

    fn start(&self, state: &mut State, selection: Uuid, browser: Uuid, origin: &str) {
        let (stop, cancelled) = oneshot::channel();
        state.stop = Some(stop);
        state.status.state = Phase::Connecting;
        state.status.browser = Some(browser);
        let relay = self.clone();
        let origin = origin.to_owned();
        tokio::spawn(async move {
            let reason = session(&relay, selection, browser, &origin, cancelled)
                .await
                .err()
                .unwrap_or("Detached");
            relay.update(selection, |s| {
                *s = Status {
                    reason: Some(reason),
                    ..Status::default()
                }
            });
        });
    }

    fn update(&self, id: Uuid, f: impl FnOnce(&mut Status)) -> bool {
        let mut state = self.0.lock().unwrap();
        if state.status.selection_id != Some(id) {
            return false;
        }
        f(&mut state.status);
        true
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
enum Incoming {
    Hello { id: Uuid },
    Ready {},
    Read { id: Uuid },
    Ping {},
}

async fn session(
    relay: &Relay,
    selection: Uuid,
    browser: Uuid,
    origin: &str,
    mut stop: oneshot::Receiver<()>,
) -> Result<(), &'static str> {
    let mut request = ENDPOINT
        .into_client_request()
        .map_err(|_| "Invalid relay endpoint")?;
    // The broker binds its desktop role to this actual, ephemeral native WebBridge origin.
    request.headers_mut().insert(
        "Origin",
        origin.parse().map_err(|_| "Invalid bridge origin")?,
    );
    let tls = conn_desktop::orbit::gateway::platform_tls_config()
        .map_err(|_| "Desktop TLS unavailable")?;
    let config = WebSocketConfig::default()
        .max_message_size(Some(512))
        .max_frame_size(Some(512));
    let connect = connect_async_tls_with_config(
        request,
        Some(config),
        false,
        Some(Connector::Rustls(Arc::new(tls))),
    );
    let (mut socket, _) = tokio::select! {
        biased;
        _ = &mut stop => return Ok(()),
        result = timeout(Duration::from_secs(15), connect) => result.map_err(|_| "Connection timed out")?.map_err(|_| "Desktop connection failed")?,
    };
    let mut phase = Phase::Connecting;
    let mut deadline = Instant::now() + PAIRING;
    let mut read: Option<ReadFuture> = None;
    loop {
        let outgoing = tokio::select! {
            biased;
            _ = &mut stop => {
                let _ = timeout(Duration::from_secs(1),socket.send(Message::text(r#"{"type":"detach"}"#))).await;
                return Ok(());
            }
            _ = sleep_until(deadline) => return Err("Session expired"),
            frame = socket.next() => {
                if Instant::now() >= deadline { return Err("Session expired"); }
                let text = match frame {
                    Some(Ok(Message::Text(text))) => text,
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => continue,
                    Some(Ok(Message::Close(Some(frame)))) => return Err(match u16::from(frame.code) {
                        4003 => "Wrong session", 4004 => "Unknown browser", 4008 => "Heartbeat expired",
                        4009 => "Browser already paired", 4010 => "Pairing timed out", _ => "Browser disconnected",
                    }),
                    _ => return Err("Browser disconnected"),
                };
                match serde_json::from_str::<Incoming>(&text).map_err(|_| "Invalid relay message")? {
                    Incoming::Hello {id} if phase == Phase::Connecting => {
                        phase = Phase::Offered;
                        if !relay.update(selection, |s| { s.state = Phase::Offered; s.desktop = Some(id); }) { return Ok(()); }
                        Some(json!({"type":"offer","browser":browser}))
                    }
                    Incoming::Ready {} if phase == Phase::Offered => {
                        phase = Phase::Ready;
                        deadline = Instant::now()+LEASE;
                        if !relay.update(selection, |s| s.state = Phase::Ready) {return Ok(());}
                        None
                    }
                    Incoming::Ping {} if phase == Phase::Ready => {
                        deadline = Instant::now()+LEASE;
                        Some(json!({"type":"pong"}))
                    }
                    Incoming::Read {id} if phase == Phase::Ready && read.is_none() => {
                        if !relay.update(selection, |s| s.receipt = None) {return Ok(());}
                        read = Some(Box::pin(read_nodes(id))); None
                    }
                    _ => return Err("Invalid relay sequence"),
                }
            }
            (reply, receipt) = async { read.as_mut().expect("guarded").await }, if read.is_some() => {
                if Instant::now() >= deadline { return Err("Session expired"); }
                if !relay.update(selection, |s| s.receipt = Some(receipt)) { return Ok(()); }
                read = None;
                Some(reply)
            }
        };
        if let Some(msg) = outgoing {
            tokio::select! {
                biased;
                _ = &mut stop => return Ok(()),
                result = tokio::time::timeout_at(deadline, socket.send(Message::text(msg.to_string()))) =>
                    result.map_err(|_| "Session expired")?.map_err(|_| "Browser disconnected")?,
            }
        }
    }
}

#[derive(Serialize)]
struct Row {
    name: String,
    state: String,
}

fn display_rows(body: &str) -> Option<Vec<Row>> {
    let value: Value = serde_json::from_str(body).ok()?;
    let rows = value.get("data")?.as_array()?;
    if rows.len() > 2048 {
        return None;
    }
    rows.iter()
        .map(|node| {
            let name = node["name"].as_str()?;
            let state = node["agent"]["state"]
                .as_str()
                .or_else(|| node["status"].as_str())?;
            if [name, state]
                .iter()
                .any(|v| v.is_empty() || v.encode_utf16().count() > 256)
            {
                return None;
            }
            Some(Row {
                name: name.to_owned(),
                state: state.to_owned(),
            })
        })
        .collect()
}

async fn read_nodes(id: Uuid) -> (Value, Value) {
    let request = conn_api_client::ApiRequest {
        method: "GET".into(),
        url: "https://gateway.orbit/api/v1/nodes".into(),
        headers: vec![conn_api_client::ApiHeader::new(
            "Accept",
            "application/json",
        )],
        body: None,
        timeout_ms: Some(15_000),
    };
    let result = conn_api_client::send_without_redirects(&request).await;
    if result.status == 200
        && result.error.is_none()
        && !result.truncated
        && let Some(rows) = display_rows(&result.body)
    {
        let payload = serde_json::to_vec(&(id, &rows)).expect("serializable display fields");
        let digest = format!("{:x}", Sha256::digest(payload));
        return (
            json!({"type":"result","id":id,"rows":rows}),
            json!({"id":id,"count":rows.len(),"digest":digest}),
        );
    }
    let code = if matches!(result.status, 401 | 403) {
        "denied"
    } else {
        "read_failed"
    };
    (
        json!({"type":"error","id":id,"code":code}),
        json!({"id":id,"code":code}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nodes_relay_selection_consumes_input_and_revocation_invalidates_pending_pair() {
        let relay = Relay::default();
        let select = "/api/desktop-nodes/select";
        let target = br#"{"projectId":89,"instanceId":4197}"#;
        let origin = "http://127.0.0.1:12345";
        assert_eq!(relay.command(select, target, origin).err().unwrap().0, 403);
        relay.user_input();
        let first = relay.command(select, target, origin).unwrap();
        assert!(first.state == Phase::AwaitingBrowser);
        assert_eq!(relay.command(select, target, origin).err().unwrap().0, 403);
        relay.user_input();
        let second = relay.command(select, target, origin).unwrap();
        assert_ne!(first.selection_id, second.selection_id);
        let pair = |selection| {
            serde_json::to_vec(&json!({"selectionId":selection,"browserId":Uuid::new_v4()}))
                .unwrap()
        };
        let stale = relay.command("/api/desktop-nodes/pair", &pair(first.selection_id), origin);
        assert_eq!(stale.err().unwrap().0, 409);
        relay.revoke("Panel context changed");
        assert!(!relay.update(second.selection_id.unwrap(), |s| s.state = Phase::Ready));
        assert_eq!(
            relay
                .command(
                    "/api/desktop-nodes/pair",
                    &pair(second.selection_id),
                    origin
                )
                .err()
                .unwrap()
                .0,
            409
        );
        assert!(relay.status().state == Phase::Detached);
        for bad in [
            br#"{"projectId":89,"instanceId":4198}"#.as_slice(),
            br#"{"projectId":89,"instanceId":4197,"url":"https://other.invalid"}"#.as_slice(),
        ] {
            relay.user_input();
            assert_eq!(relay.command(select, bad, origin).err().unwrap().0, 400);
        }
    }

    #[test]
    fn nodes_relay_projects_only_the_ordered_display_fields() {
        let rows = display_rows(r#"{"data":[{"name":"b","agent":{"state":"active"},"unrelated":42},{"name":"a","status":"offline"}]}"#).unwrap();
        assert_eq!(
            serde_json::to_string(&rows).unwrap(),
            r#"[{"name":"b","state":"active"},{"name":"a","state":"offline"}]"#
        );
        assert!(display_rows(r#"{"data":[{"name":"missing state"}]}"#).is_none());
        assert!(display_rows(r#"{"data":[]}"#).unwrap().is_empty());
    }
}
