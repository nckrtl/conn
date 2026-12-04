//! `conn-server environment link-orbit`: links this environment to a T3 server Orbit lists,
//! without the pairing code leaving this process, as T3's `OrbitEnvironmentLink.ts` does. As
//! its own Node, the server asks the Orbit Gateway (`/api/v1/conn`) for a one-time pairing
//! link, takes the code from it and links with [`PeerLinks`]. The code and the link never
//! reach the result, an error, a log or storage.
//!
//! The same Gateway client serves [`PeerLinks`] on demand: `GET /environments` lists the
//! environments this Node may reach, and `GET /environments/{id}/session` hands out this
//! Node's held session there ([`Gateway::held_session`]). Its bearer stays in memory.
//!
//! Orbit knows callers by their WireGuard address, so the request carries no credential. It
//! goes through `crate::services::http_client` (`laravel::http::client::Client`), which
//! trusts the OS CA store natively via `rustls-platform-verifier` (including Orbit's root CA)
//! and never follows redirects (`Policy::none()`).

use std::{path::Path, sync::Arc, time::Duration};

use conn_source_control::Secret;
use laravel::http::client::Client;
use serde_json::{Value, json};

use crate::{
    peers::{LinkInput, PeerLinkError, PeerLinks},
    services::http_client::{self, HttpRequest, Method},
};

pub const DEFAULT_GATEWAY_URL: &str = "https://gateway.orbit";
const REQUEST_TIMEOUT_SECONDS: u64 = 60;
/// How long a pairing's Operation is followed (`OPERATION_TIMEOUT_MS`).
const OPERATION_TIMEOUT: Duration = Duration::from_secs(60);
const MIN_POLL: Duration = Duration::from_millis(500);
const MAX_POLL: Duration = Duration::from_secs(15);
/// The largest Gateway answer read.
const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

/// `OrbitEnvironmentLinkError`: a code scripts branch on and a message that says what to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OrbitLinkError {
    pub code: &'static str,
    pub message: String,
}

fn link_error(code: &'static str, message: impl Into<String>) -> OrbitLinkError {
    OrbitLinkError {
        code,
        message: message.into(),
    }
}

/// `OrbitGatewayError`: the Gateway's code, or `gateway.unreachable` /
/// `gateway.response_invalid`, and its details. Never the Gateway's body.
#[derive(Clone, Debug)]
pub(crate) struct GatewayError {
    pub(crate) code: String,
    pub(crate) details: Value,
}

fn gateway_error(code: &str) -> GatewayError {
    GatewayError {
        code: code.to_owned(),
        details: json!({}),
    }
}

/// One environment of `GET /environments` (`ConnEnvironment`).
#[derive(Clone, Debug)]
pub(crate) struct OrbitEnvironment {
    pub(crate) environment_id: String,
    pub(crate) label: String,
    pub(crate) url: String,
    /// `registered`, or `session_expired` when the server must register again.
    pub(crate) status: String,
    /// `stopped` when a container Instance sleeps; `None` for a host server.
    pub(crate) power_state: Option<String>,
    pub(crate) admin_session_expires_at: Option<String>,
}

/// This Node's held session on a Conn server (`ConnHeldSession`). The bearer never reaches a
/// log, an error or a file.
#[derive(Clone, Debug)]
pub(crate) struct HeldSession {
    pub(crate) url: String,
    pub(crate) token: Secret,
    pub(crate) expires_at_ms: u64,
}

