//! Links from this environment to others (peers), and the calls agents make through them.
//! Reference: `apps/server/src/peer/PeerLinks.ts`, `PeerMcpClient.ts` and
//! `PeerLinkRequests.ts`.
//!
//! Linking signs this environment in to the peer's `/mcp` as an outside agent with a pairing
//! code from the peer: MCP OAuth (register, a `pairing-code` decision, the code exchange),
//! without a browser. The peer's token goes to the T3 secret store (`peer-link-<hex>`); the
//! rest of each link to `peer-links.json` (0600), at most [`MAX_LINKS`]. A forwarded tool call
//! opens one MCP session per peer and address and reuses it (at most [`MAX_SESSIONS`]).
//!
//! Requests go out through `crate::services::http_client` (`laravel::http::client::Client`),
//! sharing a connection pool across peer MCP calls while never following redirects
//! (`Policy::none()`) so only the origin checked here may receive a pairing code or a token.
//!
//! On a server Orbit serves ([`OrbitAccess`]), every environment the Orbit Gateway lists for
//! this Node is reachable too, with no link: a call asks the Gateway for this Node's held
//! session there (`GET /environments/{id}/session`), checks that the address answers as that
//! environment, and keeps the session in memory only ([`MAX_HELD`] at most). A call refused
//! with 401 reads a fresh session once and tries once more. A stored link still comes first
//! while it works.

use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use conn_engine::{BoxFuture, Engine};
use conn_mcp::{LinkInfo, PeerCall, PeerFailure, Peers};
use conn_source_control::Secret;
use conn_support::{base64, ids::encode_component as enc, time::iso_from_ms};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio::task::JoinSet;

use crate::{
    environment::Environment,
    orbit_link::{OrbitAccess, OrbitEnvironment},
    services::http_client::{self, HttpError, HttpRequest, HttpResponse, Method},
};

/// Where a link's sign-in redirects. Nothing listens there: the code comes back in the answer.
const LINK_REDIRECT_URI: &str = "http://127.0.0.1/t3code-peer-link";
/// The only MCP protocol version a T3 Code `/mcp` registers.
const PROTOCOL_VERSION: &str = "2025-06-18";
const SENDER_TITLE_MAX_CHARS: usize = 200;
/// Links kept at once. Each is a row and a token; a user links a handful of machines.
pub const MAX_LINKS: usize = 256;
/// Descriptor probes in flight at once, across every link and call. Every address supplied is
/// probed (`PeerLinks.link`); this bounds how many at once.
const MAX_PROBES: usize = 16;
/// MCP sessions kept open to peers, one per peer and address.
const MAX_SESSIONS: usize = 64;
/// How long a listing waits on a link's addresses.
const LIST_PROBE_TIMEOUT: Duration = Duration::from_secs(3);
/// A forwarded tool call may wait as long as an agent's own call (`TOOL_TIMEOUT_SECS`).
const CALL_TIMEOUT: Duration = Duration::from_secs(conn_mcp::TOOL_TIMEOUT_SECS);
const FILE: &str = "peer-links.json";
/// One link card answered at a time; other cards go on while a slow peer holds one.
const MAX_ANSWERING: usize = 256;
/// Orbit held sessions kept in memory, one per environment.
const MAX_HELD: usize = 256;
/// A held session this close to its end is read again from Orbit before use.
const HELD_MARGIN_MS: u64 = 60_000;
/// How long a listing waits on the Orbit Gateway before it lists stored links alone.
const ORBIT_LIST_TIMEOUT: Duration = Duration::from_secs(5);
/// How often a server not yet registered with Orbit checks again.
const ORBIT_CHECK_INTERVAL: Duration = Duration::from_secs(60);

const LINKED_ENVIRONMENTS_OFF_THERE: &str =
    "The linked environment has Linked environments turned off. Turn it on in its Settings → Labs.";
const NO_LONGER_ACCEPTED: &str = "The linked environment no longer accepts this link. It may have been revoked there; link it again.";
const STOPPED_ANSWERING: &str = "The linked environment stopped answering.";

/// `PeerLinkError`: why linking or calling a peer failed, in words a user can act on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerLinkError {
    pub reason: &'static str,
    pub message: String,
}

impl PeerLinkError {
    pub(crate) fn new(reason: &'static str, message: impl Into<String>) -> Self {
        Self {
            reason,
            message: message.into(),
        }
    }

    pub fn to_contract(&self) -> Value {
        json!({"_tag": "PeerLinkError", "reason": self.reason, "message": self.message})
    }
}

fn storage(error: impl std::fmt::Display) -> PeerLinkError {
    eprintln!("conn-server: peer link storage failed: {error}");
    PeerLinkError::new(
        "storage",
        "Linked environments could not be read or saved here. The server log has details.",
    )
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Row {
    environment_id: String,
    secret_name: String,
    label: String,
    urls: Vec<String>,
    access: String,
    linked_at_ms: u64,
    expires_at_ms: u64,
    last_reached_at_ms: Option<u64>,
    last_error: Option<String>,
}

impl Row {
    fn expired(&self, now: u64) -> bool {
        self.expires_at_ms <= now
    }

    fn to_link(&self) -> Value {
        json!({
            "environmentId": self.environment_id,
            "label": self.label,
            "urls": self.urls,
            "access": self.access,
            "linkedAt": iso_from_ms(self.linked_at_ms),
            "expiresAt": iso_from_ms(self.expires_at_ms),
            "lastReachedAt": self.last_reached_at_ms.map(iso_from_ms),
            "lastError": self.last_error,
        })
    }
}

#[derive(Default, Serialize, Deserialize)]
struct LinksFile {
    version: u32,
    links: Vec<Row>,
}

/// `PeerLinkCreateInput`, after the method table's decode.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkInput {
    pub url: String,
    #[serde(default)]
    pub alternate_urls: Option<Vec<String>>,
    pub pairing_code: String,
    pub access: String,
    #[serde(default)]
    pub expected_environment_id: Option<String>,
    #[serde(default)]
    pub expected_label: Option<String>,
}

/// A usable way in: where the peer answers and the token to send there.
#[derive(Clone)]
struct Resolved {
    url: String,
    token: Secret,
    source: Source,
    /// When the token ends; it is never sent after that.
    expires_at_ms: u64,
}

impl Resolved {
    fn live(&self) -> bool {
        self.expires_at_ms > now_ms()
    }
}

/// Where a token came from: a stored link, or Orbit's held session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Source {
    Link,
    Orbit,
}

impl Source {
    fn key(self) -> &'static str {
        match self {
            Source::Link => "link",
            Source::Orbit => "orbit",
        }
    }
}

/// An Orbit held session, checked against the environment's descriptor.
#[derive(Clone, Debug)]
struct Held {
    url: String,
    token: Secret,
    expires_at_ms: u64,
    label: String,
}

impl Held {
    fn resolved(&self) -> Resolved {
        Resolved {
            url: self.url.clone(),
            token: self.token.clone(),
            source: Source::Orbit,
            expires_at_ms: self.expires_at_ms,
        }
    }
}

pub struct PeerLinks {
    environment: Arc<Environment>,
    engine: Arc<dyn Engine>,
    file: PathBuf,
    secrets_dir: PathBuf,
    /// Serializes changes to the file; reads take it too, so a read never sees half a write.
    disk: tokio::sync::Mutex<()>,
    sessions: Mutex<HashMap<String, String>>,
    answering: Mutex<HashSet<String>>,
    probes: Arc<tokio::sync::Semaphore>,
    /// The Orbit Gateway, on a server Orbit may serve; `None` stands alone.
    orbit: Option<OrbitAccess>,
    /// Orbit serves this server: configured from the start, or registered since.
    orbit_on: AtomicBool,
    /// Orbit held sessions by environment, in memory only.
    held: Mutex<HashMap<String, Held>>,
    /// The Gateway read in flight per environment: every caller that comes while it runs gets
    /// its result, a failure included. The slot goes when the read ends or its caller goes.
    fetching: Mutex<HashMap<String, tokio::sync::watch::Receiver<Option<Fetched>>>>,
    /// Moves on every `link` and `unlink`: a Gateway read that started before keeps its result
    /// out of memory, so it cannot bring back a session the change dropped.
    held_generation: std::sync::atomic::AtomicU64,
}

/// One Gateway read's end, shared with every caller that waited on it.
type Fetched = Result<Held, PeerLinkError>;

/// Clears an environment's in-flight slot when its Gateway read ends or is dropped, so callers
/// waiting on a read whose caller went away start one of their own.
struct FetchSlot<'a> {
    links: &'a PeerLinks,
    environment_id: &'a str,
    read: tokio::sync::watch::Receiver<Option<Fetched>>,
}

impl Drop for FetchSlot<'_> {
    fn drop(&mut self) {
        let mut fetching = crate::lock(&self.links.fetching);
        // Only its own slot: a `link` or `unlink` may have cleared it for a newer read.
        if fetching
            .get(self.environment_id)
            .is_some_and(|read| read.same_channel(&self.read))
        {
            fetching.remove(self.environment_id);
        }
    }
}

impl std::fmt::Debug for PeerLinks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PeerLinks")
            .field("file", &self.file)
            .finish_non_exhaustive()
    }
}

fn now_ms() -> u64 {
    conn_support::time::now_ms()
}

fn normalize_host(host: &str) -> String {
    host.to_ascii_lowercase()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_owned()
}

/// `isLocalLoopbackHost`.
pub fn is_loopback_host(host: &str) -> bool {
    let host = normalize_host(host);
    host == "localhost"
        || host == "::1"
        || host
            .parse::<std::net::Ipv4Addr>()
            .is_ok_and(|ip| ip.octets()[0] == 127)
}

/// `isTailnetHost`: a `.ts.net` name or Tailscale's IPv6 range.
fn is_tailnet_host(host: &str) -> bool {
    let host = normalize_host(host);
    host.ends_with(".ts.net")
        || host.parse::<std::net::Ipv6Addr>().is_ok_and(|ip| {
            let s = ip.segments();
            s[0] == 0xfd7a && s[1] == 0x115c && s[2] == 0xa1e0
        })
}

/// `isOrbitWireGuardHost`: Orbit's WireGuard network encrypts every packet between peers.
fn is_orbit_wireguard_host(host: &str) -> bool {
    host.starts_with("10.44.") && host.parse::<std::net::Ipv4Addr>().is_ok()
}

/// `peerOrigin`: the base URL a peer is reached at, as its origin. Plain http only where the
/// network already encrypts.
fn peer_origin(url: &str) -> Result<String, PeerLinkError> {
    let unreachable = |message: String| PeerLinkError::new("unreachable", message);
    let parsed = url::Url::parse(url)
        .ok()
        .filter(|u| matches!(u.scheme(), "http" | "https"))
        .ok_or_else(|| unreachable(format!("{url} is not an http or https address.")))?;
    let host = parsed.host_str().unwrap_or_default();
    if parsed.scheme() == "http"
        && !is_loopback_host(host)
        && !is_tailnet_host(host)
        && !is_orbit_wireguard_host(host)
    {
        return Err(unreachable(format!(
            "{url} is plain http, which would send the link's credentials unencrypted. Use its https address, its Tailscale address, or its Orbit WireGuard address."
        )));
    }
    Ok(parsed.origin().ascii_serialization())
}

/// `probeTimeout`: a tailnet or relayed route to a waking machine takes longer than loopback.
fn probe_timeout(origin: &str) -> Duration {
    let loopback = url::Url::parse(origin)
        .ok()
        .and_then(|u| u.host_str().map(is_loopback_host))
        .unwrap_or(false);
    Duration::from_secs(if loopback { 3 } else { 10 })
}

/// The system error under a failed connection, named as Node names it.
fn connection_code(message: &str) -> Option<&'static str> {
    let lower = message.to_ascii_lowercase();
    if lower.contains("refused") {
        Some("ECONNREFUSED")
    } else if lower.contains("lookup") || lower.contains("nodename") || lower.contains("not known")
    {
        Some("ENOTFOUND")
    } else if lower.contains("unreachable") {
        Some("EHOSTUNREACH")
    } else if lower.contains("reset") {
        Some("ECONNRESET")
    } else {
        None
    }
}

/// `linkLimitsHold`: the peer holds a linked agent to its limits and fences its work.
fn link_limits_hold(descriptor: &Value) -> bool {
    descriptor["capabilities"]["mcpModeLimitHeader"] == true
        && descriptor["capabilities"]["linkFence"] == true
}

fn random_b64(len: usize) -> String {
    let mut bytes = vec![0u8; len];
    getrandom::fill(&mut bytes).expect("the OS random source is available");
    base64::url_encode(&bytes)
}

/// Sends a peer HTTP request with proxies disabled (`no_proxy()`) so plain HTTP pairing codes
/// and bearer tokens on loopback/Tailscale/WireGuard can never leak to `HTTP_PROXY`/`ALL_PROXY`.
async fn send_peer(request: HttpRequest) -> Result<HttpResponse, HttpError> {
    http_client::send(request.no_proxy()).await
}

/// The body of an MCP answer: JSON, or one server-sent event carrying JSON.
fn response_json(response: &HttpResponse) -> String {
    let text = response.text();
    if response
        .header("content-type")
        .is_some_and(|t| t.contains("text/event-stream"))
    {
        text.lines()
            .filter_map(|line| line.strip_prefix("data:"))
            .map(str::trim)
            .collect()
    } else {
        text
    }
}

impl PeerLinks {
    /// Links alone, without Orbit.
    pub fn new(environment: Arc<Environment>, engine: Arc<dyn Engine>) -> Arc<Self> {
        Self::with_orbit(environment, engine, None)
    }

    /// Links, and the environments `orbit` lists for this Node.
    pub fn with_orbit(
        environment: Arc<Environment>,
        engine: Arc<dyn Engine>,
        orbit: Option<OrbitAccess>,
    ) -> Arc<Self> {
        Arc::new(Self {
            file: environment.state_dir.join(FILE),
            secrets_dir: environment.state_dir.join("secrets"),
            environment,
            engine,
            disk: tokio::sync::Mutex::new(()),
            sessions: Mutex::new(HashMap::new()),
            answering: Mutex::new(HashSet::new()),
            probes: Arc::new(tokio::sync::Semaphore::new(MAX_PROBES)),
            orbit_on: AtomicBool::new(orbit.as_ref().is_some_and(|o| o.configured)),
            orbit,
            held: Mutex::new(HashMap::new()),
            fetching: Mutex::new(HashMap::new()),
            held_generation: std::sync::atomic::AtomicU64::new(0),
        })
    }

    /// Whether Orbit serves this server, as last checked.
    fn orbit_active(&self) -> bool {
        self.orbit.is_some() && self.orbit_on.load(Ordering::Relaxed)
    }

    /// The Gateway when Orbit serves this server. A server not yet seen as registered checks
    /// its auth store once more (off the runtime thread): registration lands after start.
    async fn orbit_gateway(&self) -> Option<&crate::orbit_link::Gateway> {
        let orbit = self.orbit.as_ref()?;
        if !self.orbit_on.load(Ordering::Relaxed) {
            let auth = self.environment.auth.clone();
            let registered = tokio::task::spawn_blocking(move || {
                auth.has_session_labeled(crate::thread_push::REGISTRATION_LABEL)
            })
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or(false);
            if !registered {
                return None;
            }
            self.orbit_on.store(true, Ordering::Relaxed);
        }
        Some(&orbit.gateway)
    }

    fn own_id(&self) -> &str {
        self.environment.environment_id()
    }

    fn own_label(&self) -> String {
        self.environment.label()
    }

    /// Whether the Linked environments beta (Settings → Labs) is on here. Settings decide when
    /// they name it; otherwise it is on where Orbit serves this server.
    pub fn enabled(&self) -> bool {
        match self
            .environment
            .settings
            .raw()
            .get("linkedEnvironmentsEnabled")
        {
            Some(Value::Bool(on)) => *on,
            _ => self.orbit_active(),
        }
    }