/// A Gateway transport: `(method, absolute API path)` to `(status, body)`, or `Err` when
/// the Gateway could not be reached.
pub type Transport = Arc<
    dyn Fn(&'static str, String) -> conn_engine::BoxFuture<'static, Result<(u16, String), String>>
        + Send
        + Sync,
>;

/// `OrbitGateway.request` through `laravel::http::client::Client` (trusting OS/Orbit CAs).
pub fn http_transport(gateway_url: &str) -> Transport {
    let base = gateway_url.trim_end_matches('/').to_owned();
    Arc::new(move |method, path| {
        let url = format!("{base}{path}");
        Box::pin(async move {
            let method = Method::from_bytes(method.as_bytes())
                .map_err(|e| format!("Invalid HTTP method: {e}"))?;
            send_json(
                method,
                url,
                None,
                Duration::from_secs(REQUEST_TIMEOUT_SECONDS),
            )
            .await
        })
    })
}

/// Whether answers from `url` may carry bearers: https, or plain http to this machine only.
pub(crate) fn protected_gateway_url(url: &str) -> bool {
    url::Url::parse(url).ok().is_some_and(|u| match u.scheme() {
        "https" => u.host_str().is_some_and(|h| !h.is_empty()),
        "http" => u.host_str().is_some_and(crate::peers::is_loopback_host),
        _ => false,
    })
}

/// The transport for held sessions: `gateway_url` must be protected, requests never go
/// through `HTTP_PROXY`/`ALL_PROXY` (an answer holds a bearer), and `client`, when given, is
/// a managed target's lab-CA client (which bypasses proxies too).
fn held_transport(gateway_url: &str, client: Option<Client>) -> Result<Transport, String> {
    if !protected_gateway_url(gateway_url) {
        return Err(format!(
            "the Orbit Gateway address {gateway_url} is neither https nor this machine"
        ));
    }
    let base = gateway_url.trim_end_matches('/').to_owned();
    Ok(Arc::new(move |method, path| {
        let url = format!("{base}{path}");
        let client = client.clone();
        Box::pin(async move {
            let method = Method::from_bytes(method.as_bytes())
                .map_err(|e| format!("Invalid HTTP method: {e}"))?;
            let request = HttpRequest::new(method, url)
                .header("accept", "application/json")
                .timeout(Duration::from_secs(REQUEST_TIMEOUT_SECONDS))
                .max_response_bytes(MAX_RESPONSE_BYTES)
                .no_proxy();
            let response = match &client {
                Some(client) => http_client::send_with_client(client, request).await,
                None => http_client::send(request).await,
            }
            .map_err(|e| format!("Orbit is not reachable from this machine: {e}"))?;
            if response.truncated {
                return Err("Orbit answered with too much data.".to_owned());
            }
            Ok((response.status, response.text()))
        })
    }))
}

/// Sends one JSON request through `laravel::http::client::Client`, trusting the OS/Orbit CA
/// store natively and capping the response body to [`MAX_RESPONSE_BYTES`].
pub async fn send_json(
    method: Method,
    url: String,
    body: Option<String>,
    timeout: Duration,
) -> Result<(u16, String), String> {
    let mut request = HttpRequest::new(method, url)
        .header("accept", "application/json")
        .timeout(timeout)
        .max_response_bytes(MAX_RESPONSE_BYTES);
    if let Some(body) = body {
        request = request
            .header("content-type", "application/json")
            .body(body.into_bytes());
    }
    let response = http_client::send(request)
        .await
        .map_err(|e| format!("Orbit is not reachable from this machine: {e}"))?;
    if response.truncated {
        return Err("Orbit answered with too much data.".to_owned());
    }
    Ok((response.status, response.text()))
}

/// The Gateway client, as far as links need it (`createOrbitGatewayClient`).
pub(crate) struct Gateway {
    transport: Transport,
}

impl std::fmt::Debug for Gateway {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Gateway").finish_non_exhaustive()
    }
}

impl Gateway {
    pub(crate) fn new(transport: Transport) -> Self {
        Self { transport }
    }

    /// One call: the envelope's `data`, or the Gateway's error.
    async fn call(&self, method: &'static str, path: String) -> Result<Value, GatewayError> {
        let (status, body) = (self.transport)(method, path)
            .await
            .map_err(|_| gateway_error("gateway.unreachable"))?;
        let parsed: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        if !(200..300).contains(&status) {
            let error = &parsed["error"];
            return Err(GatewayError {
                code: error["code"]
                    .as_str()
                    .unwrap_or("gateway.request_failed")
                    .to_owned(),
                details: error
                    .get("details")
                    .filter(|d| d.is_object())
                    .cloned()
                    .unwrap_or_else(|| json!({})),
            });
        }
        match parsed.get("data") {
            Some(data) if parsed.is_object() => Ok(data.clone()),
            _ => Err(gateway_error("gateway.response_invalid")),
        }
    }

    /// Every environment this Node may reach. A row this version cannot read is left out, so
    /// one odd row hides only itself.
    pub(crate) async fn environments(&self) -> Result<Vec<OrbitEnvironment>, GatewayError> {
        let data = self
            .call("GET", "/api/v1/conn/environments".to_owned())
            .await?;
        let Some(rows) = data.as_array() else {
            return Err(gateway_error("gateway.response_invalid"));
        };
        Ok(rows
            .iter()
            .filter_map(|row| {
                let text = |key: &str| row[key].as_str().map(str::to_owned);
                Some(OrbitEnvironment {
                    environment_id: text("environment_id")?,
                    label: text("label")?,
                    url: text("url")?,
                    status: text("status")
                        .filter(|s| s == "registered" || s == "session_expired")?,
                    power_state: text("power_state"),
                    admin_session_expires_at: text("admin_session_expires_at"),
                })
            })
            .collect())
    }

    /// This Node's held session on `environment_id`. Without one the Gateway opens it in an
    /// Operation (202): that is followed, then the session read again.
    pub(crate) async fn held_session(
        &self,
        environment_id: &str,
    ) -> Result<HeldSession, GatewayError> {
        let path = format!(
            "/api/v1/conn/environments/{}/session",
            conn_support::ids::encode_component(environment_id)
        );
        let mut data = self.call("GET", path.clone()).await?;
        // At most two Operations: a session that ended between the two reads opens once more.
        for _ in 0..2 {
            if data["access_token"].is_string() {
                break;
            }
            self.settle(data).await?;
            data = self.call("GET", path.clone()).await?;
        }
        let token_type_ok = data["token_type"]
            .as_str()
            .is_none_or(|t| t.eq_ignore_ascii_case("bearer"));
        match (
            data["environment_id"].as_str(),
            data["url"].as_str(),
            data["access_token"].as_str().and_then(Secret::non_empty),
            data["expires_at"]
                .as_str()
                .and_then(conn_support::time::millis_from_iso)
                .and_then(|ms| u64::try_from(ms).ok()),
        ) {
            (Some(id), Some(url), Some(token), Some(expires_at_ms))
                if id == environment_id && token_type_ok =>
            {
                Ok(HeldSession {
                    url: url.to_owned(),
                    token,
                    expires_at_ms,
                })
            }
            _ => Err(gateway_error("gateway.response_invalid")),
        }
    }

    /// Mints a one-time pairing link, following the Gateway's Operation. Returns the link and
    /// the environment it pairs with.
    async fn pair(&self, environment_id: &str) -> Result<(String, String), GatewayError> {
        let path = format!(
            "/api/v1/conn/environments/{}/pairings",
            conn_support::ids::encode_component(environment_id)
        );
        let mut data = self.call("POST", path.clone()).await?;
        // The Gateway mints the link in an Operation (202). Follow it, then read the link once.
        if !data["pairing_url"].is_string() {
            let operation = self.settle(data).await?;
            let Some(pairing) = operation["result"]["pairing_id"].as_u64() else {
                return Err(gateway_error("gateway.response_invalid"));
            };
            data = self.call("GET", format!("{path}/{pairing}")).await?;
        }
        match (
            data["pairing_url"].as_str(),
            data["pairing"]["environment_id"].as_str(),
            data["pairing"]["expires_at"].as_str(),
        ) {
            (Some(url), Some(environment), Some(_)) => Ok((url.to_owned(), environment.to_owned())),
            _ => Err(gateway_error("gateway.response_invalid")),
        }
    }