    async fn blocking<T: Send + 'static>(
        &self,
        work: impl FnOnce(PathBuf, PathBuf) -> Result<T, PeerLinkError> + Send + 'static,
    ) -> Result<T, PeerLinkError> {
        let (file, secrets) = (self.file.clone(), self.secrets_dir.clone());
        tokio::task::spawn_blocking(move || work(file, secrets))
            .await
            .map_err(storage)?
    }

    async fn read_rows(&self) -> Result<Vec<Row>, PeerLinkError> {
        let _disk = self.disk.lock().await;
        self.blocking(|file, _| read_file(&file)).await
    }

    async fn read_row(&self, environment_id: &str) -> Result<Option<Row>, PeerLinkError> {
        Ok(self
            .read_rows()
            .await?
            .into_iter()
            .find(|r| r.environment_id == environment_id))
    }

    /// Changes the rows under the file lock and saves them.
    async fn change<T: Send + 'static>(
        &self,
        change: impl FnOnce(&mut Vec<Row>) -> T + Send + 'static,
    ) -> Result<T, PeerLinkError> {
        let _disk = self.disk.lock().await;
        self.blocking(move |file, _| {
            // Another process (`environment link-orbit`) may change the file too: one lock
            // file holds every read-modify-write across processes. Released when dropped.
            let lock = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(file.with_extension("lock"))
                .map_err(storage)?;
            lock.lock().map_err(storage)?;
            let mut rows = read_file(&file)?;
            let out = change(&mut rows);
            write_file(&file, rows)?;
            Ok(out)
        })
        .await
    }

    /// The environment answering at `origin` (`probe`). Any failure but a rejected
    /// certificate is tried once more after a second, as T3 retries: a dropped request or a
    /// brief 503 must not list a live peer as down. The timeout bounds both tries.
    async fn probe(&self, origin: &str) -> Result<Value, PeerLinkError> {
        // Bounded: a link's addresses, and every link a listing probes, share the permits.
        let _permit = self.probes.clone().acquire_owned().await.map_err(storage)?;
        let timeout = probe_timeout(origin);
        let url = format!("{origin}/.well-known/t3/environment");
        let once = || async {
            match send_peer(HttpRequest::new(Method::GET, url.clone()).timeout(timeout)).await {
                Ok(response) => descriptor_of(&response).ok_or(Probed::NotT3),
                Err(error) => Err(Probed::Http(error)),
            }
        };
        let attempt = async {
            match once().await {
                Err(error) if !error.rejected_certificate() => {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    once().await
                }
                first => first,
            }
        };
        let unreachable = |message: String| PeerLinkError::new("unreachable", message);
        match tokio::time::timeout(timeout, attempt).await {
            Ok(Ok(descriptor)) => Ok(descriptor),
            Err(_) | Ok(Err(Probed::Http(HttpError::Timeout { .. }))) => Err(unreachable(format!(
                "{origin} did not answer within {} seconds.",
                timeout.as_secs()
            ))),
            Ok(Err(Probed::Http(
                HttpError::Connect { message, .. } | HttpError::Transport { message, .. },
            ))) if message.to_ascii_lowercase().contains("certificate") => {
                Err(unreachable(format!(
                    "{origin} presented a certificate this machine rejected (UNABLE_TO_VERIFY_LEAF_SIGNATURE)."
                )))
            }
            Ok(Err(Probed::Http(
                HttpError::Connect { message, .. } | HttpError::Transport { message, .. },
            ))) => Err(unreachable(match connection_code(&message) {
                Some(code) => format!("{origin} did not answer ({code})."),
                None => format!("{origin} did not answer."),
            })),
            Ok(Err(Probed::Http(HttpError::InvalidUrl))) => {
                Err(unreachable(format!("{origin} did not answer.")))
            }
            Ok(Err(Probed::NotT3)) => Err(PeerLinkError::new(
                "not_a_t3_environment",
                format!(
                    "{origin} answered, but not as a Conn environment this version understands."
                ),
            )),
        }
    }

    /// The descriptor `url` answers with, when it answers as `environment_id`.
    async fn answers_as(&self, url: String, environment_id: String) -> Option<(String, Value)> {
        let found = self.probe(&url).await.ok()?;
        (found["environmentId"] == environment_id.as_str()).then_some((url, found))
    }

    /// The first address that answers as `environment_id`; silent ones never delay it.
    async fn race_answers(
        self: &Arc<Self>,
        urls: &[String],
        environment_id: &str,
        limit: Option<Duration>,
    ) -> Option<(String, Value)> {
        let mut set = JoinSet::new();
        for url in urls {
            let (this, url, id) = (self.clone(), url.clone(), environment_id.to_owned());
            set.spawn(async move { this.answers_as(url, id).await });
        }
        let first = async {
            while let Some(done) = set.join_next().await {
                if let Ok(Some(found)) = done {
                    return Some(found);
                }
            }
            None
        };
        let found = match limit {
            Some(limit) => tokio::time::timeout(limit, first).await.ok().flatten(),
            None => first.await,
        };
        set.abort_all();
        found
    }

    /// `answeringAt`: every address checked for credentials, then the first one probed.
    async fn answering_at(
        &self,
        urls: &[String],
    ) -> Result<(String, Value, Vec<String>), PeerLinkError> {
        let mut origins: Vec<String> = Vec::new();
        for url in urls {
            let origin = peer_origin(url)?;
            if !origins.contains(&origin) {
                origins.push(origin);
            }
        }
        let primary = origins.first().cloned().unwrap_or_default();
        let peer = self.probe(&primary).await?;
        Ok((primary, peer, origins))
    }

    /// `answeringAs`: the addresses that answer as the machine the user picked.
    async fn answering_as(
        self: &Arc<Self>,
        urls: &[String],
        environment_id: &str,
        name: &str,
    ) -> Result<(String, Value, Vec<String>), PeerLinkError> {
        let mut set = JoinSet::new();
        for (index, url) in urls.iter().enumerate() {
            let (this, url, id, name) = (
                self.clone(),
                url.clone(),
                environment_id.to_owned(),
                name.to_owned(),
            );
            set.spawn(async move {
                let checked = async {
                    let origin = peer_origin(&url)?;
                    let host = url::Url::parse(&origin)
                        .ok()
                        .and_then(|u| u.host_str().map(str::to_owned))
                        .unwrap_or_default();
                    // Loopback is this machine, where anything may answer as the one picked.
                    if is_loopback_host(&host) {
                        return Err(PeerLinkError::new(
                            "unreachable",
                            format!("{origin} is this machine, not {name}."),
                        ));
                    }
                    let descriptor = this.probe(&origin).await?;
                    if descriptor["environmentId"] != id.as_str() {
                        return Err(PeerLinkError::new(
                            "unreachable",
                            format!(
                                "{origin} now answers as {} ({}), not {name}.",
                                descriptor["label"].as_str().unwrap_or_default(),
                                descriptor["environmentId"].as_str().unwrap_or_default()
                            ),
                        ));
                    }
                    Ok((origin, descriptor))
                };
                (index, checked.await)
            });
        }
        let mut results: Vec<Checked> = Vec::new();
        while let Some(done) = set.join_next().await {
            if let Ok(result) = done {
                results.push(result);
            }
        }
        results.sort_by_key(|(index, _)| *index);
        let matching: Vec<&(String, Value)> = results
            .iter()
            .filter_map(|(_, r)| r.as_ref().ok())
            .collect();
        let Some((primary, peer)) = matching.first().map(|(o, d)| (o.clone(), d.clone())) else {
            let reasons: Vec<String> = results
                .iter()
                .filter_map(|(_, r)| r.as_ref().err().map(|e| e.message.clone()))
                .collect();
            return Err(PeerLinkError::new(
                "unreachable",
                format!(
                    "This environment could not reach {name}: {}",
                    reasons.join(" ")
                ),
            ));
        };
        let mut origins: Vec<String> = Vec::new();
        for (origin, _) in matching {
            if !origins.contains(origin) {
                origins.push(origin.clone());
            }
        }
        Ok((primary, peer, origins))
    }

    /// `signIn`: register, decide with the pairing code, exchange the code for a token.
    async fn sign_in(
        &self,
        origin: &str,
        input: &LinkInput,
        client_name: &str,
    ) -> Result<(String, u64), PeerLinkError> {
        let incompatible = || {
            PeerLinkError::new(
                "incompatible",
                format!(
                    "{origin} answered in a shape this version does not understand. Update both environments."
                ),
            )
        };
        let stopped = || {
            PeerLinkError::new(
                "unreachable",
                format!("{origin} stopped answering while linking."),
            )
        };
        let post_json = |path: &str, body: Value| {
            HttpRequest::new(Method::POST, format!("{origin}{path}"))
                .header("content-type", "application/json")
                .body(body.to_string().into_bytes())
                .timeout(Duration::from_secs(30))
        };
        let registered = send_peer(post_json(
            "/oauth/mcp/register",
            json!({
                "client_name": client_name,
                "redirect_uris": [LINK_REDIRECT_URI],
                "software_id": crate::oauth::MCP_PEER_LINK_SOFTWARE_ID,
            }),
        ))
        .await
        .map_err(|_| stopped())?;
        let body: Value = serde_json::from_slice(&registered.body).map_err(|_| incompatible())?;
        if registered.status == 400
            && let (Some(_), Some(description)) =
                (body["error"].as_str(), body["error_description"].as_str())
        {
            let reason = if description == crate::oauth::PEER_LINKS_OFF_DESCRIPTION {
                "peer_disabled"
            } else {
                "pairing_rejected"
            };
            return Err(PeerLinkError::new(
                reason,
                format!("The peer refused to register this environment: {description}"),
            ));
        }
        let Some(client_id) = body["client_id"]
            .as_str()
            .filter(|_| registered.status == 201)
        else {
            return Err(incompatible());
        };
        let verifier = random_b64(32);
        let challenge = base64::url_encode(&conn_support::hmac::sha256(verifier.as_bytes()));
        let state = random_b64(16);
        let resource = format!("{origin}/mcp");
        let decided = send_peer(post_json(
            "/oauth/mcp/decision",
            json!({
                "authorization": {
                    "response_type": "code",
                    "client_id": client_id,
                    "redirect_uri": LINK_REDIRECT_URI,
                    "code_challenge": challenge,
                    "code_challenge_method": "S256",
                    "state": state,
                    "resource": resource,
                },
                "decision": {"_tag": "pairing-code", "access": input.access, "code": input.pairing_code},
            }),
        ))
        .await
        .map_err(|_| stopped())?;
        let body: Value = serde_json::from_slice(&decided.body).map_err(|_| incompatible())?;
        if decided.status == 400 && body["_tag"] == "AuthMcpApprovalError" {
            return Err(PeerLinkError::new(
                "pairing_rejected",
                body["message"].as_str().unwrap_or_default(),
            ));
        }
        let Some(redirect) = body["redirectTo"]
            .as_str()
            .filter(|_| decided.status == 200)
        else {
            return Err(incompatible());
        };
        let Ok(redirect) = url::Url::parse(redirect) else {
            return Err(PeerLinkError::new(
                "incompatible",
                format!(
                    "{origin} answered the sign-in with an address this version cannot read. Update both environments."
                ),
            ));
        };
        let param = |name: &str| {
            redirect
                .query_pairs()
                .find(|(k, _)| k == name)
                .map(|(_, v)| v.into_owned())
        };
        let (Some(code), true) = (param("code"), param("state").as_deref() == Some(&state)) else {
            return Err(PeerLinkError::new(
                "pairing_rejected",
                param("error_description").unwrap_or_else(|| {
                    "The peer did not approve the link. Check the pairing code and try again."
                        .to_owned()
                }),
            ));
        };
        let form = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("grant_type", "authorization_code")
            .append_pair("code", &code)
            .append_pair("redirect_uri", LINK_REDIRECT_URI)
            .append_pair("client_id", client_id)
            .append_pair("code_verifier", &verifier)
            .append_pair("resource", &resource)
            .finish();
        let token = send_peer(
            HttpRequest::new(Method::POST, format!("{origin}/oauth/mcp/token"))
                .header("content-type", "application/x-www-form-urlencoded")
                .body(form.into_bytes())
                .timeout(Duration::from_secs(30)),
        )
        .await
        .map_err(|_| stopped())?;
        let body: Value = serde_json::from_slice(&token.body).map_err(|_| incompatible())?;
        if token.status == 400
            && let Some(description) = body["error_description"].as_str()
        {
            return Err(PeerLinkError::new(
                "pairing_rejected",
                format!("The peer refused the sign-in: {description}"),
            ));
        }
        match (
            body["access_token"].as_str(),
            body["expires_in"].as_f64(),
            token.status,
        ) {
            (Some(access_token), Some(expires_in), 200) if expires_in >= 0.0 => {
                Ok((access_token.to_owned(), expires_in as u64))
            }
            _ => Err(incompatible()),
        }
    }

    /// `PeerLinks.link`.
    pub async fn link(self: &Arc<Self>, input: LinkInput) -> Result<Value, PeerLinkError> {
        if !self.enabled() {
            return Err(PeerLinkError::new("disabled", conn_mcp::LINKS_OFF_HERE));
        }
        if !crate::auth::is_mcp_access(&input.access) {
            return Err(PeerLinkError::new(
                "pairing_rejected",
                "Unknown access level.",
            ));
        }
        let urls = link_addresses(&input);
        let (primary, peer, origins) = match &input.expected_environment_id {
            None => self.answering_at(&urls).await?,
            Some(expected) => {
                let name = input
                    .expected_label
                    .clone()
                    .unwrap_or_else(|| expected.clone());
                self.answering_as(&urls, expected, &name).await?
            }
        };
        let peer_id = peer["environmentId"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let peer_label = peer["label"].as_str().unwrap_or_default().to_owned();
        // An address alone renews a link only where the link already reaches it.
        if input.expected_environment_id.is_none()
            && let Some(existing) = self.read_row(&peer_id).await?
            && !existing.expired(now_ms())
            && !existing.urls.contains(&primary)
        {
            return Err(PeerLinkError::new(
                "pairing_rejected",
                format!(
                    "{primary} answers as {}, which is already linked at another address. If {} moved, forget that link first.",
                    existing.label, existing.label
                ),
            ));
        }
        if peer_id == self.own_id() {
            return Err(PeerLinkError::new(
                "self",
                "That address is this environment.",
            ));
        }
        if !link_limits_hold(&peer) {
            return Err(PeerLinkError::new(
                "incompatible",
                format!(
                    "{peer_label} runs a Conn version that cannot keep a linked agent's limits. Update it, then link again."
                ),
            ));
        }
        let (token, expires_in) = self
            .sign_in(&primary, &input, &format!("Conn · {}", self.own_label()))
            .await?;
        let now = now_ms();
        let row = Row {
            environment_id: peer_id.clone(),
            secret_name: format!("peer-link-{}", conn_support::hex::random_hex(16)),
            label: peer_label,
            urls: origins,
            access: input.access.clone(),
            linked_at_ms: now,
            expires_at_ms: now.saturating_add(expires_in.saturating_mul(1000)),
            last_reached_at_ms: Some(now),
            last_error: None,
        };
        let link = row.to_link();
        // The token goes under a name of its own before the row points at it.
        let (secret, value) = (row.secret_name.clone(), token);
        self.blocking(move |_, dir| {
            conn_support::secret_store::write(&dir, &secret, value.as_bytes()).map_err(storage)
        })
        .await?;
        let new_secret = row.secret_name.clone();
        let saved = self
            .change(move |rows| {
                let previous = rows
                    .iter()
                    .position(|r| r.environment_id == row.environment_id)
                    .map(|i| rows.remove(i));
                // Full: nothing changes, and the caller removes the new token.
                if previous.is_none() && rows.len() >= MAX_LINKS {
                    return None;
                }
                rows.push(row);
                Some(previous)
            })
            .await;
        let previous = match saved {
            Ok(Some(previous)) => previous,
            Ok(None) | Err(_) => {
                let secret = new_secret.clone();
                let _ = self
                    .blocking(move |_, dir| {
                        conn_support::secret_store::remove(&dir, &secret).map_err(storage)
                    })
                    .await;
                return Err(match saved {
                    Err(error) => error,
                    _ => PeerLinkError::new(
                        "storage",
                        format!(
                            "This environment keeps at most {MAX_LINKS} links. Forget one first."
                        ),
                    ),
                });
            }
        };
        if let Some(previous) = previous.filter(|p| p.secret_name != new_secret) {
            let _ = self
                .blocking(move |_, dir| {
                    conn_support::secret_store::remove(&dir, &previous.secret_name).map_err(storage)
                })
                .await;
        }
        // The new link takes effect at once: Orbit's session in memory no longer comes first.
        self.forget_orbit(&peer_id);
        Ok(link)
    }

    /// A peer's label follows its machine name.
    async fn with_label(&self, row: &mut Row, label: &str) {
        if row.label == label {
            return;
        }
        row.label = label.to_owned();
        let (id, label) = (row.environment_id.clone(), label.to_owned());
        let _ = self
            .change(move |rows| {
                if let Some(r) = rows.iter_mut().find(|r| r.environment_id == id) {
                    r.label = label;
                }
            })
            .await;
    }

    /// `PeerLinks.list`: every stored link with whether it answers now. The `peerLinks.list`
    /// method shows these: a user manages stored links there.
    pub async fn list_links(self: &Arc<Self>) -> Result<Vec<Value>, PeerLinkError> {
        let rows = self.read_rows().await?;
        self.list_entries(
            rows.into_iter()
                .map(|row| Listed::Link(row, None))
                .collect(),
        )
        .await
    }

    /// The stored links and the environments Orbit lists for this Node, each once, with
    /// whether it answers now. `conn_environment_links` shows these. Orbit gives the live
    /// address and name; without an answer from Orbit, the stored links are listed alone.
    pub async fn list(self: &Arc<Self>) -> Result<Vec<Value>, PeerLinkError> {
        let orbit = self.orbit_environments().await;
        self.list_with(orbit).await
    }

    /// The environments Orbit lists for this Node, without this one; none when Orbit does not
    /// serve this server or does not answer in time.
    async fn orbit_environments(&self) -> Vec<OrbitEnvironment> {
        let Some(gateway) = self.orbit_gateway().await else {
            return Vec::new();
        };
        match tokio::time::timeout(ORBIT_LIST_TIMEOUT, gateway.environments()).await {
            Ok(Ok(environments)) => environments
                .into_iter()
                .filter(|e| e.environment_id != self.own_id())
                .take(MAX_LINKS)
                .collect(),
            Ok(Err(error)) => {
                // A fixed category: the Gateway's own code is text from outside.
                let why = match error.code.as_str() {
                    "gateway.unreachable" => "the Gateway did not answer",
                    "gateway.response_invalid" => "the Gateway's answer could not be read",
                    _ => "the Gateway refused",
                };
                eprintln!("conn-server: Orbit environments not listed: {why}");
                Vec::new()
            }
            Err(_) => {
                eprintln!(
                    "conn-server: Orbit environments not listed: the Gateway did not answer within {} seconds",
                    ORBIT_LIST_TIMEOUT.as_secs()
                );
                Vec::new()
            }
        }
    }

    async fn list_with(
        self: &Arc<Self>,
        orbit: Vec<OrbitEnvironment>,
    ) -> Result<Vec<Value>, PeerLinkError> {
        let rows = self.read_rows().await?;
        let mut from_orbit: HashMap<String, OrbitEnvironment> = orbit
            .into_iter()
            .map(|e| (e.environment_id.clone(), e))
            .collect();
        let mut entries: Vec<Listed> = rows
            .into_iter()
            .map(|row| match from_orbit.remove(&row.environment_id) {
                Some(environment) => Listed::Orbit(environment, Some(row)),
                None => {
                    let held = self.cached_held(&row.environment_id);
                    Listed::Link(row, held)
                }
            })
            .collect();
        entries.extend(
            from_orbit
                .into_values()
                .map(|environment| Listed::Orbit(environment, None)),
        );
        self.list_entries(entries).await
    }

    async fn list_entries(
        self: &Arc<Self>,
        mut entries: Vec<Listed>,
    ) -> Result<Vec<Value>, PeerLinkError> {
        entries.sort_by(|a, b| a.order().cmp(&b.order()));
        let now = now_ms();
        let mut set = JoinSet::new();
        for (index, entry) in entries.into_iter().enumerate() {
            let this = self.clone();
            set.spawn(async move {
                let link = match entry {
                    Listed::Link(row, held) => this.listed_link(row, held, now).await,
                    Listed::Orbit(environment, row) => {
                        this.listed_orbit(environment, row, now).await
                    }
                };
                (index, link)
            });
        }
        let mut out = Vec::new();
        while let Some(done) = set.join_next().await {
            if let Ok(entry) = done {
                out.push(entry);
            }
        }
        out.sort_by_key(|(index, _)| *index);
        Ok(out.into_iter().map(|(_, link)| link).collect())
    }

    /// A stored link Orbit does not list, probed. While Orbit's session is in memory, calls
    /// use it, so the entry shows that session's address, end and access.
    async fn listed_link(self: &Arc<Self>, mut row: Row, held: Option<Held>, now: u64) -> Value {
        if let Some(held) = held {
            let found = self
                .race_answers(
                    std::slice::from_ref(&held.url),
                    &row.environment_id,
                    Some(LIST_PROBE_TIMEOUT),
                )
                .await;
            let label = found
                .as_ref()
                .and_then(|(_, peer)| peer["label"].as_str())
                .filter(|l| !l.trim().is_empty())
                .map_or_else(|| held.label.clone(), str::to_owned);
            let mut link = row.to_link();
            link["label"] = json!(label);
            link["urls"] = json!([held.url]);
            link["access"] = json!("full-access");
            link["expiresAt"] = json!(iso_from_ms(held.expires_at_ms));
            link["status"] = json!(if found.is_some() {
                "reachable"
            } else {
                "unreachable"
            });
            if found.is_some() {
                link["lastError"] = Value::Null;
            }
            return link;
        }
        let status = if row.expired(now) {
            "expired"
        } else {
            match self
                .race_answers(&row.urls, &row.environment_id, Some(LIST_PROBE_TIMEOUT))
                .await
            {
                Some((_, peer)) => {
                    let label = peer["label"].as_str().unwrap_or_default().to_owned();
                    self.with_label(&mut row, &label).await;
                    "reachable"
                }
                None => "unreachable",
            }
        };
        let mut link = row.to_link();
        link["status"] = json!(status);
        link
    }

    /// An environment Orbit lists, with the stored link to it if any, probed at Orbit's
    /// address and the link's. A link that still works keeps its own access and end; else
    /// calls use Orbit's held session, at full access.
    async fn listed_orbit(
        self: &Arc<Self>,
        environment: OrbitEnvironment,
        row: Option<Row>,
        now: u64,
    ) -> Value {
        let id = environment.environment_id.clone();
        let usable = row.filter(|r| !r.expired(now));
        let mut urls: Vec<String> = peer_origin(&environment.url).into_iter().collect();
        for url in usable.iter().flat_map(|r| r.urls.iter()) {
            if !urls.contains(url) {
                urls.push(url.clone());
            }
        }
        let held = self.cached_held(&id);
        let found = self
            .race_answers(&urls, &id, Some(LIST_PROBE_TIMEOUT))
            .await;
        let label = found
            .as_ref()
            .and_then(|(_, peer)| peer["label"].as_str())
            .filter(|l| !l.trim().is_empty())
            .map_or_else(|| environment.label.clone(), str::to_owned);
        if let Some(mut row) = usable.clone().filter(|_| found.is_some()) {
            self.with_label(&mut row, &label).await;
        }
        let lapsed = environment.status == "session_expired";
        let status = match &found {
            Some(_) => "reachable",
            None if lapsed && held.is_none() && usable.is_none() => "expired",
            None => "unreachable",
        };
        let last_error = match &found {
            Some(_) => None,
            None if environment.power_state.as_deref() == Some("stopped") => Some(format!(
                "The Orbit Instance that serves {label} is asleep. Wake it to reach it."
            )),
            None if lapsed => Some(format!(
                "Orbit's admin session on {label} expired. That server renews it when it registers with Orbit again."
            )),
            None => usable.as_ref().and_then(|r| r.last_error.clone()),
        };
        // What calls use: Orbit's session in memory comes first, as in `resolve`.
        let (access, expires_at) = match (&usable, &held) {
            (_, Some(held)) => ("full-access".to_owned(), iso_from_ms(held.expires_at_ms)),
            (Some(row), None) => (row.access.clone(), iso_from_ms(row.expires_at_ms)),
            (None, None) => (
                "full-access".to_owned(),
                environment
                    .admin_session_expires_at
                    .clone()
                    .unwrap_or_else(|| iso_from_ms(now)),
            ),
        };
        json!({
            "environmentId": id,
            "label": label,
            "urls": urls,
            "access": access,
            "expiresAt": expires_at,
            "lastError": last_error,
            "status": status,
        })
    }

    /// `PeerLinks.unlink`: forgets the link here. The peer lists its session until revoked there.
    pub async fn unlink(&self, environment_id: &str) -> Result<bool, PeerLinkError> {
        let id = environment_id.to_owned();
        let removed = self
            .change(move |rows| {
                let before = rows.len();
                let mut gone = Vec::new();
                rows.retain(|r| {
                    let keep = r.environment_id != id;
                    if !keep {
                        gone.push(r.secret_name.clone());
                    }
                    keep
                });
                (before != rows.len(), gone)
            })
            .await?;
        let (removed, secrets) = removed;
        for secret in secrets {
            self.blocking(move |_, dir| {
                conn_support::secret_store::remove(&dir, &secret).map_err(storage)
            })
            .await?;
        }
        self.forget_orbit(environment_id);
        Ok(removed)
    }

    /// After a `link` or `unlink`: drops Orbit's session and MCP sessions for `environment_id`,
    /// and keeps any Gateway read already running from bringing one back.
    fn forget_orbit(&self, environment_id: &str) {
        {
            // Under the lock `remember_held_from` checks the generation in.
            let mut held = crate::lock(&self.held);
            self.held_generation.fetch_add(1, Ordering::SeqCst);
            held.remove(environment_id);
        }
        crate::lock(&self.fetching).remove(environment_id);
        self.forget_sessions(environment_id);
    }

    /// Drops every MCP session open to `environment_id`.
    fn forget_sessions(&self, environment_id: &str) {
        let prefix = format!("{environment_id} ");
        crate::lock(&self.sessions).retain(|key, _| !key.starts_with(&prefix));
    }

    /// The held session for `environment_id`, while it has more than a minute left.
    fn cached_held(&self, environment_id: &str) -> Option<Held> {
        let now = now_ms();
        crate::lock(&self.held)
            .get(environment_id)
            .filter(|h| h.expires_at_ms > now.saturating_add(HELD_MARGIN_MS))
            .cloned()
    }

    /// Drops the held session for `environment_id`, when it still holds `token`.
    fn forget_held(&self, environment_id: &str, token: &Secret) {
        let mut held = crate::lock(&self.held);
        if held.get(environment_id).is_some_and(|h| h.token == *token) {
            held.remove(environment_id);
        }
    }

    /// Keeps `session` unless a `link` or `unlink` moved the generation since `generation`. The
    /// check and the insert hold the lock `forget_orbit` moves the generation under.
    fn remember_held_from(&self, environment_id: &str, session: Held, generation: u64) {
        let now = now_ms();
        let mut held = crate::lock(&self.held);
        if self.held_generation.load(Ordering::SeqCst) != generation {
            return;
        }
        if !held.contains_key(environment_id) && held.len() >= MAX_HELD {
            held.retain(|_, h| h.expires_at_ms > now);
            if held.len() >= MAX_HELD
                && let Some(old) = held.keys().next().cloned()
            {
                held.remove(&old);
            }
        }
        held.insert(environment_id.to_owned(), session);
    }

    /// `PeerLinks.resolve`: a working way into `environment_id`. Orbit's held session when one
    /// is in memory and its address still answers as that environment; else the stored link
    /// while it works; else, where Orbit serves this server, a held session read from Orbit.
    async fn resolve(self: &Arc<Self>, environment_id: &str) -> Result<Resolved, PeerLinkError> {
        if let Some(held) = self.cached_held(environment_id)
            && let Some(held) = self.recheck_held(environment_id, held).await
        {
            return Ok(held.resolved());
        }
        let linked = self.resolve_link(environment_id).await;
        let Err(link_error) = linked else {
            return linked;
        };
        if self.orbit_gateway().await.is_none() {
            return Err(link_error);
        }
        match self.orbit_session(environment_id, None).await {
            Ok(resolved) => Ok(resolved),
            // Orbit does not know it either: the stored link's own trouble says more.
            Err(orbit) if orbit.reason == "unknown_link" && link_error.reason != "unknown_link" => {
                Err(link_error)
            }
            Err(orbit) => Err(orbit),
        }
    }

    /// `held` while its address still answers as `environment_id` and keeps a caller's limits.
    /// Otherwise the session and its MCP sessions are dropped, and its bearer never goes there.
    async fn recheck_held(&self, environment_id: &str, held: Held) -> Option<Held> {
        let still = self
            .probe(&held.url)
            .await
            .is_ok_and(|d| d["environmentId"] == environment_id && link_limits_hold(&d));
        // The probe may have waited: a session that ended meanwhile is not used.
        if still && held.expires_at_ms > now_ms() {
            return Some(held);
        }
        self.forget_held(environment_id, &held.token);
        self.forget_sessions(environment_id);
        None
    }

    /// This Node's held session on `environment_id`, from Orbit. Callers for one environment
    /// share one Gateway read and its result, a failure included. `stale` is a token the
    /// environment refused: a session in memory that holds another one is new enough.
    async fn orbit_session(
        self: &Arc<Self>,
        environment_id: &str,
        stale: Option<&Secret>,
    ) -> Result<Resolved, PeerLinkError> {
        let Some(gateway) = self.orbit_gateway().await else {
            return Err(PeerLinkError::new(
                "unknown_link",
                format!("This environment is not linked to {environment_id}."),
            ));
        };
        loop {
            if let Some(held) = self
                .cached_held(environment_id)
                .filter(|held| stale.is_none_or(|stale| held.token != *stale))
                && let Some(held) = self.recheck_held(environment_id, held).await
            {
                return Ok(held.resolved());
            }
            let waiting = {
                let mut fetching = crate::lock(&self.fetching);
                match fetching.get(environment_id) {
                    Some(read) => Err(read.clone()),
                    None => {
                        let (sender, receiver) = tokio::sync::watch::channel(None);
                        fetching.insert(environment_id.to_owned(), receiver.clone());
                        Ok((sender, receiver))
                    }
                }
            };
            match waiting {
                Ok((sender, read)) => {
                    // On cancellation, clear the slot before dropping `sender` wakes waiters.
                    let _slot = FetchSlot {
                        links: self,
                        environment_id,
                        read,
                    };
                    let fetched = self.fetch_held(gateway, environment_id).await;
                    drop(_slot);
                    sender.send_replace(Some(fetched.clone()));
                    return fetched.map(|held| held.resolved());
                }
                Err(mut read) => match read.wait_for(Option::is_some).await {
                    Ok(fetched) => {
                        let fetched = fetched.clone().unwrap_or_else(|| {
                            Err(PeerLinkError::new("orbit", "Orbit's answer was lost."))
                        });
                        let held = fetched?;
                        // A waiter may wake late: a session that ended meanwhile is not used.
                        if held.expires_at_ms <= now_ms() {
                            self.forget_held(environment_id, &held.token);
                            return Err(ended_before_use(environment_id));
                        }
                        return Ok(held.resolved());
                    }
                    // The caller reading it went away: read again.
                    Err(_) => continue,
                },
            }
        }
    }

    /// One Gateway read of the held session on `environment_id`, checked against the address's
    /// descriptor and kept in memory.
    async fn fetch_held(
        &self,
        gateway: &crate::orbit_link::Gateway,
        environment_id: &str,
    ) -> Fetched {
        let generation = self.held_generation.load(Ordering::SeqCst);
        let session = gateway
            .held_session(environment_id)
            .await
            .map_err(|error| crate::orbit_link::session_failure(&error, environment_id))?;
        let token = session.token.clone();
        // What the address says may echo the bearer: it is struck out of every error.
        let held = self
            .check_held(environment_id, session)
            .await
            .map_err(|error| PeerLinkError {
                message: redact(&error.message, &token),
                ..error
            })?;
        // A `link` or `unlink` while Orbit answered: this call may use the session, but it is
        // not kept.
        self.remember_held_from(environment_id, held.clone(), generation);
        Ok(held)
    }

    /// `session` once its address answers as `environment_id`, keeps a caller's limits, and the
    /// session has not ended meanwhile.
    async fn check_held(
        &self,
        environment_id: &str,
        session: crate::orbit_link::HeldSession,
    ) -> Fetched {
        // The bearer goes only to an address that answers as that environment.
        let origin = peer_origin(&session.url)?;
        let descriptor = self.probe(&origin).await?;
        if descriptor["environmentId"] != environment_id {
            return Err(PeerLinkError::new(
                "unreachable",
                format!(
                    "Orbit's address for {environment_id}, {origin}, answers as {} ({}).",
                    descriptor["label"].as_str().unwrap_or_default(),
                    descriptor["environmentId"].as_str().unwrap_or_default()
                ),
            ));
        }
        let label = descriptor["label"].as_str().unwrap_or_default().to_owned();
        if !link_limits_hold(&descriptor) {
            return Err(PeerLinkError::new(
                "incompatible",
                format!(
                    "{label} runs a Conn version that cannot keep a calling agent's limits. Update it, then try again."
                ),
            ));
        }
        // A session that ended while the address was checked is not sent.
        if session.expires_at_ms <= now_ms() {
            return Err(ended_before_use(environment_id));
        }
        Ok(Held {
            url: origin,
            token: session.token,
            expires_at_ms: session.expires_at_ms,
            label,
        })
    }

    /// The stored link to `environment_id`: an address that still answers as the peer, with
    /// its token.
    async fn resolve_link(
        self: &Arc<Self>,
        environment_id: &str,
    ) -> Result<Resolved, PeerLinkError> {
        let not_linked = || {
            PeerLinkError::new(
                "unknown_link",
                format!(
                    "This environment is not linked to {environment_id}. For an Orbit instance, use Orbit's conn-environment-list and conn-environment-session. For a linked external machine, use conn_environment_links."
                ),
            )
        };
        let Some(mut row) = self.read_row(environment_id).await? else {
            return Err(not_linked());
        };
        if row.expired(now_ms()) {
            return Err(PeerLinkError::new(
                "expired",
                format!(
                    "The link to {} expired. Link it again with a new pairing code from {}.",
                    row.label, row.label
                ),
            ));
        }
        let secret = row.secret_name.clone();
        let stored = self
            .blocking(move |_, dir| {
                conn_support::secret_store::read(&dir, &secret).map_err(storage)
            })
            .await?;
        let Some(token) = stored.and_then(|b| String::from_utf8(b).ok()) else {
            if self.read_row(environment_id).await?.is_none() {
                return Err(not_linked());
            }
            return Err(PeerLinkError::new(
                "unknown_link",
                format!(
                    "The link to {} lost its credential. Link it again.",
                    row.label
                ),
            ));
        };
        let Some((url, peer)) = self.race_answers(&row.urls, environment_id, None).await else {
            return Err(PeerLinkError::new(
                "unreachable",
                format!("{} did not answer at {}.", row.label, row.urls.join(", ")),
            ));
        };
        if !link_limits_hold(&peer) {
            return Err(PeerLinkError::new(
                "incompatible",
                format!(
                    "{} runs a Conn version that cannot keep a linked agent's limits. Update it, then link again.",
                    row.label
                ),
            ));
        }
        let label = peer["label"].as_str().unwrap_or_default().to_owned();
        self.with_label(&mut row, &label).await;
        Ok(Resolved {
            url,
            token: Secret::new(token),
            source: Source::Link,
            expires_at_ms: row.expires_at_ms,
        })
    }

    async fn record_outcome(&self, environment_id: &str, error: Option<String>) {
        let id = environment_id.to_owned();
        let now = now_ms();
        let _ = self
            .change(move |rows| {
                if let Some(row) = rows.iter_mut().find(|r| r.environment_id == id) {
                    match error {
                        None => {
                            row.last_reached_at_ms = Some(now);
                            row.last_error = None;
                        }
                        Some(error) => row.last_error = Some(error),
                    }
                }
            })
            .await;
    }

    fn mcp_request(
        url: &str,
        token: &Secret,
        body: &Value,
        headers: &[(&'static str, String)],
    ) -> HttpRequest {
        let mut request = HttpRequest::new(Method::POST, format!("{url}/mcp"))
            .header("accept", "application/json, text/event-stream")
            .header("content-type", "application/json")
            .secret_header("authorization", "Bearer ", token.clone())
            .body(body.to_string().into_bytes());
        for (name, value) in headers {
            request = request.header(name, value.clone());
        }
        request
    }

    async fn open_session(
        &self,
        url: &str,
        token: &Secret,
        limit: &(&'static str, String),
    ) -> Result<String, Attempt> {
        let timeout = probe_timeout(url);
        let open = async {
            let initialized = send_peer(
                Self::mcp_request(
                    url,
                    token,
                    &json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
                        "protocolVersion": PROTOCOL_VERSION, "capabilities": {},
                        "clientInfo": {"name": "t3code-peer", "version": "1"},
                    }}),
                    std::slice::from_ref(limit),
                )
                .timeout(timeout),
            )
            .await
            .map_err(|_| Attempt::failed("orchestration_error", STOPPED_ANSWERING))?;
            if initialized.status == 403 {
                return Err(Attempt::failed(
                    "orchestration_error",
                    LINKED_ENVIRONMENTS_OFF_THERE,
                ));
            }
            let session = initialized.header("mcp-session-id").map(str::to_owned);
            let Some(session) = session.filter(|_| initialized.status == 200) else {
                return Err(if initialized.status == 401 {
                    Attempt::Unauthorized
                } else {
                    Attempt::failed(
                        "orchestration_error",
                        format!(
                            "The linked environment refused to start an MCP session (HTTP {}).",
                            initialized.status
                        ),
                    )
                });
            };
            let _ = send_peer(
                Self::mcp_request(
                    url,
                    token,
                    &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
                    &[
                        limit.clone(),
                        ("mcp-session-id", session.clone()),
                        ("mcp-protocol-version", PROTOCOL_VERSION.to_owned()),
                    ],
                )
                .timeout(timeout),
            )
            .await;
            Ok(session)
        };
        tokio::time::timeout(timeout, open)
            .await
            .unwrap_or_else(|_| Err(Attempt::failed("orchestration_error", STOPPED_ANSWERING)))
    }

    /// `PeerMcpClient.call`: runs a tool on the peer and returns its structured result.
    pub async fn call(self: &Arc<Self>, call: PeerCall) -> Result<Value, PeerFailure> {
        let outcome = self.call_once(&call).await;
        match &outcome {
            // A refusal is still an answer: the link works, so only this call fails.
            Ok(_) | Err(Answered::Refused(_)) => {
                self.record_outcome(&call.environment_id, None).await
            }
            Err(Answered::Failed(error)) => {
                self.record_outcome(&call.environment_id, Some(error.message.clone()))
                    .await;
            }
        }
        outcome.map_err(|e| match e {
            Answered::Refused(f) | Answered::Failed(f) => f,
        })
    }

    async fn call_once(self: &Arc<Self>, call: &PeerCall) -> Result<Value, Answered> {
        // One way in and one fresh session per call, whichever name the tool goes by.
        let mut resolved = self
            .resolve(&call.environment_id)
            .await
            .map_err(unresolved)?;
        let mut refreshed = false;
        let answer = self
            .call_as(call, &call.tool, &mut resolved, &mut refreshed)
            .await;
        // A peer from before the `conn_*` rename knows its tools only by their `t3_*` names.
        if let Err(Answered::Refused(refused)) = &answer
            && let Some(rest) = call.tool.strip_prefix("conn_")
            && refused.message == format!("Tool '{}' not found", call.tool)
        {
            return self
                .call_as(call, &format!("t3_{rest}"), &mut resolved, &mut refreshed)
                .await;
        }
        answer
    }

    /// One `tools/call` of `call` on the peer at `resolved`, under the tool name `tool`. A 401
    /// drops the sessions in memory; where Orbit serves this server, a fresh held session from
    /// Orbit gets one more try, once per call (`refreshed`), and replaces `resolved`.
    async fn call_as(
        self: &Arc<Self>,
        call: &PeerCall,
        tool: &str,
        resolved: &mut Resolved,
        refreshed: &mut bool,
    ) -> Result<Value, Answered> {
        let id = call.environment_id.as_str();
        match self.call_at(call, tool, resolved).await {
            Err(Attempt::Unauthorized) => {}
            other => return self.settled(id, resolved, other),
        }
        self.forget_sessions(id);
        self.forget_held(id, &resolved.token);
        let refused_too = || {
            Answered::Failed(failure(
                "capability_denied",
                format!(
                    "{id} refused a fresh session from Orbit too. Check this Node's node access in Orbit, then try again."
                ),
            ))
        };
        if *refreshed {
            return Err(match resolved.source {
                Source::Orbit => refused_too(),
                Source::Link => Answered::Failed(failure("capability_denied", NO_LONGER_ACCEPTED)),
            });
        }
        if self.orbit_gateway().await.is_none() {
            return Err(Answered::Failed(failure(
                "capability_denied",
                NO_LONGER_ACCEPTED,
            )));
        }
        *refreshed = true;
        let fresh = match self.orbit_session(id, Some(&resolved.token)).await {
            Ok(fresh) => fresh,
            // Orbit does not know it: the stored link's refusal is the news.
            Err(error) if error.reason == "unknown_link" && resolved.source == Source::Link => {
                return Err(Answered::Failed(failure(
                    "capability_denied",
                    NO_LONGER_ACCEPTED,
                )));
            }
            Err(error) => return Err(unresolved(error)),
        };
        *resolved = fresh;
        match self.call_at(call, tool, resolved).await {
            Err(Attempt::Unauthorized) => {
                self.forget_sessions(id);
                self.forget_held(id, &resolved.token);
                Err(refused_too())
            }
            other => self.settled(id, resolved, other),
        }
    }

    /// The end of one try, with its bearer struck from anything the peer echoed. A failure
    /// through Orbit's session drops that session, so the next call reads Orbit again: the
    /// environment may have moved.
    fn settled(
        &self,
        environment_id: &str,
        resolved: &Resolved,
        outcome: Result<Value, Attempt>,
    ) -> Result<Value, Answered> {
        let token = &resolved.token;
        match outcome {
            Ok(value) => Ok(redact_value(value, token)),
            Err(Attempt::Answered(answered)) => {
                if resolved.source == Source::Orbit && matches!(answered, Answered::Failed(_)) {
                    self.forget_held(environment_id, token);
                }
                Err(match answered {
                    Answered::Refused(f) => Answered::Refused(redact_failure(f, token)),
                    Answered::Failed(f) => Answered::Failed(redact_failure(f, token)),
                })
            }
            Err(Attempt::Unauthorized) => Err(Answered::Failed(failure(
                "capability_denied",
                NO_LONGER_ACCEPTED,
            ))),
        }
    }

    /// One `tools/call` of `call` at `resolved`. A token that has ended is never sent: it
    /// counts as refused, so a fresh one may follow.
    async fn call_at(
        self: &Arc<Self>,
        call: &PeerCall,
        tool: &str,
        resolved: &Resolved,
    ) -> Result<Value, Attempt> {
        if !resolved.live() {
            return Err(Attempt::Unauthorized);
        }
        let limit = (
            "t3-mode-limit",
            format!(
                "{}/{}",
                call.limits.runtime_mode, call.limits.interaction_mode
            ),
        );
        let mut headers = vec![limit.clone()];
        if let Some(sender) = &call.sender {
            let title: String = sender.title.chars().take(SENDER_TITLE_MAX_CHARS).collect();
            headers.push((
                "t3-sender-thread",
                [
                    sender.environment_id.as_str(),
                    sender.thread_id.as_str(),
                    title.as_str(),
                ]
                .map(enc)
                .join("/"),
            ));
        }
        // One session per token source too: a session opened with one bearer is not another's.
        let key = format!(
            "{} {} {}",
            call.environment_id,
            resolved.url,
            resolved.source.key()
        );
        let existing = crate::lock(&self.sessions).get(&key).cloned();
        let session = match existing {
            Some(session) => session,
            None => {
                let session = self
                    .open_session(&resolved.url, &resolved.token, &limit)
                    .await?;
                self.remember_session(&key, &session);
                session
            }
        };
        let body = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": tool, "arguments": Value::Object(call.arguments.clone())}});
        let send = |session: String| {
            let mut headers = headers.clone();
            headers.push(("mcp-session-id", session));
            headers.push(("mcp-protocol-version", PROTOCOL_VERSION.to_owned()));
            send_peer(
                Self::mcp_request(&resolved.url, &resolved.token, &body, &headers)
                    .timeout(CALL_TIMEOUT),
            )
        };
        let stopped = || Attempt::failed("orchestration_error", STOPPED_ANSWERING);
        let mut response = send(session).await.map_err(|_| stopped())?;
        // The peer keeps sessions in memory: after a restart it answers 404.
        if response.status == 404 {
            let renewed = self
                .open_session(&resolved.url, &resolved.token, &limit)
                .await?;
            self.remember_session(&key, &renewed);
            response = send(renewed).await.map_err(|_| stopped())?;
        }
        match response.status {
            401 => return Err(Attempt::Unauthorized),
            403 => {
                return Err(Attempt::failed(
                    "orchestration_error",
                    LINKED_ENVIRONMENTS_OFF_THERE,
                ));
            }
            200 => {}
            status => {
                return Err(Attempt::failed(
                    "orchestration_error",
                    format!("The linked environment answered HTTP {status}."),
                ));
            }
        }
        let unexpected = || {
            Attempt::failed(
                "orchestration_error",
                "The linked environment answered in an unexpected shape.",
            )
        };
        let reply: Value =
            serde_json::from_str(&response_json(&response)).map_err(|_| unexpected())?;
        if let Some(message) = reply.get("error").and_then(|e| e["message"].as_str()) {
            return Err(Answered::Refused(failure("invalid_request", message)).into());
        }
        let Some(result) = reply.get("result").filter(|r| r.is_object()) else {
            return Err(Attempt::failed(
                "invalid_request",
                "The linked environment returned no result.",
            ));
        };
        let Some(content) = result["content"].as_array() else {
            return Err(unexpected());
        };
        let text: String = content
            .iter()
            .map(|part| part["text"].as_str().unwrap_or_default())
            .collect();
        if result["isError"] == true {
            // A refusal keeps the peer's own code, so the agent sees why it was refused.
            let refused = serde_json::from_str::<Value>(&text).ok().and_then(|v| {
                let code = v["code"].as_str()?;
                let message = v["message"].as_str()?;
                (conn_mcp_failure_code(code) == code).then(|| failure(code, message))
            });
            return Err(Answered::Refused(refused.unwrap_or_else(|| {
                failure(
                    "orchestration_error",
                    if text.is_empty() {
                        "The linked environment refused the call.".to_owned()
                    } else {
                        text.clone()
                    },
                )
            }))
            .into());
        }
        // Decoded with the tool's success shape, as `PeerMcpClient` does: `{}` for a launch is
        // not a launch.
        serde_json::from_str::<Value>(&text)
            .ok()
            .filter(|value| conn_mcp::tool_result_matches(&call.tool, value))
            .ok_or_else(|| {
                Attempt::failed(
                    "orchestration_error",
                    "The linked environment's answer did not match this version. Update both environments.",
                )
            })
    }

    fn remember_session(&self, key: &str, session: &str) {
        let mut sessions = crate::lock(&self.sessions);
        if !sessions.contains_key(key)
            && sessions.len() >= MAX_SESSIONS
            && let Some(old) = sessions.keys().next().cloned()
        {
            sessions.remove(&old);
        }
        sessions.insert(key.to_owned(), session.to_owned());
    }

    /// The stored link, without asking the peer.
    async fn get(&self, environment_id: &str) -> Result<Option<Row>, PeerLinkError> {
        self.read_row(environment_id).await
    }

    /// What `/mcp` knows of `environment_id` without asking it, as calls would use it: Orbit's
    /// held session in memory (full access), else the stored link while it lasts, else Orbit's
    /// listing (full access), else the expired link.
    async fn info(&self, environment_id: &str) -> Result<Option<LinkInfo>, PeerLinkError> {
        let orbit = |label: String| LinkInfo {
            label,
            access: "full-access".to_owned(),
            expired: false,
        };
        if let Some(held) = self.cached_held(environment_id) {
            return Ok(Some(orbit(held.label)));
        }
        let row = self.get(environment_id).await?;
        let now = now_ms();
        let info = |r: Row| LinkInfo {
            expired: r.expired(now),
            label: r.label,
            access: r.access,
        };
        // A stored link calls can use: unexpired, with its token. Without Orbit it is still what
        // this environment knows.
        let mut tokenless = false;
        if let Some(row) = row.clone().filter(|r| !r.expired(now)) {
            if self.orbit_gateway().await.is_none() || self.has_token(&row).await {
                return Ok(Some(info(row)));
            }
            tokenless = true;
        }
        if environment_id != self.own_id()
            && let Some(gateway) = self.orbit_gateway().await
            && let Ok(Ok(environments)) =
                tokio::time::timeout(ORBIT_LIST_TIMEOUT, gateway.environments()).await
            && let Some(found) = environments
                .into_iter()
                .find(|e| e.environment_id == environment_id)
        {
            return Ok(Some(orbit(found.label)));
        }
        // A link without its token is no way in, and Orbit knows none either.
        if tokenless {
            return Ok(None);
        }
        Ok(row.map(info))
    }

    /// Whether the stored link's token is still in the secret store.
    async fn has_token(&self, row: &Row) -> bool {
        let secret = row.secret_name.clone();
        self.blocking(move |_, dir| {
            conn_support::secret_store::read(&dir, &secret).map_err(storage)
        })
        .await
        .ok()
        .flatten()
        .is_some()
    }

    /// A stored link that has not expired.
    async fn usable_link(&self, environment_id: &str) -> Result<Option<Row>, PeerLinkError> {
        Ok(self
            .read_row(environment_id)
            .await?
            .filter(|r| !r.expired(now_ms())))
    }

    /// Runs [`Self::extend_links`] now and then once a day, for the life of the server. Where
    /// Orbit may serve this server but has not registered it yet, checks for that now and
    /// then, so Linked environments turns on once it has.
    pub fn start_upkeep(self: &Arc<Self>) {
        if self.orbit.is_some() && !self.orbit_active() {
            let links = self.clone();
            tokio::spawn(async move {
                while links.orbit_gateway().await.is_none() {
                    tokio::time::sleep(ORBIT_CHECK_INTERVAL).await;
                }
            });
        }
        let links = self.clone();
        tokio::spawn(async move {
            let mut every_day = tokio::time::interval(UPKEEP_INTERVAL);
            // A paused container must not run a burst of missed passes on resume.
            every_day.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                every_day.tick().await;
                links.extend_links().await;
            }
        });
    }

    /// Asks each peer to make a link that ends within a year last until revoked, so links
    /// made before `until-revoked` existed need no re-pair. A failure changes nothing; the
    /// next pass tries again.
    pub(crate) async fn extend_links(&self) {
        let rows = match self.read_rows().await {
            Ok(rows) => rows,
            Err(error) => return eprintln!("conn-server: peer link upkeep: {}", error.message),
        };
        let now = now_ms();
        for row in rows {
            if row.expired(now) || row.expires_at_ms > now.saturating_add(EXTEND_WITHIN_MS) {
                continue;
            }
            let secret = row.secret_name.clone();
            let token = self
                .blocking(move |_, dir| {
                    conn_support::secret_store::read(&dir, &secret).map_err(storage)
                })
                .await
                .ok()
                .flatten()
                .and_then(|b| String::from_utf8(b).ok());
            let Some(token) = token else { continue };
            let mut extended = None;
            for url in &row.urls {
                // The bearer goes only to an address that answers as this link's peer.
                if self
                    .answers_as(url.clone(), row.environment_id.clone())
                    .await
                    .is_none()
                {
                    eprintln!(
                        "conn-server: peer link {} not extended at {url}: it does not answer as that environment",
                        row.environment_id
                    );
                    continue;
                }
                match extend_at(url, &token).await {
                    Ok(expires_at_ms) => {
                        extended = Some(expires_at_ms);
                        break;
                    }
                    Err(why) => eprintln!(
                        "conn-server: peer link {} not extended at {url}: {why}",
                        row.environment_id
                    ),
                }
            }
            let Some(expires_at_ms) = extended else {
                continue;
            };
            let (id, secret) = (row.environment_id, row.secret_name);
            let saved = self
                .change(move |rows| {
                    // A link replaced meanwhile has a new secret, and keeps its own end.
                    if let Some(row) = rows
                        .iter_mut()
                        .find(|r| r.environment_id == id && r.secret_name == secret)
                    {
                        row.expires_at_ms = row.expires_at_ms.max(expires_at_ms);
                    }
                })
                .await;
            if let Err(error) = saved {
                eprintln!("conn-server: peer link upkeep: {}", error.message);
            }
        }
    }
}