    /// Polls an Operation until it ends; returns it when it succeeded.
    async fn settle(&self, started: Value) -> Result<Value, GatewayError> {
        let deadline = tokio::time::Instant::now() + OPERATION_TIMEOUT;
        let mut operation = started;
        loop {
            let (Some(id), Some(status)) = (operation["id"].as_u64(), operation["status"].as_str())
            else {
                return Err(gateway_error("gateway.response_invalid"));
            };
            if status == "succeeded" {
                return Ok(operation);
            }
            if !matches!(status, "queued" | "running" | "waiting") {
                return Err(GatewayError {
                    code: operation["error_code"]
                        .as_str()
                        .unwrap_or("operation.failed")
                        .to_owned(),
                    details: json!({"operation_id": id}),
                });
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Err(GatewayError {
                    code: "operation.timeout".to_owned(),
                    details: json!({"operation_id": id}),
                });
            }
            let asked = operation["poll_after_seconds"]
                .as_f64()
                .filter(|s| s.is_finite() && *s > 0.0)
                .map_or(Duration::ZERO, |s| {
                    Duration::from_secs_f64(s.min(MAX_POLL.as_secs_f64()))
                });
            let wait = asked.clamp(MIN_POLL, MAX_POLL).min(deadline - now);
            tokio::time::sleep(wait).await;
            operation = self.call("GET", format!("/api/v1/operations/{id}")).await?;
        }
    }
}

/// A Gateway failure in words an agent can act on: only codes and our own text, never the
/// Gateway's body (`gatewayFailure`).
fn gateway_failure(error: &GatewayError, environment_id: &str) -> OrbitLinkError {
    match error.code.as_str() {
        "peer.identity_unknown" | "node_access.required" => link_error(
            "node_access_required",
            format!(
                "This machine's Node may not pair with {environment_id}. Give it Node access to the Node that serves it, then try again."
            ),
        ),
        "conn.session_expired" => link_error(
            "session_expired",
            format!(
                "Orbit's session on {environment_id} expired. That server renews it when it registers again (on its next start); try again after that."
            ),
        ),
        "operation.timeout" => {
            let operation = operation_id(error);
            link_error(
                "pairing_pending",
                format!(
                    "Orbit is still minting the pairing for {environment_id} (Operation {operation}). No second pairing was started. Try again in a minute; that starts a new pairing."
                ),
            )
        }
        "gateway.unreachable" => link_error(
            "gateway_unreachable",
            "The Orbit Gateway did not answer. Check this machine's WireGuard link to Orbit.",
        ),
        _ => link_error(
            "pairing_failed",
            format!(
                "Orbit could not pair with {environment_id}. Check that the server runs and is registered with Orbit, then try again."
            ),
        ),
    }
}