/// How often [`PeerLinks::extend_links`] runs.
const UPKEEP_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
/// Links that end sooner than this get extended.
const EXTEND_WITHIN_MS: u64 = 365 * 24 * 60 * 60 * 1000;
/// The first Conn Server whose `extend` takes a peer link's own MCP bearer.
const MIN_SELF_EXTEND_VERSION: (u64, u64, u64) = (0, 5, 1);

/// Extends the link's session at `url` to `until-revoked`, after the `/health` gate. Returns
/// the new end the peer reports.
async fn extend_at(url: &str, token: &str) -> Result<u64, String> {
    let health = send_peer(
        HttpRequest::new(Method::GET, format!("{url}/health")).timeout(LIST_PROBE_TIMEOUT),
    )
    .await
    .map_err(|e| format!("/health: {e}"))?;
    if health.status != 200 {
        return Err(format!("/health answered {}", health.status));
    }
    let health: Value = serde_json::from_slice(&health.body).unwrap_or_default();
    let supported = health["version"]
        .as_str()
        .and_then(parse_version)
        .is_some_and(|(core, prerelease)| {
            core > MIN_SELF_EXTEND_VERSION || (core == MIN_SELF_EXTEND_VERSION && !prerelease)
        });
    if health["server"] != "conn-server" || !supported {
        let (major, minor, patch) = MIN_SELF_EXTEND_VERSION;
        return Err(format!(
            "the peer runs {} {}, not conn-server {major}.{minor}.{patch} or later",
            health["server"], health["version"]
        ));
    }
    let reply = send_peer(
        HttpRequest::new(Method::POST, format!("{url}/api/auth/clients/extend"))
            .header("content-type", "application/json")
            .secret_header("authorization", "Bearer ", Secret::new(token))
            .body(
                json!({"sessionTtl": "until-revoked"})
                    .to_string()
                    .into_bytes(),
            )
            .timeout(Duration::from_secs(30)),
    )
    .await
    .map_err(|e| format!("extend: {e}"))?;
    if reply.status != 200 {
        return Err(format!("extend answered {}", reply.status));
    }
    let body: Value = serde_json::from_slice(&reply.body).unwrap_or_default();
    body["expiresAt"]
        .as_str()
        .and_then(conn_support::time::millis_from_iso)
        .and_then(|ms| u64::try_from(ms).ok())
        .ok_or_else(|| "extend answered without expiresAt".to_owned())
}

/// `major.minor.patch` of a SemVer version, and whether it is a pre-release. Build metadata
/// (`+…`) is ignored, as SemVer orders it. A pre-release sorts before its release.
fn parse_version(text: &str) -> Option<((u64, u64, u64), bool)> {
    let text = text.split_once('+').map_or(text, |(version, _)| version);
    let (core, prerelease) = match text.split_once('-') {
        Some((core, pre)) if !pre.is_empty() => (core, true),
        Some(_) => return None,
        None => (text, false),
    };
    let mut parts = core.split('.').map(|p| p.parse::<u64>().ok());
    let version = (parts.next()??, parts.next()??, parts.next()??);
    parts.next().is_none().then_some((version, prerelease))
}

/// The addresses a link tries, every one in the order given (`[url, ...alternateUrls]`);
/// the origins they reach are kept once each.
fn link_addresses(input: &LinkInput) -> Vec<String> {
    std::iter::once(&input.url)
        .chain(input.alternate_urls.iter().flatten())
        .cloned()
        .collect()
}

/// Why one descriptor request did not answer as a T3 environment.
enum Probed {
    Http(HttpError),
    NotT3,
}

impl Probed {
    /// A certificate this machine rejected: trying again would not change it.
    fn rejected_certificate(&self) -> bool {
        matches!(
            self,
            Probed::Http(
                HttpError::Connect { message, .. } | HttpError::Transport { message, .. }
            ) if message.to_ascii_lowercase().contains("certificate")
        )
    }
}

/// The `ExecutionEnvironmentDescriptor` a 200 answer carries, when it has every field the
/// contract requires (`packages/contracts/src/environment.ts`).
fn descriptor_of(response: &HttpResponse) -> Option<Value> {
    if response.status != 200 {
        return None;
    }
    let descriptor: Value = serde_json::from_slice(&response.body).ok()?;
    let text = |key: &str| {
        descriptor[key]
            .as_str()
            .is_some_and(|value| !value.trim().is_empty())
    };
    let platform = &descriptor["platform"];
    let platform_ok = platform["os"]
        .as_str()
        .is_some_and(|os| matches!(os, "darwin" | "linux" | "windows" | "unknown"))
        && platform["arch"]
            .as_str()
            .is_some_and(|arch| matches!(arch, "arm64" | "x64" | "other"));
    (text("environmentId")
        && text("label")
        && text("serverVersion")
        && platform_ok
        && descriptor["capabilities"].is_object())
    .then_some(descriptor)
}

/// One address checked in `answering_as`, by its place in the list.
type Checked = (usize, Result<(String, Value), PeerLinkError>);

/// A stored link (optionally using a held session), or an Orbit environment with its stored
/// link, if any.
enum Listed {
    Link(Row, Option<Held>),
    Orbit(OrbitEnvironment, Option<Row>),
}

impl Listed {
    /// Listings run by name, then id.
    fn order(&self) -> (&str, &str) {
        match self {
            Listed::Link(row, _) => (&row.label, &row.environment_id),
            Listed::Orbit(environment, _) => (&environment.label, &environment.environment_id),
        }
    }
}

/// A card being answered; dropped, it frees the card for another answer.
struct Reservation {
    peers: Arc<PeerLinks>,
    item: String,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        crate::lock(&self.peers.answering).remove(&self.item);
    }
}

/// A forwarded call's end: the peer refused (the link works) or the call failed.
enum Answered {
    Refused(PeerFailure),
    Failed(PeerFailure),
}

/// One try at a peer: its end, or a 401 that a fresh session may get past.
enum Attempt {
    Answered(Answered),
    Unauthorized,
}

impl Attempt {
    fn failed(code: &str, message: impl Into<String>) -> Self {
        Attempt::Answered(Answered::Failed(failure(code, message)))
    }
}

impl From<Answered> for Attempt {
    fn from(answered: Answered) -> Self {
        Attempt::Answered(answered)
    }
}

/// A way in that could not be found, as the agent hears it.
fn unresolved(error: PeerLinkError) -> Answered {
    let code = match error.reason {
        "unknown_link" => "invalid_request",
        "expired" | "incompatible" | "node_access" => "capability_denied",
        _ => "orchestration_error",
    };
    Answered::Failed(failure(code, error.message))
}

/// A session that ended before it could be used: worth another try.
fn ended_before_use(environment_id: &str) -> PeerLinkError {
    PeerLinkError::new(
        "orbit",
        format!("Orbit's session on {environment_id} ended before it was used. Try again."),
    )
}

/// `text` with the bearer `token` struck out: a peer may echo what it was sent.
fn redact(text: &str, token: &Secret) -> String {
    let token = token.expose();
    if token.is_empty() {
        text.to_owned()
    } else {
        text.replace(token, "<redacted>")
    }
}

fn redact_failure(failure: PeerFailure, token: &Secret) -> PeerFailure {
    PeerFailure {
        message: redact(&failure.message, token),
        ..failure
    }
}

/// `value` with the bearer `token` struck from every string, keys included.
fn redact_value(value: Value, token: &Secret) -> Value {
    match value {
        Value::String(text) => Value::String(redact(&text, token)),
        Value::Array(items) => {
            Value::Array(items.into_iter().map(|v| redact_value(v, token)).collect())
        }
        Value::Object(fields) => Value::Object(
            fields
                .into_iter()
                .map(|(k, v)| (redact(&k, token), redact_value(v, token)))
                .collect(),
        ),
        other => other,
    }
}

fn failure(code: &str, message: impl Into<String>) -> PeerFailure {
    PeerFailure {
        code: code.to_owned(),
        message: message.into(),
    }
}

/// The failure code as `/mcp` keeps it; an unknown one becomes `orchestration_error`.
fn conn_mcp_failure_code(code: &str) -> &str {
    const CODES: &[&str] = &[
        "capability_denied",
        "parent_not_active",
        "provider_unavailable",
        "model_unavailable",
        "runtime_mode_escalation_denied",
        "interaction_mode_escalation_denied",
        "task_not_found",
        "task_not_cancellable",
        "thread_not_found",
        "run_not_found",
        "thread_not_sendable",
        "thread_not_interruptible",
        "invalid_request",
        "orchestration_error",
        "thread_credential_required",
        "target_required",
    ];
    CODES.iter().find(|c| **c == code).copied().unwrap_or("")
}

fn read_file(file: &std::path::Path) -> Result<Vec<Row>, PeerLinkError> {
    match std::fs::read(file) {
        Ok(bytes) => serde_json::from_slice::<LinksFile>(&bytes)
            .map(|f| f.links)
            .map_err(storage),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(storage(error)),
    }
}

/// A T3 peer link as `t3_carry.rs` reads it from `peer_environment_links`. Its token stays
/// where T3 put it, `secret_name` in the shared secret store.
pub(crate) struct T3PeerLink {
    pub environment_id: String,
    pub secret_name: String,
    pub label: String,
    pub urls: Vec<String>,
    pub access: String,
    pub linked_at_ms: u64,
    pub expires_at_ms: u64,
    pub last_reached_at_ms: Option<u64>,
    pub last_error: Option<String>,
}

/// Writes `peer-links.json` in `state_dir` from a T3 server's links, in T3's listing order.
pub(crate) fn write_t3_import(
    state_dir: &std::path::Path,
    links: Vec<T3PeerLink>,
) -> Result<(), String> {
    let rows = links
        .into_iter()
        .take(MAX_LINKS)
        .map(|l| Row {
            environment_id: l.environment_id,
            secret_name: l.secret_name,
            label: l.label,
            urls: l.urls,
            access: l.access,
            linked_at_ms: l.linked_at_ms,
            expires_at_ms: l.expires_at_ms,
            last_reached_at_ms: l.last_reached_at_ms,
            last_error: l.last_error,
        })
        .collect();
    write_file(&state_dir.join(FILE), rows).map_err(|e| e.message)
}

fn write_file(file: &std::path::Path, links: Vec<Row>) -> Result<(), PeerLinkError> {
    let bytes = serde_json::to_vec_pretty(&LinksFile { version: 1, links }).map_err(storage)?;
    conn_support::fs::write_private(file, &bytes).map_err(storage)
}

// ---- Link cards (`PeerLinkRequests.ts`) ----

fn link_target(card: &Value) -> String {
    card["url"]
        .as_str()
        .or(card["environmentId"].as_str())
        .unwrap_or("a machine")
        .to_owned()
}