/// A failed held-session read in words an agent can act on: only codes and our own text, never
/// the Gateway's body or a bearer.
pub(crate) fn session_failure(error: &GatewayError, environment_id: &str) -> PeerLinkError {
    let fail = |reason, message: String| PeerLinkError::new(reason, message);
    match error.code.as_str() {
        "peer.identity_unknown" | "node_access.required" => fail(
            "node_access",
            format!(
                "This machine's Orbit Node has no node access to the Node that serves {environment_id}. Give it node access in Orbit, then try again."
            ),
        ),
        "conn.environment_asleep" => fail(
            "orbit",
            format!(
                "The Orbit Instance that serves {environment_id} is asleep, and this Node holds no session there. Wake the Instance, then try again."
            ),
        ),
        "conn.session_expired" => fail(
            "orbit",
            format!(
                "Orbit's admin session on {environment_id} expired. That server renews it when it registers with Orbit again (on its next start); try again after that."
            ),
        ),
        "conn.environment_not_instance" => fail(
            "orbit",
            format!(
                "The Orbit Gateway hands out sessions only for container Instances, and {environment_id} is a host server. Update the Orbit Gateway, then try again."
            ),
        ),
        "instance.removal_conflict" => fail(
            "orbit",
            format!("Orbit is removing the Instance that serves {environment_id}."),
        ),
        "operation.timeout" => fail(
            "orbit",
            format!(
                "Orbit is still opening a session on {environment_id} (Operation {}). Try again in a minute.",
                operation_id(error)
            ),
        ),
        "gateway.unreachable" => fail(
            "orbit",
            "The Orbit Gateway did not answer. Check this machine's WireGuard link to Orbit."
                .to_owned(),
        ),
        code if code == "resource.not_found" || code.ends_with(".not_found") => fail(
            "unknown_link",
            format!(
                "Neither a link here nor Orbit knows {environment_id}. Use conn_environment_links to list the environments this machine reaches."
            ),
        ),
        // The Gateway's own code is not shown: an unknown one is text from outside.
        _ => fail(
            "orbit",
            format!(
                "Orbit could not open a session for {environment_id}. Check that the server runs and is registered with Orbit, then try again."
            ),
        ),
    }
}

/// The Operation an error names: a whole number, else `unknown`. Never other text from outside.
fn operation_id(error: &GatewayError) -> String {
    error.details["operation_id"]
        .as_u64()
        .map_or_else(|| "unknown".to_owned(), |id| id.to_string())
}

/// The Orbit Gateway as this server's [`PeerLinks`] uses it.
#[derive(Debug)]
pub struct OrbitAccess {
    pub(crate) gateway: Gateway,
    /// Orbit is known to serve this server from the start: `ORBIT_GATEWAY_URL`, the state
    /// file `environment link-orbit` writes, managed provisioning, or a test. Otherwise Orbit
    /// counts once it has registered this server (a live "Orbit Gateway" session).
    pub(crate) configured: bool,
}

impl OrbitAccess {
    /// Orbit through `transport`, on from the start.
    pub fn with_transport(transport: Transport) -> Self {
        Self {
            gateway: Gateway::new(transport),
            configured: true,
        }
    }

    /// The Gateway of the server in `state_dir`. A managed target keeps its provisioned
    /// address and trusts only its lab CA, whatever else is set; it fails closed when that
    /// client cannot be built. Otherwise the override, else the address
    /// `environment link-orbit` saved, else `https://gateway.orbit`. Each must be https (plain
    /// http only to this machine). Blocking: it reads a state file.
    pub fn for_server(
        state_dir: &Path,
        managed: Option<(String, Vec<u8>)>,
    ) -> Result<Self, String> {
        if let Some((url, ca_pem)) = managed {
            let client = http_client::client_with_certs_only(
                &ca_pem,
                Duration::from_secs(REQUEST_TIMEOUT_SECONDS),
            )
            .map_err(|e| format!("the managed Orbit CA: {e}"))?;
            return Ok(Self {
                gateway: Gateway::new(held_transport(&url, Some(client))?),
                configured: true,
            });
        }
        let configured = crate::thread_push::configured_gateway(state_dir);
        let url = configured
            .clone()
            .unwrap_or_else(|| DEFAULT_GATEWAY_URL.to_owned());
        Ok(Self {
            gateway: Gateway::new(held_transport(&url, None)?),
            configured: configured.is_some(),
        })
    }
}

/// `linkFailure`: a refusal from the link itself.
fn peer_failure(error: PeerLinkError) -> OrbitLinkError {
    match error.reason {
        "peer_disabled" => link_error(
            "target_links_off",
            "Linked environments is off on that server. Turn on linkedEnvironmentsEnabled in its settings (Settings → Labs), then try again.",
        ),
        "disabled" => link_error("links_off", error.message),
        // PeerLinks' own text: it names addresses and reasons, never the code.
        _ => link_error("link_failed", error.message),
    }
}