/// What the answer tells the agent; never the pairing code.
fn outcome_notice(card: &Value, outcome: &Map<String, Value>) -> (String, Value) {
    let target = link_target(card);
    match outcome.get("linkStatus").and_then(Value::as_str) {
        Some("linked") => {
            let label = outcome
                .get("linkedLabel")
                .and_then(Value::as_str)
                .map_or_else(|| target.clone(), str::to_owned);
            (
                format!(
                    "The user linked {label} with {} access. Pass environmentId {} to act there.",
                    outcome
                        .get("linkedAccess")
                        .and_then(Value::as_str)
                        .unwrap_or_default(),
                    outcome
                        .get("linkedEnvironmentId")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                ),
                json!({"source": {"kind": "background_task"}, "outcome": "completed", "summary": format!("Linked {label}")}),
            )
        }
        Some("failed") => (
            format!(
                "Linking {target} failed: {}. Use Orbit to manage node grants and sessions.",
                outcome
                    .get("failure")
                    .and_then(Value::as_str)
                    .unwrap_or("the other environment refused")
            ),
            json!({"source": {"kind": "background_task"}, "outcome": "failed", "summary": format!("Could not link {target}")}),
        ),
        _ => (
            format!("The user declined to link {target}."),
            json!({"source": {"kind": "background_task"}, "outcome": "cancelled", "summary": format!("Declined to link {target}")}),
        ),
    }
}

fn linked_outcome(link: &Row) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("linkStatus".into(), json!("linked"));
    out.insert("linkedEnvironmentId".into(), json!(link.environment_id));
    out.insert("linkedLabel".into(), json!(link.label));
    out.insert("linkedAccess".into(), json!(link.access));
    out
}

fn failed_outcome(message: &str) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("linkStatus".into(), json!("failed"));
    out.insert("failure".into(), json!(message));
    out
}

/// `PeerLinkRequestError`.
pub fn request_error(reason: &str) -> Value {
    json!({"_tag": "PeerLinkRequestError", "reason": reason})
}

impl PeerLinks {
    async fn read_card(&self, thread_id: &str, item_id: &str) -> Result<Option<Value>, String> {
        let projection = self
            .engine
            .get_thread_projection(conn_contract::ThreadId::from(thread_id))
            .await
            .map_err(|e| format!("{e:?}"))?;
        if !projection["thread"]["deletedAt"].is_null() {
            return Ok(None);
        }
        Ok(projection["turnItems"].as_array().and_then(|items| {
            items
                .iter()
                .find(|i| i["id"] == item_id && i["type"] == "link_request")
                .cloned()
        }))
    }

    /// Records a card with `outcome`; only the answer that closes it carries `wake`.
    async fn record_card(
        &self,
        card: &Value,
        outcome: &Map<String, Value>,
        command_id: String,
        wake: bool,
    ) -> Result<(), String> {
        let mut command = json!({
            "commandId": command_id,
            "threadId": card["threadId"],
            "runId": card["runId"],
            "nodeId": card["nodeId"],
            "turnItemId": card["id"],
            "reason": card["reason"].as_str().unwrap_or_default(),
        });
        for key in ["url", "environmentId", "hint", "requestedAccess"] {
            if let Some(value) = card.get(key).filter(|v| !v.is_null()) {
                command[key] = value.clone();
            }
        }
        for (key, value) in outcome {
            command[key] = value.clone();
        }
        let own = card["id"].as_str().unwrap_or_default();
        let answering: Vec<String> = crate::lock(&self.answering)
            .iter()
            .filter(|id| id.as_str() != own)
            .cloned()
            .collect();
        command["answeringTurnItemIds"] = json!(answering);
        if wake {
            let (text, notification) = outcome_notice(card, outcome);
            command["wake"] = json!({
                "messageId": format!("message:link-request:{}", card["id"].as_str().unwrap_or_default()),
                "text": text,
                "notification": notification,
            });
        }
        self.engine.record_link_request(command).await
    }

    /// `PeerLinkRequests.answer`: links the machine the user picked and tells the agent.
    pub async fn answer(self: &Arc<Self>, input: Value) -> Result<(), Value> {
        let thread = input["threadId"].as_str().unwrap_or_default().to_owned();
        let item = input["turnItemId"].as_str().unwrap_or_default().to_owned();
        {
            let mut answering = crate::lock(&self.answering);
            if answering.contains(&item) || answering.len() >= MAX_ANSWERING {
                // A second answer racing on one card must not link twice.
                return Err(request_error("already_answered"));
            }
            answering.insert(item.clone());
        }
        let reservation = Reservation {
            peers: self.clone(),
            item: item.clone(),
        };
        // Its own task: once linking may spend the pairing code, the answer finishes and its
        // outcome is recorded even when the client that sent it goes away.
        let this = self.clone();
        let answer = input["answer"].clone();
        tokio::spawn(async move {
            let _reservation = reservation;
            this.answer_card(&thread, &item, &answer).await
        })
        .await
        .unwrap_or_else(|_| Err(request_error("record_failed")))
    }

    async fn answer_card(
        self: &Arc<Self>,
        thread: &str,
        item: &str,
        answer: &Value,
    ) -> Result<(), Value> {
        let card = self
            .read_card(thread, item)
            .await
            .map_err(|_| request_error("load_failed"))?;
        let Some(card) = card.filter(|c| c["runId"].is_string() && c["nodeId"].is_string()) else {
            return Err(request_error("not_found"));
        };
        if card["linkStatus"] != "pending" {
            return Err(request_error("already_answered"));
        }
        let outcome = if card["url"].is_string()
            && card["environmentId"].is_string()
            && answer["type"] == "link"
            && answer["environmentId"].is_string()
        {
            failed_outcome("This request is from before an update. Ask for the link again.")
        } else {
            match answer["type"].as_str() {
                Some("use-existing") => {
                    let id = answer["environmentId"].as_str().unwrap_or_default();
                    match self.usable_link(id).await {
                        Ok(Some(link)) => linked_outcome(&link),
                        Ok(None) => failed_outcome(
                            "That environment is no longer linked here, or its link expired. Link it again.",
                        ),
                        Err(error) => failed_outcome(&error.message),
                    }
                }
                Some("link") => {
                    let urls: Vec<String> = answer["urls"]
                        .as_array()
                        .map(|u| {
                            u.iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect()
                        })
                        .unwrap_or_default();
                    let input = LinkInput {
                        url: urls.first().cloned().unwrap_or_default(),
                        alternate_urls: urls
                            .get(1..)
                            .filter(|rest| !rest.is_empty())
                            .map(<[String]>::to_vec),
                        pairing_code: answer["pairingCode"]
                            .as_str()
                            .unwrap_or_default()
                            .to_owned(),
                        access: answer["access"].as_str().unwrap_or_default().to_owned(),
                        expected_environment_id: answer["environmentId"]
                            .as_str()
                            .map(str::to_owned),
                        expected_label: answer["label"].as_str().map(str::to_owned),
                    };
                    match self.link(input).await {
                        Ok(link) => {
                            let mut out = Map::new();
                            out.insert("linkStatus".into(), json!("linked"));
                            out.insert("linkedEnvironmentId".into(), link["environmentId"].clone());
                            out.insert("linkedLabel".into(), link["label"].clone());
                            out.insert("linkedAccess".into(), link["access"].clone());
                            out
                        }
                        Err(error) => failed_outcome(&error.message),
                    }
                }
                _ => {
                    let mut out = Map::new();
                    out.insert("linkStatus".into(), json!("declined"));
                    out
                }
            }
        };
        let status = outcome
            .get("linkStatus")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        self.record_card(
            &card,
            &outcome,
            format!("link-request:{item}:{status}"),
            true,
        )
        .await
        .map_err(|_| request_error("record_failed"))
    }
}

/// `/mcp`'s view of the links.
#[derive(Debug)]
pub struct McpPeers(pub Arc<PeerLinks>);

impl Peers for McpPeers {
    fn enabled(&self) -> bool {
        self.0.enabled()
    }

    fn list(&self) -> BoxFuture<'_, Result<Vec<Value>, String>> {
        Box::pin(async move { self.0.list().await.map_err(|e| e.message) })
    }

    fn get(&self, environment_id: &str) -> BoxFuture<'_, Result<Option<LinkInfo>, String>> {
        let id = environment_id.to_owned();
        Box::pin(async move { self.0.info(&id).await.map_err(|e| e.message) })
    }

    fn unlink(&self, environment_id: &str) -> BoxFuture<'_, Result<bool, String>> {
        let id = environment_id.to_owned();
        Box::pin(async move { self.0.unlink(&id).await.map_err(|e| e.message) })
    }

    fn call(&self, call: PeerCall) -> BoxFuture<'_, Result<Value, PeerFailure>> {
        Box::pin(async move { self.0.call(call).await })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Peer links on a fresh state folder with links on, and an engine whose thread has an
    /// active run (the fake provider's `hang`). Returns the links and that thread's id.
    async fn links_with_a_running_thread(name: &str) -> (Arc<PeerLinks>, String) {
        let dir =
            std::env::temp_dir().join(format!("conn-peers-{name}-{}", conn_support::uuid_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("settings.json"),
            r#"{"linkedEnvironmentsEnabled":true}"#,
        )
        .unwrap();
        let environment = Arc::new(
            Environment::load(&dir, Some("Here".into()), dir.clone(), Default::default()).unwrap(),
        );
        let mut config = conn_engine::EngineConfig::new(dir.join("engine.sqlite"));
        config.projects = vec![conn_engine::ProjectConfig {
            title: "P".into(),
            workspace_root: "/tmp/conn-peers-p".into(),
        }];
        let fake: Arc<dyn conn_provider::Provider> =
            Arc::new(conn_engine::fake::FakeProvider::new("claudeAgent"));
        config.provider_set = Some(conn_provider::ProviderSet::from(vec![fake]));
        let engine: Arc<dyn Engine> = Arc::new(conn_engine::SqliteEngine::open(config).unwrap());
        let launched = engine
            .launch_thread(json!({
                "commandId": "launch", "threadId": "thread:card",
                "projectId": conn_engine::SqliteEngine::project_id_for("/tmp/conn-peers-p"),
                "title": "Agent", "runtimeMode": "full-access", "interactionMode": "default",
                "modelSelection": {"instanceId": "claudeAgent", "model": "claude-haiku-5-5"},
                "workspaceStrategy": {"type": "root"},
                "initialMessage": {"messageId": "m", "text": "hang", "attachments": []},
            }))
            .await
            .unwrap();
        let thread = launched["projection"]["thread"]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        (PeerLinks::new(environment, engine), thread)
    }

    /// A loopback port that accepts connections and never answers; counts those open at once.
    async fn silent_peer(
        open: Arc<std::sync::atomic::AtomicUsize>,
        most: Arc<std::sync::atomic::AtomicUsize>,
    ) -> String {
        use std::sync::atomic::Ordering;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let now = open.fetch_add(1, Ordering::SeqCst) + 1;
                most.fetch_max(now, Ordering::SeqCst);
                let open = open.clone();
                tokio::spawn(async move {
                    use tokio::io::AsyncReadExt;
                    let mut buf = [0u8; 1024];
                    while matches!(socket.read(&mut buf).await, Ok(n) if n > 0) {}
                    open.fetch_sub(1, Ordering::SeqCst);
                });
            }
        });
        format!("http://{addr}")
    }

    /// A good `ExecutionEnvironmentDescriptor` for `environmentId` `environment:peer`.
    fn good_descriptor() -> Value {
        json!({
            "environmentId": "environment:peer", "label": "Peer",
            "platform": {"os": "linux", "arch": "x64"}, "serverVersion": "0.0.46",
            "capabilities": {"mcpModeLimitHeader": true, "linkFence": true},
        })
    }

    /// A loopback peer: `GET /.well-known/t3/environment` answers the next of `descriptors`
    /// (the last one repeats) and counts the requests; `POST /mcp` opens a session and answers
    /// `tools/call` with `tool_text` as its one text part.
    async fn fake_peer(
        descriptors: Vec<(u16, String)>,
        tool_text: &'static str,
    ) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        fake_peer_with(
            descriptors,
            Arc::new(move |_| {
                json!({"jsonrpc": "2.0", "id": 1, "result": {
                    "content": [{"type": "text", "text": tool_text}],
                }})
            }),
        )
        .await
    }

    /// `fake_peer`, with `reply` building the whole `tools/call` answer from the tool name.
    /// `GET /health` answers `reply("health")`, with the HTTP status in its `_status` field
    /// (default 200). `POST /api/auth/clients/extend` calls
    /// `reply("extend")`; it answers 401 without `Authorization: Bearer token` and the body
    /// `{"sessionTtl":"until-revoked"}`, then that reply, or 500 for `null`.
    async fn fake_peer_with(
        descriptors: Vec<(u16, String)>,
        reply: Arc<dyn Fn(&str) -> Value + Send + Sync>,
    ) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        fake_peer_auth(descriptors, reply, Arc::new(|_| true)).await
    }

    /// `fake_peer_with`, where `POST /mcp` answers 401 unless `accepts` takes its bearer.
    async fn fake_peer_auth(
        descriptors: Vec<(u16, String)>,
        reply: Arc<dyn Fn(&str) -> Value + Send + Sync>,
        accepts: Arc<dyn Fn(&str) -> bool + Send + Sync>,
    ) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::Ordering;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let probes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = probes.clone();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let (counted, descriptors, reply, accepts) = (
                    counted.clone(),
                    descriptors.clone(),
                    reply.clone(),
                    accepts.clone(),
                );
                tokio::spawn(async move {
                    let mut bytes = Vec::new();
                    let mut buf = [0u8; 4096];
                    let (head, body) = loop {
                        let n = socket.read(&mut buf).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        bytes.extend_from_slice(&buf[..n]);
                        let text = String::from_utf8_lossy(&bytes).into_owned();
                        if let Some((head, body)) = text.split_once("\r\n\r\n") {
                            let length = head
                                .lines()
                                .find_map(|l| {
                                    l.to_ascii_lowercase()
                                        .strip_prefix("content-length:")
                                        .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                                })
                                .unwrap_or(0);
                            if body.len() >= length {
                                break (head.to_owned(), body.to_owned());
                            }
                        }
                    };
                    let (status, content_type, extra, reply) = if head.starts_with("GET /health ") {
                        let health = reply("health");
                        let status = health["_status"].as_u64().map_or(200, |s| s as u16);
                        (status, "application/json", "", health.to_string())
                    } else if head.starts_with("GET ") {
                        let n = counted.fetch_add(1, Ordering::SeqCst);
                        let (status, body) = descriptors[n.min(descriptors.len() - 1)].clone();
                        (status, "application/json", "", body)
                    } else if head.starts_with("POST /api/auth/clients/extend ") {
                        let answer = reply("extend");
                        let bearer = head.lines().any(|l| {
                            l.split_once(':').is_some_and(|(name, value)| {
                                name.eq_ignore_ascii_case("authorization")
                                    && value.trim() == "Bearer token"
                            })
                        });
                        let asked = serde_json::from_str::<Value>(&body).ok()
                            == Some(json!({"sessionTtl": "until-revoked"}));
                        match answer {
                            _ if !(bearer && asked) => (401, "application/json", "", String::new()),
                            Value::Null => (500, "application/json", "", String::new()),
                            answer => (200, "application/json", "", answer.to_string()),
                        }
                    } else if !accepts(
                        head.lines()
                            .find_map(|l| {
                                let (name, value) = l.split_once(':')?;
                                name.eq_ignore_ascii_case("authorization")
                                    .then(|| value.trim().trim_start_matches("Bearer ").to_owned())
                            })
                            .unwrap_or_default()
                            .as_str(),
                    ) {
                        (401, "application/json", "", String::new())
                    } else {
                        let request: Value = serde_json::from_str(&body).unwrap_or_default();
                        match request["method"].as_str() {
                            Some("initialize") => (
                                200,
                                "application/json",
                                "mcp-session-id: s1\r\n",
                                json!({"jsonrpc": "2.0", "id": 0, "result": {}}).to_string(),
                            ),
                            Some("tools/call") => (
                                200,
                                "application/json",
                                "",
                                reply(request["params"]["name"].as_str().unwrap_or_default())
                                    .to_string(),
                            ),
                            _ => (202, "application/json", "", String::new()),
                        }
                    };
                    let response = format!(
                        "HTTP/1.1 {status} X\r\ncontent-type: {content_type}\r\n{extra}content-length: {}\r\nconnection: close\r\n\r\n{reply}",
                        reply.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                    let _ = socket.shutdown().await;
                });
            }
        });
        (format!("http://{addr}"), probes)
    }

    /// One 503 from a live peer is retried, as T3 retries any failure but a rejected
    /// certificate (`PeerLinks.test.ts`: "one dropped descriptor request does not list a live
    /// peer as unreachable").
    #[tokio::test(flavor = "current_thread")]
    async fn one_dropped_descriptor_request_is_retried() {
        let (peers, _) = links_with_a_running_thread("retry").await;
        let (url, probes) = fake_peer(
            vec![(503, String::new()), (200, good_descriptor().to_string())],
            "{}",
        )
        .await;
        let found = peers.probe(&url).await.unwrap();
        assert_eq!(found["environmentId"], "environment:peer");
        assert_eq!(probes.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    /// A descriptor without a required field is not a T3 environment, before any sign-in
    /// (`ExecutionEnvironmentDescriptor`: `platform` and `serverVersion` are required).
    #[tokio::test(flavor = "current_thread")]
    async fn a_descriptor_missing_required_fields_is_refused() {
        let (peers, _) = links_with_a_running_thread("descriptor").await;
        for missing in ["platform", "serverVersion"] {
            let mut descriptor = good_descriptor();
            descriptor.as_object_mut().unwrap().remove(missing);
            let (url, _) = fake_peer(vec![(200, descriptor.to_string())], "{}").await;
            let refused = peers.probe(&url).await.unwrap_err();
            assert_eq!(refused.reason, "not_a_t3_environment", "without {missing}");
        }
        let mut descriptor = good_descriptor();
        descriptor["platform"]["os"] = json!("plan9");
        let (url, _) = fake_peer(vec![(200, descriptor.to_string())], "{}").await;
        assert_eq!(
            peers.probe(&url).await.unwrap_err().reason,
            "not_a_t3_environment"
        );
    }

    /// A peer from before the `conn_*` rename answers "not found" for a `conn_*` name; the
    /// call is sent once more under its `t3_*` name. A tool unknown under both names stays
    /// refused.
    #[tokio::test(flavor = "current_thread")]
    async fn a_peer_before_the_rename_gets_the_t3_name() {
        let (peers, _) = links_with_a_running_thread("legacy").await;
        let asked = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let seen = asked.clone();
        let (url, _) = fake_peer_with(
            vec![(200, good_descriptor().to_string())],
            Arc::new(move |name| {
                seen.lock().unwrap().push(name.to_owned());
                if name == "t3_thread_read" {
                    // The old peer runs the tool: its own refusal comes back.
                    json!({"jsonrpc": "2.0", "id": 1, "result": {"isError": true,
                        "content": [{"type": "text", "text": json!({"code": "invalid_request",
                            "message": "Thread 'thread_x' was not found."}).to_string()}]}})
                } else {
                    json!({"jsonrpc": "2.0", "id": 1, "error": {"code": -32602,
                        "message": format!("Tool '{name}' not found")}})
                }
            }),
        )
        .await;
        let now = now_ms();
        peers
            .change(move |rows| {
                rows.push(Row {
                    environment_id: "environment:peer".into(),
                    secret_name: "peer-link-test".into(),
                    label: "Peer".into(),
                    urls: vec![url],
                    access: "auto".into(),
                    linked_at_ms: now,
                    expires_at_ms: now + 60_000,
                    last_reached_at_ms: None,
                    last_error: None,
                })
            })
            .await
            .unwrap();
        conn_support::secret_store::write(&peers.secrets_dir, "peer-link-test", b"token").unwrap();
        let call = |tool: &str| PeerCall {
            environment_id: "environment:peer".into(),
            tool: tool.into(),
            arguments: Map::new(),
            limits: conn_mcp::PeerLimits {
                runtime_mode: "full-access".into(),
                interaction_mode: "default".into(),
            },
            sender: None,
        };
        let read = peers.call(call("conn_thread_read")).await.unwrap_err();
        assert_eq!(read.message, "Thread 'thread_x' was not found.");
        let refused = peers.call(call("conn_thread_send")).await.unwrap_err();
        assert_eq!(refused.message, "Tool 't3_thread_send' not found");
        assert_eq!(
            *asked.lock().unwrap(),
            [
                "conn_thread_read",
                "t3_thread_read",
                "conn_thread_send",
                "t3_thread_send"
            ]
        );
    }

    /// A link that ends within a year is extended once its address answers as the link's
    /// environment and `/health` shows a release that takes the link's own bearer. Every
    /// other case leaves the stored end as it was, and a link a year or more away is not
    /// asked about.
    #[tokio::test(flavor = "current_thread")]
    async fn links_near_their_end_extend_themselves() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let (peers, _) = links_with_a_running_thread("extend").await;
        let later = "2036-11-24T00:00:00.000Z";
        let later_ms = conn_support::time::millis_from_iso(later).unwrap() as u64;
        let good = json!({"sessionId": "s", "expiresAt": later});
        let earlier = json!({"sessionId": "s", "expiresAt": "2020-01-01T00:00:00.000Z"});
        struct Case {
            name: &'static str,
            answers_as: &'static str,
            server: &'static str,
            version: &'static str,
            extend: Value,
            bearer: &'static [u8],
            health_status: u16,
            far: bool,
            extends: bool,
        }
        let case = |name, version, extends| Case {
            name,
            answers_as: name,
            server: "conn-server",
            version,
            extend: good.clone(),
            bearer: b"token",
            health_status: 200,
            far: false,
            extends,
        };
        let cases = [
            case("current", "0.5.1", true),
            case("build", "0.5.1+build.1", true),
            case("next-patch", "0.5.2", true),
            case("next-major-rc", "1.0.0-rc.1", true),
            case("rc", "0.5.1-rc.1", false),
            case("old", "0.4.2", false),
            // 0.5.0 has until-revoked, but its extend refuses a link's own MCP bearer.
            case("until-revoked-only", "0.5.0", false),
            case("bad-version", "0.5.1-", false),
            Case {
                server: "t3",
                ..case("t3", "9.9.9", false)
            },
            Case {
                extend: Value::Null,
                ..case("failing", "0.5.1", false)
            },
            Case {
                extend: earlier.clone(),
                ..case("earlier", "0.5.1", false)
            },
            Case {
                bearer: b"other",
                ..case("wrong-bearer", "0.5.1", false)
            },
            Case {
                answers_as: "someone-else",
                ..case("elsewhere", "0.5.1", false)
            },
            Case {
                health_status: 503,
                ..case("unhealthy", "0.5.1", false)
            },
            Case {
                far: true,
                ..case("far", "0.5.1", false)
            },
        ];
        let now = now_ms();
        let mut expected = Vec::new();
        for case in cases {
            let posts = Arc::new(AtomicUsize::new(0));
            let (health, extend, counted) = (
                json!({"status": "ok", "server": case.server, "version": case.version,
                    "_status": case.health_status}),
                case.extend,
                posts.clone(),
            );
            let mut descriptor = good_descriptor();
            descriptor["environmentId"] = json!(format!("environment:{}", case.answers_as));
            let (url, _) = fake_peer_with(
                vec![(200, descriptor.to_string())],
                Arc::new(move |name| {
                    if name == "health" {
                        return health.clone();
                    }
                    counted.fetch_add(1, Ordering::SeqCst);
                    extend.clone()
                }),
            )
            .await;
            let ends = now + if case.far { EXTEND_WITHIN_MS } else { 0 } + 60_000;
            let secret = format!("peer-link-{}", case.name);
            conn_support::secret_store::write(&peers.secrets_dir, &secret, case.bearer).unwrap();
            let id = format!("environment:{}", case.name);
            let end = if case.extends { later_ms } else { ends };
            expected.push((id.clone(), end, posts));
            peers
                .change(move |rows| {
                    rows.push(Row {
                        environment_id: id,
                        secret_name: secret,
                        label: case.name.into(),
                        urls: vec![url],
                        access: "auto".into(),
                        linked_at_ms: now,
                        expires_at_ms: ends,
                        last_reached_at_ms: None,
                        last_error: None,
                    })
                })
                .await
                .unwrap();
        }
        // An address that does not answer is skipped for the next one.
        let dead = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://{}", listener.local_addr().unwrap())
        };
        peers
            .change(move |rows| {
                if let Some(row) = rows
                    .iter_mut()
                    .find(|r| r.environment_id == "environment:current")
                {
                    row.urls.insert(0, dead);
                }
            })
            .await
            .unwrap();
        peers.extend_links().await;
        let rows = peers.read_rows().await.unwrap();
        for (id, ends, posts) in expected {
            let row = rows.iter().find(|r| r.environment_id == id).unwrap();
            assert_eq!(row.expires_at_ms, ends, "{id}");
            if id == "environment:elsewhere" || id == "environment:unhealthy" {
                assert_eq!(posts.load(Ordering::SeqCst), 0, "the bearer left for {id}");
            }
        }
    }

    /// A link replaced (re-paired) while its old session was being extended keeps the new
    /// link's own end: the extension belongs to the old secret.
    #[tokio::test(flavor = "current_thread")]
    async fn a_link_replaced_during_extend_keeps_its_own_end() {
        let (peers, _) = links_with_a_running_thread("repair").await;
        let now = now_ms();
        let file = peers.file.clone();
        let (url, _) = fake_peer_with(
            vec![(200, good_descriptor().to_string())],
            Arc::new(move |name| {
                if name == "health" {
                    return json!({"server": "conn-server", "version": "0.5.1"});
                }
                // The re-pair lands while the peer handles the old link's extend.
                let mut rows = read_file(&file).unwrap();
                rows[0].secret_name = "peer-link-new".into();
                write_file(&file, rows).unwrap();
                json!({"sessionId": "s", "expiresAt": "2036-11-24T00:00:00.000Z"})
            }),
        )
        .await;
        conn_support::secret_store::write(&peers.secrets_dir, "peer-link-old", b"token").unwrap();
        peers
            .change(move |rows| {
                rows.push(Row {
                    environment_id: "environment:peer".into(),
                    secret_name: "peer-link-old".into(),
                    label: "Peer".into(),
                    urls: vec![url],
                    access: "auto".into(),
                    linked_at_ms: now,
                    expires_at_ms: now + 60_000,
                    last_reached_at_ms: None,
                    last_error: None,
                })
            })
            .await
            .unwrap();
        peers.extend_links().await;
        let rows = peers.read_rows().await.unwrap();
        assert_eq!(rows[0].secret_name, "peer-link-new");
        assert_eq!(rows[0].expires_at_ms, now + 60_000);
    }

    #[test]
    fn reads_semver_versions() {
        assert_eq!(parse_version("0.5.0"), Some(((0, 5, 0), false)));
        assert_eq!(parse_version("0.10.2-rc.1"), Some(((0, 10, 2), true)));
        assert_eq!(parse_version("0.5.1+build.1"), Some(((0, 5, 1), false)));
        assert_eq!(parse_version("0.5.1-rc.1+build"), Some(((0, 5, 1), true)));
        for bad in ["0.5", "0.5.0.1", "x.5.0", "0.5.1-", ""] {
            assert_eq!(parse_version(bad), None, "{bad}");
        }
    }

    /// A forwarded result is decoded with the tool's success shape (`PeerMcpClient`): a peer
    /// answering `{}` to `conn_thread_launch` did not launch anything.
    #[tokio::test(flavor = "current_thread")]
    async fn a_forwarded_result_must_match_the_tool() {
        let (peers, _) = links_with_a_running_thread("shape").await;
        let (url, _) = fake_peer(vec![(200, good_descriptor().to_string())], "{}").await;
        let now = now_ms();
        peers
            .change(move |rows| {
                rows.push(Row {
                    environment_id: "environment:peer".into(),
                    secret_name: "peer-link-test".into(),
                    label: "Peer".into(),
                    urls: vec![url],
                    access: "auto".into(),
                    linked_at_ms: now,
                    expires_at_ms: now + 60_000,
                    last_reached_at_ms: None,
                    last_error: None,
                })
            })
            .await
            .unwrap();
        conn_support::secret_store::write(&peers.secrets_dir, "peer-link-test", b"token").unwrap();
        let refused = peers
            .call(PeerCall {
                environment_id: "environment:peer".into(),
                tool: "conn_thread_launch".into(),
                arguments: Map::new(),
                limits: conn_mcp::PeerLimits {
                    runtime_mode: "full-access".into(),
                    interaction_mode: "default".into(),
                },
                sender: None,
            })
            .await
            .unwrap_err();
        assert_eq!(refused.code, "orchestration_error");
        assert_eq!(
            refused.message,
            "The linked environment's answer did not match this version. Update both environments."
        );
    }

    /// The answer to a link card finishes, and frees the card, after the client that sent it
    /// went away mid-link.
    #[tokio::test(flavor = "current_thread")]
    async fn a_link_answer_outlives_its_client() {
        let (peers, thread) = links_with_a_running_thread("answer").await;
        let projection = peers
            .engine
            .get_thread_projection(conn_contract::ThreadId::from(thread.as_str()))
            .await
            .unwrap();
        let run = &projection["runs"][0];
        let card = "turn-item:legacy-link-request";
        peers
            .engine
            .record_link_request(json!({
                "commandId": "seed-legacy-link-request", "threadId": thread,
                "runId": run["id"], "nodeId": run["rootNodeId"],
                "turnItemId": card, "reason": "test", "linkStatus": "pending",
            }))
            .await
            .unwrap();
        let counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let peer = silent_peer(counter.clone(), counter.clone()).await;
        let answer = json!({"threadId": thread, "turnItemId": card, "answer": {
            "type": "link", "urls": [peer], "access": "auto", "pairingCode": "ABCDEFGHJKLM",
        }});
        // The client goes away while the peer is still being probed.
        let dropped =
            tokio::time::timeout(Duration::from_millis(100), peers.answer(answer.clone())).await;
        assert!(dropped.is_err(), "the answer was still linking");
        // The detached task records the outcome first and frees the card after; wait for both
        // within one deadline, then check each on its own.
        let mut status = String::new();
        let mut freed = false;
        for _ in 0..200 {
            let found = peers.read_card(&thread, card).await.unwrap().unwrap();
            status = found["linkStatus"].as_str().unwrap_or_default().to_owned();
            freed = crate::lock(&peers.answering).is_empty();
            if status != "pending" && freed {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(
            status, "failed",
            "the outcome was recorded after the client left"
        );
        assert!(freed, "the card was freed");
    }

    /// Every address supplied is checked (`PeerLinks.link` probes them all); probes in flight
    /// at once are bounded.
    #[tokio::test(flavor = "current_thread")]
    async fn every_address_is_checked_and_probes_bounded() {
        let (peers, _) = links_with_a_running_thread("caps").await;
        let mut alternates: Vec<String> = (0..30)
            .map(|n| format!("http://127.0.0.1:{}", 20_000 + n))
            .collect();
        alternates.extend(alternates.clone());
        let refused = peers
            .link(LinkInput {
                url: "http://127.0.0.1:20000".into(),
                alternate_urls: Some(alternates),
                pairing_code: "X".into(),
                access: "auto".into(),
                expected_environment_id: Some("environment:peer".into()),
                expected_label: Some("Peer".into()),
            })
            .await
            .unwrap_err();
        assert_eq!(
            refused.message.matches("is this machine").count(),
            61,
            "{}",
            refused.message
        );
        let (open, most) = (
            Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        );
        let mut set = JoinSet::new();
        for _ in 0..40 {
            let url = silent_peer(open.clone(), most.clone()).await;
            let peers = peers.clone();
            set.spawn(async move { peers.probe(&url).await.is_err() });
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(
            most.load(std::sync::atomic::Ordering::SeqCst) <= MAX_PROBES,
            "{} probes at once",
            most.load(std::sync::atomic::Ordering::SeqCst)
        );
        set.abort_all();
    }

    #[test]
    fn checks_which_addresses_may_receive_credentials() {
        assert_eq!(
            peer_origin("http://127.0.0.1:3773/x").unwrap(),
            "http://127.0.0.1:3773"
        );
        assert_eq!(
            peer_origin("http://10.44.0.7:3773").unwrap(),
            "http://10.44.0.7:3773"
        );
        assert_eq!(
            peer_origin("https://box.example.test").unwrap(),
            "https://box.example.test"
        );
        assert_eq!(
            peer_origin("http://box.tail1234.ts.net:3773").unwrap(),
            "http://box.tail1234.ts.net:3773"
        );
        let plain = peer_origin("http://192.168.1.5:3773").unwrap_err();
        assert_eq!(plain.reason, "unreachable");
        assert!(plain.message.contains("plain http"), "{}", plain.message);
        assert!(
            peer_origin("127.0.0.1:3773")
                .unwrap_err()
                .message
                .ends_with("is not an http or https address.")
        );
        assert!(is_loopback_host("[::1]"));
        assert!(!is_loopback_host("128.0.0.1"));
    }

    #[test]
    fn a_failed_legacy_link_does_not_offer_the_removed_tool() {
        let (notice, notification) = outcome_notice(
            &json!({"environmentId": "env-peer"}),
            &failed_outcome("peer unavailable"),
        );
        assert_eq!(
            notice,
            "Linking env-peer failed: peer unavailable. Use Orbit to manage node grants and sessions."
        );
        assert_eq!(notification["outcome"], "failed");
    }

    #[test]
    fn reads_sse_and_json_answers() {
        let sse = HttpResponse {
            status: 200,
            headers: vec![("content-type".into(), "text/event-stream".into())],
            body: b"event: message\ndata: {\"a\":1}\n\n".to_vec(),
            truncated: false,
        };
        assert_eq!(response_json(&sse), "{\"a\":1}");
    }

    // ---- Orbit-backed peers ----

    use crate::orbit_link::{Gateway, OrbitAccess, Transport};

    const PEER: &str = "environment:peer";

    /// Every Gateway path asked, in order.
    type Asked = Arc<std::sync::Mutex<Vec<String>>>;

    /// A Gateway that answers each path with `answer` after `delay`, recording the path.
    fn fake_gateway(
        asked: Asked,
        delay: Duration,
        answer: impl Fn(&str) -> Result<(u16, String), String> + Send + Sync + 'static,
    ) -> Transport {
        let answer = Arc::new(answer);
        Arc::new(move |_method, path| {
            asked.lock().unwrap().push(path.clone());
            let answer = answer.clone();
            Box::pin(async move {
                if !delay.is_zero() {
                    tokio::time::sleep(delay).await;
                }
                answer(&path)
            })
        })
    }

    fn session_path() -> String {
        format!(
            "/api/v1/conn/environments/{}/session",
            conn_support::ids::encode_component(PEER)
        )
    }

    fn held_json(url: &str, token: &str) -> String {
        json!({"data": {"environment_id": PEER, "url": url, "pairing_id": 1,
            "token_type": "Bearer", "access_token": token,
            "expires_at": "2099-01-01T00:00:00.000Z"}, "meta": {}})
        .to_string()
    }

    /// A `GET /api/v1/nodes` row: a host Node whose Conn server is `id` at `url`.
    fn orbit_row(id: &str, label: &str, url: &str) -> Value {
        json!({"name": label, "host": "10.44.0.9", "roles": [], "online": true,
            "conn": {"environment_id": id, "label": label, "url": url,
                "is_primary_agent": false}})
    }

    /// Whether `path` is one of Orbit's two environment lists.
    fn is_listing(path: &str) -> bool {
        path.starts_with("/api/v1/nodes?") || path.starts_with("/api/v1/instances?")
    }

    /// Orbit's answer to a list: `nodes` on the Node list, `instances` on the Instance list.
    fn listing(path: &str, nodes: Vec<Value>, instances: Vec<Value>) -> (u16, String) {
        let rows = if path.starts_with("/api/v1/nodes?") {
            nodes
        } else {
            instances
        };
        (
            200,
            json!({"data": rows, "meta": {"next_cursor": null}}).to_string(),
        )
    }

    /// Peer links on a fresh state folder, with `settings` when given and `orbit`.
    fn links_with_orbit(
        name: &str,
        settings: Option<&str>,
        orbit: Option<OrbitAccess>,
    ) -> Arc<PeerLinks> {
        let dir =
            std::env::temp_dir().join(format!("conn-peers-{name}-{}", conn_support::uuid_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        if let Some(settings) = settings {
            std::fs::write(dir.join("settings.json"), settings).unwrap();
        }
        let environment = Arc::new(
            Environment::load(&dir, Some("Here".into()), dir.clone(), Default::default()).unwrap(),
        );
        let engine: Arc<dyn Engine> = Arc::new(
            conn_engine::SqliteEngine::open(conn_engine::EngineConfig::new(
                dir.join("engine.sqlite"),
            ))
            .unwrap(),
        );
        PeerLinks::with_orbit(environment, engine, orbit)
    }

    /// A loopback peer answering as `environment:peer`: `POST /mcp` takes only a bearer in
    /// `accepted`, and every bearer it was sent is recorded.
    async fn orbit_peer(
        accepted: Arc<std::sync::Mutex<HashSet<String>>>,
        sent: Arc<std::sync::Mutex<Vec<String>>>,
    ) -> String {
        let (url, _) = fake_peer_auth(
            vec![(200, good_descriptor().to_string())],
            Arc::new(|_| {
                json!({"jsonrpc": "2.0", "id": 1, "result": {
                "content": [{"type": "text", "text": "{}"}]}})
            }),
            Arc::new(move |bearer| {
                sent.lock().unwrap().push(bearer.to_owned());
                accepted.lock().unwrap().contains(bearer)
            }),
        )
        .await;
        url
    }

    fn accepting(tokens: &[&str]) -> Arc<std::sync::Mutex<HashSet<String>>> {
        Arc::new(std::sync::Mutex::new(
            tokens.iter().map(|t| (*t).to_owned()).collect(),
        ))
    }

    fn workflow_stop() -> PeerCall {
        PeerCall {
            environment_id: PEER.into(),
            tool: "conn_workflow_stop".into(),
            arguments: Map::new(),
            limits: conn_mcp::PeerLimits {
                runtime_mode: "full-access".into(),
                interaction_mode: "default".into(),
            },
            sender: None,
        }
    }

    async fn store_link(peers: &Arc<PeerLinks>, url: String, expires_at_ms: u64) {
        let now = now_ms();
        peers
            .change(move |rows| {
                rows.push(Row {
                    environment_id: PEER.into(),
                    secret_name: "peer-link-test".into(),
                    label: "Old name".into(),
                    urls: vec![url],
                    access: "auto".into(),
                    linked_at_ms: now,
                    expires_at_ms,
                    last_reached_at_ms: None,
                    last_error: None,
                })
            })
            .await
            .unwrap();
        conn_support::secret_store::write(&peers.secrets_dir, "peer-link-test", b"token").unwrap();
    }

    fn dead_url() -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", listener.local_addr().unwrap())
    }

    fn session_reads(asked: &Asked) -> usize {
        let path = session_path();
        asked.lock().unwrap().iter().filter(|p| **p == path).count()
    }

    /// `conn_environment_links` lists what Orbit lists for this Node, without this
    /// environment, once per environment: Orbit's live address and name win over an expired
    /// stored link. A stored link Orbit does not list stays. The `peerLinks.list` method keeps
    /// to stored links and never asks Orbit.
    #[tokio::test(flavor = "current_thread")]
    async fn orbit_environments_are_listed_with_stored_links() {
        let asked: Asked = Arc::default();
        let (url, _) = fake_peer(vec![(200, good_descriptor().to_string())], "{}").await;
        let dead = dead_url();
        let own = Arc::new(std::sync::Mutex::new(String::new()));
        let own_id = own.clone();
        let listed_url = url.clone();
        let transport = fake_gateway(asked.clone(), Duration::ZERO, move |path| {
            assert!(is_listing(path), "{path}");
            let asleep = json!({"id": 9, "name": "Asleep", "status": "active",
                "power": "asleep", "project": "conn",
                "conn": {"environment_id": "environment:asleep", "url": dead}});
            let own = own_id.lock().unwrap().clone();
            Ok(listing(
                path,
                vec![
                    orbit_row(PEER, "Peer from Orbit", &listed_url),
                    orbit_row(&own, "Here", "https://here.test"),
                    json!({"name": "no-server", "conn": null}),
                    json!({"environment_id": "environment:odd"}),
                ],
                vec![
                    asleep,
                    json!({"id": 10, "name": "off", "status": "active", "conn": null}),
                ],
            ))
        });
        let peers = links_with_orbit(
            "orbit-list",
            None,
            Some(OrbitAccess::with_transport(transport)),
        );
        *own.lock().unwrap() = peers.own_id().to_owned();
        let now = now_ms();
        // An expired stored link to the same environment, at an old address.
        store_link(&peers, dead_url(), now - 1).await;
        // A stored link Orbit does not list.
        peers
            .change(move |rows| {
                rows.push(Row {
                    environment_id: "environment:manual".into(),
                    secret_name: "peer-link-manual".into(),
                    label: "Manual".into(),
                    urls: vec!["http://127.0.0.1:9".into()],
                    access: "auto".into(),
                    linked_at_ms: now,
                    expires_at_ms: now - 1,
                    last_reached_at_ms: None,
                    last_error: None,
                })
            })
            .await
            .unwrap();
        let links = peers.list().await.unwrap();
        let ids: Vec<&str> = links
            .iter()
            .map(|l| l["environmentId"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["environment:asleep", "environment:manual", PEER]);
        let peer = &links[2];
        assert_eq!(peer["status"], "reachable");
        assert_eq!(peer["label"], "Peer", "the environment's own name");
        assert_eq!(peer["access"], "full-access");
        assert_eq!(peer["lastError"], Value::Null);
        assert_eq!(peer["urls"], json!([url]));
        let asleep = &links[0];
        assert_eq!(asleep["status"], "unreachable");
        assert!(
            asleep["lastError"].as_str().unwrap().contains("asleep"),
            "{asleep}"
        );
        assert_eq!(links[1]["status"], "expired");
        // The tool's answer keeps to its output schema.
        let shown: Vec<Value> = links
            .iter()
            .map(|l| {
                json!({"environmentId": l["environmentId"], "label": l["label"],
                    "status": l["status"], "access": l["access"],
                    "expiresAt": l["expiresAt"], "lastError": l["lastError"]})
            })
            .collect();
        assert!(conn_mcp::tool_result_matches(
            "conn_environment_links",
            &json!({"environmentId": peers.own_id(), "links": shown, "notListed": ""}),
        ));
        asked.lock().unwrap().clear();
        let stored = peers.list_links().await.unwrap();
        assert_eq!(stored.len(), 2);
        assert!(
            asked.lock().unwrap().is_empty(),
            "peerLinks.list asked Orbit"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn stored_link_listing_keeps_metadata_with_a_cached_held_session() {
        for expired in [false, true] {
            let (url, probes) = fake_peer(vec![(200, good_descriptor().to_string())], "{}").await;
            let asked: Asked = Arc::default();
            let transport = fake_gateway(asked.clone(), Duration::ZERO, move |path| {
                assert_eq!(path, session_path());
                Ok((200, held_json(&url, "held-1")))
            });
            let peers = links_with_orbit(
                "stored-list-held",
                None,
                Some(OrbitAccess::with_transport(transport)),
            );
            let expires = if expired {
                now_ms() - 1
            } else {
                now_ms() + 60_000
            };
            store_link(&peers, dead_url(), expires).await;
            let stored = peers.read_rows().await.unwrap()[0].to_link();
            peers.orbit_session(PEER, None).await.unwrap();
            asked.lock().unwrap().clear();
            let probes_before = probes.load(std::sync::atomic::Ordering::SeqCst);

            let links = peers.list_links().await.unwrap();

            assert_eq!(links.len(), 1);
            let mut expected = stored;
            expected["status"] = json!(if expired { "expired" } else { "unreachable" });
            assert_eq!(
                links[0], expected,
                "stored metadata must not use the held session"
            );
            assert!(
                asked.lock().unwrap().is_empty(),
                "stored listing asked Orbit"
            );
            assert_eq!(
                probes.load(std::sync::atomic::Ordering::SeqCst),
                probes_before,
                "stored listing probed the held URL"
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn environment_listing_probes_cached_held_session_when_orbit_omits_peer() {
        for gateway_fails in [false, true] {
            let (url, probes) = fake_peer(vec![(200, good_descriptor().to_string())], "{}").await;
            let asked: Asked = Arc::default();
            let transport = fake_gateway(asked.clone(), Duration::ZERO, move |path| {
                if is_listing(path) {
                    return if gateway_fails {
                        Err("connection refused".into())
                    } else {
                        Ok(listing(path, vec![], vec![]))
                    };
                }
                assert_eq!(path, session_path());
                Ok((200, held_json(&url, "held-1")))
            });
            let peers = links_with_orbit(
                "environment-list-held",
                None,
                Some(OrbitAccess::with_transport(transport)),
            );
            store_link(&peers, dead_url(), now_ms() - 1).await;
            peers.orbit_session(PEER, None).await.unwrap();
            asked.lock().unwrap().clear();
            let probes_before = probes.load(std::sync::atomic::Ordering::SeqCst);

            let links = peers.list().await.unwrap();

            assert_eq!(links.len(), 1);
            assert_eq!(links[0]["environmentId"], PEER);
            assert_eq!(links[0]["status"], "reachable");
            assert_eq!(links[0]["label"], "Peer");
            assert_eq!(links[0]["access"], "full-access");
            assert_eq!(links[0]["expiresAt"], "2099-01-01T00:00:00.000Z");
            assert!(
                probes.load(std::sync::atomic::Ordering::SeqCst) > probes_before,
                "environment listing must probe the held URL"
            );
            // Only Orbit's lists are read; a failed one ends the listing early.
            let asked = asked.lock().unwrap().clone();
            assert!(asked.contains(&"/api/v1/nodes?limit=200".to_owned()));
            assert!(asked.iter().all(|p| is_listing(p)), "{asked:?}");
            if !gateway_fails {
                assert_eq!(asked.len(), 2, "{asked:?}");
            }
            let stored = peers.read_rows().await.unwrap();
            assert_eq!(stored[0].access, "auto");
            assert!(stored[0].expired(now_ms()));
        }
    }

    /// A Gateway that does not answer leaves the stored links listed.
    #[tokio::test(flavor = "current_thread")]
    async fn an_unreachable_gateway_lists_stored_links_alone() {
        let transport = fake_gateway(Arc::default(), Duration::ZERO, |_| {
            Err("connection refused".into())
        });
        let peers = links_with_orbit(
            "orbit-down",
            None,
            Some(OrbitAccess::with_transport(transport)),
        );
        store_link(&peers, dead_url(), now_ms() - 1).await;
        let links = peers.list().await.unwrap();
        assert_eq!(links.len(), 1);
        assert_eq!(links[0]["environmentId"], PEER);
        assert_eq!(links[0]["status"], "expired");
    }

    /// A call to an environment with no stored link reads this Node's held session from Orbit,
    /// at once (200) or after its Operation (202, then 200), checks that the address answers
    /// as that environment, and keeps the session in memory: the next call asks Orbit nothing.
    #[tokio::test(flavor = "current_thread")]
    async fn a_call_uses_orbits_held_session() {
        for operation in [false, true] {
            let sent: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
            let url = orbit_peer(accepting(&["held-1"]), sent.clone()).await;
            let asked: Asked = Arc::default();
            let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let transport = fake_gateway(asked.clone(), Duration::ZERO, move |path| {
                if path == "/api/v1/operations/7" {
                    return Ok((
                        200,
                        json!({"data": {"id": 7, "status": "succeeded"}}).to_string(),
                    ));
                }
                assert_eq!(path, session_path());
                let n = reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if operation && n == 0 {
                    return Ok((
                        202,
                        json!({"data": {"id": 7, "status": "running", "poll_after_seconds": 0}})
                            .to_string(),
                    ));
                }
                Ok((200, held_json(&url, "held-1")))
            });
            let peers = links_with_orbit(
                "orbit-call",
                None,
                Some(OrbitAccess::with_transport(transport)),
            );
            assert_eq!(peers.call(workflow_stop()).await.unwrap(), json!({}));
            assert_eq!(peers.call(workflow_stop()).await.unwrap(), json!({}));
            let expected: &[&str] = if operation {
                &["session", "/api/v1/operations/7", "session"]
            } else {
                &["session"]
            };
            let got: Vec<String> = asked
                .lock()
                .unwrap()
                .iter()
                .map(|p| {
                    if *p == session_path() {
                        "session".into()
                    } else {
                        p.clone()
                    }
                })
                .collect();
            assert_eq!(got, expected, "operation {operation}");
            assert!(sent.lock().unwrap().iter().all(|b| b == "held-1"));
            let info = peers.info(PEER).await.unwrap().unwrap();
            assert_eq!(info.label, "Peer");
            assert_eq!(info.access, "full-access");
        }
    }

    /// Orbit's address must answer as the environment asked for before its bearer goes there.
    #[tokio::test(flavor = "current_thread")]
    async fn a_held_session_goes_only_to_the_environment_it_names() {
        let sent: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        let mut other = good_descriptor();
        other["environmentId"] = json!("environment:other");
        let (url, _) = fake_peer_auth(
            vec![(200, other.to_string())],
            Arc::new(|_| json!({})),
            Arc::new({
                let sent = sent.clone();
                move |bearer| {
                    sent.lock().unwrap().push(bearer.to_owned());
                    true
                }
            }),
        )
        .await;
        let transport = fake_gateway(Arc::default(), Duration::ZERO, move |_| {
            Ok((200, held_json(&url, "held-1")))
        });
        let peers = links_with_orbit(
            "orbit-wrong",
            None,
            Some(OrbitAccess::with_transport(transport)),
        );
        let refused = peers.call(workflow_stop()).await.unwrap_err();
        assert_eq!(refused.code, "orchestration_error");
        assert!(
            refused.message.contains("answers as"),
            "{}",
            refused.message
        );
        assert!(sent.lock().unwrap().is_empty(), "the bearer left");
    }

    /// A stored link that expired, lost its address, or is refused with 401 gives way to
    /// Orbit's held session. A 401 is tried once more with a fresh session, never again.
    #[tokio::test(flavor = "current_thread")]
    async fn a_stored_link_that_fails_gives_way_to_orbit() {
        for case in ["expired", "unreachable", "refused", "refused-twice"] {
            let sent: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
            let accepted = if case == "refused-twice" {
                accepting(&[])
            } else {
                accepting(&["held-1"])
            };
            let url = orbit_peer(accepted, sent.clone()).await;
            let asked: Asked = Arc::default();
            let held_url = url.clone();
            let transport = fake_gateway(asked.clone(), Duration::ZERO, move |_| {
                Ok((200, held_json(&held_url, "held-1")))
            });
            let peers = links_with_orbit(
                "orbit-fallback",
                None,
                Some(OrbitAccess::with_transport(transport)),
            );
            let now = now_ms();
            match case {
                "expired" => store_link(&peers, url.clone(), now - 1).await,
                "unreachable" => store_link(&peers, dead_url(), now + 60_000).await,
                _ => store_link(&peers, url.clone(), now + 60_000).await,
            }
            let answer = peers.call(workflow_stop()).await;
            let sent = sent.lock().unwrap().clone();
            if case == "refused-twice" {
                let refused = answer.unwrap_err();
                assert_eq!(refused.code, "capability_denied");
                assert!(
                    refused.message.contains("fresh session"),
                    "{}",
                    refused.message
                );
                // One initialize with the link's token, one with Orbit's: no loop.
                assert_eq!(sent, ["token", "held-1"], "{case}");
            } else {
                assert_eq!(answer.unwrap(), json!({}), "{case}");
                assert!(sent.iter().any(|b| b == "held-1"), "{case}");
                if case == "refused" {
                    assert_eq!(sent.first().map(String::as_str), Some("token"));
                } else {
                    assert!(!sent.iter().any(|b| b == "token"), "{case}");
                }
            }
            assert_eq!(session_reads(&asked), 1, "{case}");
        }
    }

    /// A held session the environment stops taking (401) is read again from Orbit once.
    #[tokio::test(flavor = "current_thread")]
    async fn a_refused_held_session_is_read_again() {
        let accepted = accepting(&["held-1"]);
        let sent: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        let url = orbit_peer(accepted.clone(), sent).await;
        let asked: Asked = Arc::default();
        let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let transport = fake_gateway(asked.clone(), Duration::ZERO, move |_| {
            let n = reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            Ok((200, held_json(&url, &format!("held-{n}"))))
        });
        let peers = links_with_orbit(
            "orbit-again",
            None,
            Some(OrbitAccess::with_transport(transport)),
        );
        peers.call(workflow_stop()).await.unwrap();
        *accepted.lock().unwrap() = ["held-2".to_owned()].into();
        peers.call(workflow_stop()).await.unwrap();
        assert_eq!(session_reads(&asked), 2);
        assert_eq!(
            peers.cached_held(PEER).unwrap().token,
            Secret::new("held-2")
        );
    }

    /// Orbit may hand out a held session without an end (`"expires_at": null`). It is kept
    /// and reused without another Gateway read, shown with the latest end the wire allows,
    /// and read again once the environment refuses its bearer.
    #[tokio::test(flavor = "current_thread")]
    async fn a_held_session_without_an_end_is_kept_until_refused() {
        let accepted = accepting(&["held-1"]);
        let url = orbit_peer(accepted.clone(), Arc::default()).await;
        let asked: Asked = Arc::default();
        let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let transport = fake_gateway(asked.clone(), Duration::ZERO, move |path| {
            if is_listing(path) {
                return Ok(listing(path, vec![], vec![]));
            }
            let n = reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            Ok((
                200,
                json!({"data": {"environment_id": PEER, "url": url, "token_type": "Bearer",
                    "access_token": format!("held-{n}"), "expires_at": null}})
                .to_string(),
            ))
        });
        let peers = links_with_orbit(
            "orbit-open-ended",
            None,
            Some(OrbitAccess::with_transport(transport)),
        );
        peers.call(workflow_stop()).await.unwrap();
        peers.call(workflow_stop()).await.unwrap();
        assert_eq!(session_reads(&asked), 1, "the open-ended session is reused");
        let held = peers.cached_held(PEER).unwrap();
        assert_eq!(held.expires_at_ms, crate::orbit_link::NO_EXPIRY_MS);
        *accepted.lock().unwrap() = ["held-2".to_owned()].into();
        peers.call(workflow_stop()).await.unwrap();
        assert_eq!(session_reads(&asked), 2, "a refused bearer is read again");
        assert_eq!(
            peers.cached_held(PEER).unwrap().token,
            Secret::new("held-2")
        );
        store_link(&peers, dead_url(), now_ms() - 1).await;
        let links = peers.list().await.unwrap();
        assert_eq!(links[0]["expiresAt"], "+275760-09-13T00:00:00.000Z");
        assert_eq!(links[0]["status"], "reachable");
    }

    /// Callers for one environment with no session in memory share one Gateway read.
    #[tokio::test(flavor = "current_thread")]
    async fn concurrent_calls_share_one_gateway_read() {
        let (url, _) = fake_peer(vec![(200, good_descriptor().to_string())], "{}").await;
        let asked: Asked = Arc::default();
        let transport = fake_gateway(asked.clone(), Duration::from_millis(200), move |_| {
            Ok((200, held_json(&url, "held-1")))
        });
        let peers = links_with_orbit(
            "orbit-once",
            None,
            Some(OrbitAccess::with_transport(transport)),
        );
        let mut set = JoinSet::new();
        for _ in 0..8 {
            let peers = peers.clone();
            set.spawn(async move { peers.resolve(PEER).await.map(|r| r.url) });
        }
        while let Some(done) = set.join_next().await {
            assert!(done.unwrap().is_ok());
        }
        assert_eq!(session_reads(&asked), 1);
    }

    /// Orbit's refusals reach the agent as codes and our own words: never the Gateway's body
    /// and never a bearer.
    #[tokio::test(flavor = "current_thread")]
    async fn orbit_refusals_are_named_without_leaking() {
        let cases = [
            (
                "node_access.required",
                403,
                "capability_denied",
                "node access",
            ),
            (
                "peer.identity_unknown",
                403,
                "capability_denied",
                "node access",
            ),
            (
                "conn.environment_asleep",
                409,
                "orchestration_error",
                "asleep",
            ),
            (
                "conn.session_expired",
                409,
                "orchestration_error",
                "admin session",
            ),
            (
                "conn.environment_not_instance",
                409,
                "orchestration_error",
                "Update the Orbit Gateway",
            ),
            (
                "resource.not_found",
                404,
                "invalid_request",
                "Neither a link here nor Orbit",
            ),
            // An unknown code is text from outside: it never reaches the message.
            (
                "weird.leaked-code",
                409,
                "orchestration_error",
                "could not open a session",
            ),
        ];
        for (code, status, expected, words) in cases {
            let transport = fake_gateway(Arc::default(), Duration::ZERO, move |_| {
                Ok((
                    status,
                    json!({"status": status, "error": {"code": code,
                        "message": "leaked-secret-body Bearer sk-live-123"}})
                    .to_string(),
                ))
            });
            let peers = links_with_orbit(
                "orbit-refusal",
                None,
                Some(OrbitAccess::with_transport(transport)),
            );
            let refused = peers.call(workflow_stop()).await.unwrap_err();
            assert_eq!(refused.code, expected, "{code}");
            assert!(
                refused.message.contains(words),
                "{code}: {}",
                refused.message
            );
            assert!(
                !refused.message.contains("leaked")
                    && !refused.message.contains("sk-live")
                    && !refused.message.contains("weird"),
                "{code}: {}",
                refused.message
            );
        }
        let timeout = crate::orbit_link::session_failure(
            &crate::orbit_link::GatewayError {
                code: "operation.timeout".into(),
                details: json!({"operation_id": 42}),
            },
            PEER,
        );
        assert_eq!(timeout.reason, "orbit");
        assert!(
            timeout.message.contains("Operation 42"),
            "{}",
            timeout.message
        );
        // An Operation id that is not a whole number is not shown.
        let odd = crate::orbit_link::session_failure(
            &crate::orbit_link::GatewayError {
                code: "operation.timeout".into(),
                details: json!({"operation_id": "7; leaked text"}),
            },
            PEER,
        );
        assert!(odd.message.contains("Operation unknown"), "{}", odd.message);
        assert!(!odd.message.contains("leaked"), "{}", odd.message);
        // A held session never shows its bearer.
        let held = crate::orbit_link::HeldSession {
            url: "https://peer.test".into(),
            token: Secret::new("held-secret"),
            expires_at_ms: 0,
        };
        assert!(!format!("{held:?}").contains("held-secret"));
    }

    /// Linked environments is on where Orbit serves this server, unless the settings turn it
    /// off; a server Orbit does not serve keeps it off unless the settings turn it on. Orbit
    /// counts once it has registered this server, after start.
    #[tokio::test(flavor = "current_thread")]
    async fn orbit_turns_linked_environments_on_by_default() {
        let orbit = || {
            Some(OrbitAccess::with_transport(fake_gateway(
                Arc::default(),
                Duration::ZERO,
                |_| Err("unused".into()),
            )))
        };
        assert!(!links_with_orbit("on-none", None, None).enabled());
        assert!(
            links_with_orbit(
                "on-set",
                Some(r#"{"linkedEnvironmentsEnabled":true}"#),
                None
            )
            .enabled()
        );
        assert!(links_with_orbit("on-orbit", None, orbit()).enabled());
        assert!(
            !links_with_orbit(
                "on-off",
                Some(r#"{"linkedEnvironmentsEnabled":false}"#),
                orbit()
            )
            .enabled()
        );
        let later = links_with_orbit(
            "on-later",
            None,
            Some(OrbitAccess {
                gateway: Gateway::new(fake_gateway(Arc::default(), Duration::ZERO, |_| {
                    Err("unused".into())
                })),
                configured: false,
            }),
        );
        assert!(!later.enabled());
        assert!(later.orbit_gateway().await.is_none());
        later
            .environment
            .auth
            .issue_session(crate::auth::SessionRequest {
                scopes: vec!["orchestration:read".into()],
                label: Some(crate::thread_push::REGISTRATION_LABEL.into()),
                subject: None,
                ttl_ms: 60_000,
            })
            .unwrap();
        assert!(later.orbit_gateway().await.is_some());
        assert!(later.enabled());
    }

    /// A transport that answers each path with `answer(path, n)`, `n` counting the reads of
    /// that path from 0, after `delay(n)`.
    fn counting_gateway(
        asked: Asked,
        delay: impl Fn(usize) -> Duration + Send + Sync + 'static,
        answer: impl Fn(&str, usize) -> Result<(u16, String), String> + Send + Sync + 'static,
    ) -> Transport {
        let (delay, answer) = (Arc::new(delay), Arc::new(answer));
        Arc::new(move |_method, path| {
            let n = {
                let mut asked = asked.lock().unwrap();
                let n = asked.iter().filter(|p| **p == path).count();
                asked.push(path.clone());
                n
            };
            let (delay, answer) = (delay.clone(), answer.clone());
            Box::pin(async move {
                let wait = delay(n);
                if !wait.is_zero() {
                    tokio::time::sleep(wait).await;
                }
                answer(&path, n)
            })
        })
    }

    /// A held session in memory is used only while its address still answers as its
    /// environment: when another server takes the address, the bearer never goes there.
    #[tokio::test(flavor = "current_thread")]
    async fn a_held_session_never_goes_to_a_new_server_at_its_address() {
        let sent: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        let mut other = good_descriptor();
        other["environmentId"] = json!("environment:other");
        let recorded = sent.clone();
        // The first probe answers as the peer; every later one as another server.
        let (url, _) = fake_peer_auth(
            vec![
                (200, good_descriptor().to_string()),
                (200, other.to_string()),
            ],
            Arc::new(|_| {
                json!({"jsonrpc": "2.0", "id": 1, "result": {
                    "content": [{"type": "text", "text": "{}"}]}})
            }),
            Arc::new(move |bearer| {
                recorded.lock().unwrap().push(bearer.to_owned());
                true
            }),
        )
        .await;
        let held_url = url.clone();
        let transport = fake_gateway(Arc::default(), Duration::ZERO, move |_| {
            Ok((200, held_json(&held_url, "held-1")))
        });
        let peers = links_with_orbit(
            "orbit-moved",
            None,
            Some(OrbitAccess::with_transport(transport)),
        );
        assert_eq!(peers.call(workflow_stop()).await.unwrap(), json!({}));
        let before = sent.lock().unwrap().len();
        assert!(before > 0);
        let refused = peers.call(workflow_stop()).await.unwrap_err();
        assert!(
            refused.message.contains("answers as"),
            "{}",
            refused.message
        );
        assert_eq!(
            sent.lock().unwrap().len(),
            before,
            "the new server got a request"
        );
        assert!(peers.cached_held(PEER).is_none());
    }

    /// Callers that come while a Gateway read runs share its failure too, at once; a call
    /// after it reads again.
    #[tokio::test(flavor = "current_thread")]
    async fn concurrent_failures_share_one_gateway_read() {
        let asked: Asked = Arc::default();
        let transport = fake_gateway(asked.clone(), Duration::from_millis(300), |_| {
            Ok((
                403,
                json!({"error": {"code": "node_access.required"}}).to_string(),
            ))
        });
        let peers = links_with_orbit(
            "orbit-fail-once",
            None,
            Some(OrbitAccess::with_transport(transport)),
        );
        let started = std::time::Instant::now();
        let mut set = JoinSet::new();
        for _ in 0..6 {
            let peers = peers.clone();
            set.spawn(async move { peers.resolve(PEER).await.err().map(|e| e.reason) });
        }
        while let Some(done) = set.join_next().await {
            assert_eq!(done.unwrap(), Some("node_access"));
        }
        assert_eq!(session_reads(&asked), 1);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "waiters read one after another: {:?}",
            started.elapsed()
        );
        assert!(crate::lock(&peers.fetching).is_empty());
        assert!(peers.resolve(PEER).await.is_err());
        assert_eq!(session_reads(&asked), 2, "a later call reads again");
    }

    /// A caller that goes away mid-read frees those waiting on it: one of them reads again.
    #[tokio::test(flavor = "current_thread")]
    async fn a_dropped_read_frees_its_waiters() {
        let (url, _) = fake_peer(vec![(200, good_descriptor().to_string())], "{}").await;
        let asked: Asked = Arc::default();
        let transport = counting_gateway(
            asked.clone(),
            |n| {
                if n == 0 {
                    Duration::from_secs(60)
                } else {
                    Duration::ZERO
                }
            },
            move |_, _| Ok((200, held_json(&url, "held-1"))),
        );
        let peers = links_with_orbit(
            "orbit-dropped",
            None,
            Some(OrbitAccess::with_transport(transport)),
        );
        let leader = {
            let peers = peers.clone();
            tokio::spawn(async move { peers.resolve(PEER).await.is_ok() })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        let waiter = {
            let peers = peers.clone();
            tokio::spawn(async move { peers.resolve(PEER).await.is_ok() })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        leader.abort();
        let done = tokio::time::timeout(Duration::from_secs(10), waiter)
            .await
            .expect("the waiter was left hanging")
            .unwrap();
        assert!(done);
        assert_eq!(session_reads(&asked), 2);
    }

    /// After a narrow stored link is refused and Orbit's session takes over, the listing and
    /// `/mcp`'s preflight report what calls use (full access); forgetting the link drops
    /// Orbit's session too.
    #[tokio::test(flavor = "current_thread")]
    async fn listing_preflight_and_calls_agree_after_a_fallback() {
        let sent: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        let url = orbit_peer(accepting(&["held-1"]), sent).await;
        let held_url = url.clone();
        let transport = fake_gateway(Arc::default(), Duration::ZERO, move |path| {
            if is_listing(path) {
                return Ok(listing(path, vec![], vec![]));
            }
            Ok((200, held_json(&held_url, "held-1")))
        });
        let peers = links_with_orbit(
            "orbit-agree",
            None,
            Some(OrbitAccess::with_transport(transport)),
        );
        store_link(&peers, url, now_ms() + 60_000).await;
        let mcp = McpPeers(peers.clone());
        assert_eq!(mcp.get(PEER).await.unwrap().unwrap().access, "auto");
        peers.call(workflow_stop()).await.unwrap();
        assert!(peers.cached_held(PEER).is_some(), "Orbit took over");
        assert_eq!(mcp.get(PEER).await.unwrap().unwrap().access, "full-access");
        let listed = peers.list().await.unwrap();
        assert_eq!(listed[0]["environmentId"], PEER);
        assert_eq!(listed[0]["access"], "full-access");
        assert!(peers.unlink(PEER).await.unwrap());
        assert!(peers.cached_held(PEER).is_none());
    }

    /// A peer that echoes the bearer it was sent never gets it into the answer or the stored
    /// link's last error.
    #[tokio::test(flavor = "current_thread")]
    async fn an_echoed_bearer_is_struck_out() {
        let (url, _) = fake_peer_with(
            vec![(200, good_descriptor().to_string())],
            Arc::new(|name| match name {
                "conn_workflow_stop" => json!({"jsonrpc": "2.0", "id": 1,
                    "error": {"code": -32000, "message": "bad bearer sekrit-bearer"}}),
                _ => json!({"jsonrpc": "2.0", "id": 1, "result": {"isError": true,
                    "content": [{"type": "text", "text": "denied sekrit-bearer"}]}}),
            }),
        )
        .await;
        let peers = links_with_orbit("echo", None, None);
        store_link(&peers, url, now_ms() + 60_000).await;
        conn_support::secret_store::write(&peers.secrets_dir, "peer-link-test", b"sekrit-bearer")
            .unwrap();
        for tool in ["conn_workflow_stop", "conn_thread_read"] {
            let refused = peers
                .call(PeerCall {
                    tool: tool.into(),
                    ..workflow_stop()
                })
                .await
                .unwrap_err();
            assert!(
                !refused.message.contains("sekrit"),
                "{tool}: {}",
                refused.message
            );
            assert!(
                refused.message.contains("<redacted>"),
                "{tool}: {}",
                refused.message
            );
        }
        let row = peers.read_row(PEER).await.unwrap().unwrap();
        assert!(!row.last_error.unwrap_or_default().contains("sekrit"));
    }

    /// The `t3_*` name a pre-rename peer needs does not buy a second fresh session: one per
    /// call, whichever name the tool goes by.
    #[tokio::test(flavor = "current_thread")]
    async fn one_fresh_session_per_call_across_tool_names() {
        let accepted = accepting(&["held-2"]);
        let taken = accepted.clone();
        let sent: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        let recorded = sent.clone();
        let (url, _) = fake_peer_auth(
            vec![(200, good_descriptor().to_string())],
            Arc::new(move |name| {
                // The peer knows only `t3_*` names, and stops taking the session right after.
                taken.lock().unwrap().clear();
                json!({"jsonrpc": "2.0", "id": 1, "error": {"code": -32602,
                    "message": format!("Tool '{name}' not found")}})
            }),
            Arc::new(move |bearer| {
                recorded.lock().unwrap().push(bearer.to_owned());
                accepted.lock().unwrap().contains(bearer)
            }),
        )
        .await;
        let asked: Asked = Arc::default();
        let transport = counting_gateway(
            asked.clone(),
            |_| Duration::ZERO,
            move |_, n| Ok((200, held_json(&url, &format!("held-{}", n + 1)))),
        );
        let peers = links_with_orbit(
            "orbit-budget",
            None,
            Some(OrbitAccess::with_transport(transport)),
        );
        let refused = peers.call(workflow_stop()).await.unwrap_err();
        assert_eq!(refused.code, "capability_denied");
        assert!(
            refused.message.contains("fresh session"),
            "{}",
            refused.message
        );
        assert_eq!(session_reads(&asked), 2, "one read, one refresh, no more");
    }

    /// A held session expiring at `expires_at_ms`, for `environment:peer` at `url`.
    fn held_json_ending(url: &str, token: &str, expires_at_ms: u64) -> String {
        json!({"data": {"environment_id": PEER, "url": url, "pairing_id": 1,
            "token_type": "Bearer", "access_token": token,
            "expires_at": iso_from_ms(expires_at_ms)}, "meta": {}})
        .to_string()
    }

    /// A token that has ended is never put on the wire: not by a call, not after a recheck,
    /// not when a waiter gets it late from a shared Gateway read.
    #[tokio::test(flavor = "current_thread")]
    async fn an_ended_token_is_never_sent() {
        let sent: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        let url = orbit_peer(accepting(&["held-1"]), sent.clone()).await;
        let asked: Asked = Arc::default();
        let transport = fake_gateway(asked.clone(), Duration::ZERO, |_| Err("unused".into()));
        let peers = links_with_orbit(
            "orbit-ended",
            None,
            Some(OrbitAccess::with_transport(transport)),
        );
        let ended = Held {
            url: url.clone(),
            token: Secret::new("held-1"),
            expires_at_ms: now_ms() - 1,
            label: "Peer".into(),
        };
        // A call with it sends nothing.
        let outcome = peers
            .call_at(&workflow_stop(), "conn_workflow_stop", &ended.resolved())
            .await;
        assert!(matches!(outcome, Err(Attempt::Unauthorized)));
        // A recheck drops it.
        assert!(peers.recheck_held(PEER, ended.clone()).await.is_none());
        // A waiter that gets it from a read that already ended refuses it.
        let (sender, receiver) = tokio::sync::watch::channel(Some(Ok(ended)));
        crate::lock(&peers.fetching).insert(PEER.to_owned(), receiver);
        let refused = peers.orbit_session(PEER, None).await.err().unwrap();
        assert!(
            refused.message.contains("ended before it was used"),
            "{}",
            refused.message
        );
        drop(sender);
        assert!(sent.lock().unwrap().is_empty(), "an ended token was sent");
        assert!(asked.lock().unwrap().is_empty());
    }

    /// A Gateway read still running when the link changes cannot bring Orbit's session back:
    /// its caller gets the session, but it is not kept.
    #[tokio::test(flavor = "current_thread")]
    async fn a_read_running_during_unlink_keeps_nothing() {
        let (url, _) = fake_peer(vec![(200, good_descriptor().to_string())], "{}").await;
        let transport = fake_gateway(Arc::default(), Duration::from_millis(300), move |_| {
            Ok((200, held_json(&url, "held-1")))
        });
        let peers = links_with_orbit(
            "orbit-unlink-race",
            None,
            Some(OrbitAccess::with_transport(transport)),
        );
        let reading = {
            let peers = peers.clone();
            tokio::spawn(async move { peers.resolve(PEER).await.is_ok() })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        peers.unlink(PEER).await.unwrap();
        assert!(reading.await.unwrap(), "the call still got its session");
        assert!(
            peers.cached_held(PEER).is_none(),
            "the read brought the session back"
        );
    }

    /// `/mcp`'s preflight skips a stored link that lost its token, as calls do: Orbit's
    /// listing answers instead, at full access.
    #[tokio::test(flavor = "current_thread")]
    async fn preflight_skips_a_link_without_its_token() {
        let transport = fake_gateway(Arc::default(), Duration::ZERO, |path| {
            assert!(is_listing(path), "{path}");
            Ok(listing(
                path,
                vec![orbit_row(PEER, "Peer", "https://peer.test")],
                vec![],
            ))
        });
        let peers = links_with_orbit(
            "orbit-no-token",
            None,
            Some(OrbitAccess::with_transport(transport)),
        );
        store_link(&peers, dead_url(), now_ms() + 60_000).await;
        conn_support::secret_store::remove(&peers.secrets_dir, "peer-link-test").unwrap();
        let info = McpPeers(peers.clone()).get(PEER).await.unwrap().unwrap();
        assert_eq!(info.access, "full-access");
        // Without Orbit, the stored link is still what this environment knows.
        let alone = links_with_orbit("no-token-alone", None, None);
        store_link(&alone, dead_url(), now_ms() + 60_000).await;
        conn_support::secret_store::remove(&alone.secrets_dir, "peer-link-test").unwrap();
        assert_eq!(
            McpPeers(alone).get(PEER).await.unwrap().unwrap().access,
            "auto"
        );
    }

    /// While Orbit's session serves a stored link that expired, and Orbit does not answer a
    /// listing, the entry shows that session: probed at its address, with its end.
    #[tokio::test(flavor = "current_thread")]
    async fn a_listing_shows_the_session_calls_use() {
        let (url, _) = fake_peer(vec![(200, good_descriptor().to_string())], "{}").await;
        let held_url = url.clone();
        let transport = fake_gateway(Arc::default(), Duration::ZERO, move |path| {
            if is_listing(path) {
                return Err("down".into());
            }
            Ok((200, held_json(&held_url, "held-1")))
        });
        let peers = links_with_orbit(
            "orbit-list-held",
            None,
            Some(OrbitAccess::with_transport(transport)),
        );
        store_link(&peers, dead_url(), now_ms() - 1).await;
        assert_eq!(peers.call(workflow_stop()).await.unwrap(), json!({}));
        let listed = peers.list().await.unwrap();
        let entry = &listed[0];
        assert_eq!(entry["status"], "reachable", "{entry}");
        assert_eq!(entry["urls"], json!([url]));
        assert_eq!(entry["access"], "full-access");
        assert_eq!(entry["expiresAt"], "2099-01-01T00:00:00.000Z");
    }

    /// A failure that echoes the bearer reaches neither the answer nor `peer-links.json`: an
    /// address that answers with the bearer in its descriptor, and a peer that puts it in a
    /// broken answer.
    #[tokio::test(flavor = "current_thread")]
    async fn a_failure_echoing_the_bearer_is_not_kept() {
        // Orbit's address answers as another server, with the bearer in its name.
        let mut other = good_descriptor();
        other["environmentId"] = json!("environment:other");
        other["label"] = json!("leaks sekrit-held");
        let (url, _) = fake_peer(vec![(200, other.to_string())], "{}").await;
        let transport = fake_gateway(Arc::default(), Duration::ZERO, move |_| {
            Ok((200, held_json(&url, "sekrit-held")))
        });
        let peers = links_with_orbit(
            "orbit-echo-fail",
            None,
            Some(OrbitAccess::with_transport(transport)),
        );
        store_link(&peers, dead_url(), now_ms() - 1).await;
        let failed = peers.call(workflow_stop()).await.unwrap_err();
        assert!(failed.message.contains("<redacted>"), "{}", failed.message);
        assert!(!failed.message.contains("sekrit"), "{}", failed.message);
        let row = peers.read_row(PEER).await.unwrap().unwrap();
        assert!(row.last_error.is_some(), "the failure was recorded");
        let file = std::fs::read_to_string(&peers.file).unwrap();
        assert!(!file.contains("sekrit"), "{file}");

        // A stored link's peer answers in a broken shape that carries the bearer.
        let (url, _) = fake_peer_with(
            vec![(200, good_descriptor().to_string())],
            Arc::new(|_| json!({"jsonrpc": "2.0", "id": 1, "result": {"oops": "sekrit-bearer"}})),
        )
        .await;
        let peers = links_with_orbit("echo-broken", None, None);
        store_link(&peers, url, now_ms() + 60_000).await;
        conn_support::secret_store::write(&peers.secrets_dir, "peer-link-test", b"sekrit-bearer")
            .unwrap();
        let failed = peers.call(workflow_stop()).await.unwrap_err();
        assert!(!failed.message.contains("sekrit"), "{}", failed.message);
        let row = peers.read_row(PEER).await.unwrap().unwrap();
        assert!(row.last_error.is_some(), "the failure was recorded");
        let file = std::fs::read_to_string(&peers.file).unwrap();
        assert!(!file.contains("sekrit"), "{file}");
    }

    /// The `t3_*` name a pre-rename peer needs reuses the call's way in: a held session with
    /// less than a minute left is not read again from Orbit.
    #[tokio::test(flavor = "current_thread")]
    async fn the_t3_name_reuses_the_calls_session() {
        let (url, _) = fake_peer_with(
            vec![(200, good_descriptor().to_string())],
            Arc::new(|name| {
                if name == "t3_workflow_stop" {
                    json!({"jsonrpc": "2.0", "id": 1, "result": {
                        "content": [{"type": "text", "text": "{}"}]}})
                } else {
                    json!({"jsonrpc": "2.0", "id": 1, "error": {"code": -32602,
                        "message": format!("Tool '{name}' not found")}})
                }
            }),
        )
        .await;
        let asked: Asked = Arc::default();
        let transport = fake_gateway(asked.clone(), Duration::ZERO, move |_| {
            Ok((200, held_json_ending(&url, "held-1", now_ms() + 30_000)))
        });
        let peers = links_with_orbit(
            "orbit-short",
            None,
            Some(OrbitAccess::with_transport(transport)),
        );
        assert_eq!(peers.call(workflow_stop()).await.unwrap(), json!({}));
        assert_eq!(session_reads(&asked), 1);
    }

    /// A stored link without its token is no way in: when Orbit's listing fails or leaves the
    /// environment out, `/mcp`'s preflight knows nothing of it, never the link's narrow access.
    #[tokio::test(flavor = "current_thread")]
    async fn preflight_knows_nothing_of_a_tokenless_link_orbit_misses() {
        for rows in [None, Some(Vec::<Value>::new())] {
            let transport = fake_gateway(Arc::default(), Duration::ZERO, move |path| {
                assert!(is_listing(path), "{path}");
                match &rows {
                    None => Err("down".into()),
                    Some(rows) => Ok(listing(path, rows.clone(), vec![])),
                }
            });
            let peers = links_with_orbit(
                "orbit-tokenless",
                None,
                Some(OrbitAccess::with_transport(transport)),
            );
            store_link(&peers, dead_url(), now_ms() + 60_000).await;
            conn_support::secret_store::remove(&peers.secrets_dir, "peer-link-test").unwrap();
            assert_eq!(McpPeers(peers).get(PEER).await.unwrap(), None);
        }
    }
}

#[cfg(test)]
#[path = "peers_delegate_tests.rs"]
mod delegate_tests;