/// The one-time code in a `…/pair#token=<code>` link.
fn pairing_code(pairing_url: &str) -> Option<String> {
    let (before, fragment) = pairing_url.split_once('#')?;
    if !(before.starts_with("http://") || before.starts_with("https://")) {
        return None;
    }
    fragment
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(key, _)| *key == "token")
        .map(|(_, value)| value.trim().to_owned())
        .filter(|code| !code.is_empty())
}

/// `OrbitEnvironmentLink.link`: the link's `PeerLink` on success.
pub async fn link(
    links: &Arc<PeerLinks>,
    transport: Transport,
    environment_id: &str,
    access: &str,
) -> Result<Value, OrbitLinkError> {
    if !links.enabled() {
        return Err(link_error("links_off", conn_mcp::LINKS_OFF_HERE));
    }
    let gateway = Gateway { transport };
    let environments = gateway
        .environments()
        .await
        .map_err(|e| gateway_failure(&e, environment_id))?;
    let Some(environment) = environments
        .into_iter()
        .find(|e| e.environment_id == environment_id)
    else {
        return Err(link_error(
            "environment_not_found",
            format!(
                "Orbit lists no environment {environment_id}. Use an environment_id from conn-environment-list."
            ),
        ));
    };
    if environment.status == "session_expired" {
        return Err(gateway_failure(
            &gateway_error("conn.session_expired"),
            environment_id,
        ));
    }
    // One pairing per call: `pair` follows the Operation it starts and never starts another.
    let (pairing_url, paired) = gateway
        .pair(&environment.environment_id)
        .await
        .map_err(|e| gateway_failure(&e, environment_id))?;
    let code = pairing_code(&pairing_url).filter(|_| paired == environment.environment_id);
    let Some(code) = code else {
        return Err(link_error(
            "pairing_failed",
            "Orbit returned a pairing link this version cannot use. Update Orbit, then try again.",
        ));
    };
    // Only an address that proves to be this environment receives the code.
    links
        .link(LinkInput {
            url: environment.url,
            alternate_urls: None,
            pairing_code: code.clone(),
            access: access.to_owned(),
            expected_environment_id: Some(environment.environment_id),
            expected_label: Some(environment.label),
        })
        .await
        .map_err(|error| {
            // A peer's refusal may quote what it was sent: the code never leaves this process.
            let mut failure = peer_failure(error);
            failure.message = failure.message.replace(&code, "<pairing code>");
            failure
        })
}

/// The engine of a CLI run: links live in files, so the command needs no engine. A link never
/// records a card from the command line.
struct NoEngine;

impl conn_engine::Engine for NoEngine {
    fn dispatch(
        &self,
        _command: conn_contract::Command,
    ) -> conn_engine::BoxFuture<
        '_,
        Result<
            conn_contract::DispatchCommandResult,
            conn_engine::EngineError<conn_contract::DispatchCommandError>,
        >,
    > {
        Box::pin(std::future::ready(Err(conn_engine::EngineError::Internal(
            "no engine on the command line".into(),
        ))))
    }

    fn subscribe_shell(
        &self,
        _input: conn_contract::SubscribeShellInput,
    ) -> conn_engine::BoxFuture<
        '_,
        Result<
            conn_engine::Subscription<
                conn_contract::ShellStreamItem,
                conn_contract::GetShellSnapshotError,
            >,
            conn_engine::EngineError<conn_contract::GetShellSnapshotError>,
        >,
    > {
        Box::pin(std::future::ready(Err(conn_engine::EngineError::Internal(
            "no engine on the command line".into(),
        ))))
    }

    fn subscribe_thread(
        &self,
        _input: conn_contract::SubscribeThreadInput,
    ) -> conn_engine::BoxFuture<
        '_,
        Result<
            conn_engine::Subscription<
                conn_contract::ThreadStreamItem,
                conn_contract::GetThreadProjectionError,
            >,
            conn_engine::EngineError<conn_contract::GetThreadProjectionError>,
        >,
    > {
        Box::pin(std::future::ready(Err(conn_engine::EngineError::Internal(
            "no engine on the command line".into(),
        ))))
    }
}

/// `t3 environment link-orbit`: links from the state folder, whether or not its server runs.
/// Runs directly inside the booted Laravel console command context.
pub async fn link_from_state_dir(
    state_dir: &std::path::Path,
    environment_id: &str,
    access: &str,
    gateway_url: &str,
) -> Result<Value, OrbitLinkError> {
    let environment = crate::environment::Environment::load(
        state_dir,
        None,
        state_dir.to_owned(),
        crate::restart::Restart::default(),
    )
    .map_err(|error| {
        link_error(
            "state_unreadable",
            format!("could not read {}: {error}", state_dir.display()),
        )
    })?;
    let links = PeerLinks::new(Arc::new(environment), Arc::new(NoEngine));
    link(&links, http_transport(gateway_url), environment_id, access).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_code_comes_from_the_fragment() {
        assert_eq!(
            pairing_code("https://h.test/pair#token=ABC"),
            Some("ABC".into())
        );
        assert_eq!(
            pairing_code("http://h.test/pair#x=1&token= C "),
            Some("C".into())
        );
        assert_eq!(pairing_code("https://h.test/pair?token=ABC"), None);
        assert_eq!(pairing_code("https://h.test/pair#token="), None);
        assert_eq!(pairing_code("pair#token=ABC"), None);
    }

    #[test]
    fn gateway_codes_become_link_codes() {
        let code = |c: &str| gateway_failure(&gateway_error(c), "env").code;
        assert_eq!(code("node_access.required"), "node_access_required");
        assert_eq!(code("peer.identity_unknown"), "node_access_required");
        assert_eq!(code("conn.session_expired"), "session_expired");
        assert_eq!(code("gateway.unreachable"), "gateway_unreachable");
        assert_eq!(code("conn.request_refused"), "pairing_failed");
        let pending = gateway_failure(
            &GatewayError {
                code: "operation.timeout".into(),
                details: json!({"operation_id": 7}),
            },
            "env",
        );
        assert_eq!(pending.code, "pairing_pending");
        assert!(pending.message.contains("Operation 7"));
    }

    /// A held session's bearer comes back from the Gateway: only https carries it, or plain
    /// http to this machine (for tests).
    #[test]
    fn held_sessions_come_only_over_protected_addresses() {
        for good in [
            "https://gateway.orbit",
            "https://gateway.orbit/",
            "http://127.0.0.1:8080",
            "http://localhost:8080",
            "http://[::1]:8080",
        ] {
            assert!(protected_gateway_url(good), "{good}");
            assert!(held_transport(good, None).is_ok(), "{good}");
        }
        for bad in [
            "http://gateway.orbit",
            "http://10.44.0.1",
            "http://192.168.1.5:8080",
            "ftp://gateway.orbit",
            "gateway.orbit",
            "https://",
        ] {
            assert!(!protected_gateway_url(bad), "{bad}");
            assert!(held_transport(bad, None).is_err(), "{bad}");
        }
    }

    /// A state file naming a plain-http Gateway turns Orbit off for peer links, never on.
    #[test]
    fn a_plain_http_gateway_is_refused() {
        let dir = std::env::temp_dir().join(format!("conn-orbit-http-{}", conn_support::uuid_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(crate::thread_push::GATEWAY_FILE),
            "http://gateway.example\n",
        )
        .unwrap();
        let refused = OrbitAccess::for_server(&dir, None).unwrap_err();
        assert!(refused.contains("neither https"), "{refused}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A managed target keeps its provisioned Gateway and CA ahead of the state file, and a CA
    /// that cannot be read turns Orbit off rather than trusting the system's roots.
    #[test]
    fn a_managed_gateway_fails_closed_on_its_ca() {
        let dir =
            std::env::temp_dir().join(format!("conn-orbit-managed-{}", conn_support::uuid_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join(crate::thread_push::GATEWAY_FILE),
            "https://elsewhere.example\n",
        )
        .unwrap();
        let refused = OrbitAccess::for_server(
            &dir,
            Some((
                "https://gateway.orbit".into(),
                b"not a certificate".to_vec(),
            )),
        )
        .unwrap_err();
        assert!(refused.contains("managed Orbit CA"), "{refused}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn pairing_and_held_session_poll_the_core_operation_after_acceptance() {
        use laravel::http::client::{fake, response, sequence};

        const BASE: &str = "https://gateway.orbit";
        const PAIRINGS: &str = "https://gateway.orbit/api/v1/conn/environments/env-1/pairings";
        const SESSION: &str = "https://gateway.orbit/api/v1/conn/environments/env-1/session";
        const OPERATION: &str = "https://gateway.orbit/api/v1/operations/7";
        let app = laravel::Application::configure()
            .replace_env(laravel::config::Env::default())
            .create();
        app.scope(async || {
            let accepted = || {
                response()
                    .status(202)
                    .json(json!({"data": {"id": 7, "status": "queued"}}))
            };
            let expires_at = "2026-12-10T00:00:00Z";
            let http = fake()
                .with(PAIRINGS, accepted())
                .with(
                    &format!("{PAIRINGS}/9"),
                    json!({"data": {
                        "pairing_url": "https://box.orbit/pair#token=test",
                        "pairing": {"environment_id": "env-1", "expires_at": expires_at}
                    }}),
                )
                .with(
                    SESSION,
                    sequence().push(accepted()).push(json!({"data": {
                        "environment_id": "env-1", "url": "https://box.orbit",
                        "access_token": "test", "expires_at": expires_at
                    }})),
                )
                .with(
                    OPERATION,
                    json!({"data": {
                        "id": 7, "status": "succeeded", "result": {"pairing_id": 9}
                    }}),
                )
                .prevent_stray_requests();

            Gateway::new(http_transport(BASE))
                .pair("env-1")
                .await
                .unwrap();
            Gateway::new(held_transport(BASE, None).unwrap())
                .held_session("env-1")
                .await
                .unwrap();
            let requests = http.sent();
            let routes: Vec<_> = requests
                .iter()
                .map(|r| (r.method().as_str(), r.url()))
                .collect();
            assert_eq!(
                routes,
                [
                    ("POST", PAIRINGS),
                    ("GET", OPERATION),
                    ("GET", &format!("{PAIRINGS}/9")),
                    ("GET", SESSION),
                    ("GET", OPERATION),
                    ("GET", SESSION),
                ]
            );
        })
        .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn http_transport_talks_json_through_laravel_http_client() {
        let app = laravel::Application::configure()
            .replace_env(laravel::config::Env::default())
            .create();
        let (status, body) = app
            .scope(async || {
                let http = laravel::http::client::fake()
                    .with(
                        "gateway.orbit/api/v1/conn/environments",
                        json!({"data": [{"environment_id": "env-1", "label": "Box", "url": "https://box.orbit", "status": "registered"}]}),
                    )
                    .prevent_stray_requests();
                let transport = http_transport("https://gateway.orbit/");
                let answer = transport("GET", "/api/v1/conn/environments".to_owned())
                    .await
                    .expect("faked transport call");
                http.assert_sent(|request| {
                    request.url() == "https://gateway.orbit/api/v1/conn/environments"
                        && request.has_header("accept", "application/json")
                });
                answer
            })
            .await;
        assert_eq!(status, 200, "gateway status");
        let parsed: Value = serde_json::from_str(&body).expect("valid json");
        assert_eq!(parsed["data"][0]["environment_id"], "env-1");
    }
}
