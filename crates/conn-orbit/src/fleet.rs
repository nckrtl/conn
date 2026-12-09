//! Omega Fleet discovery, Instance lifecycle and held Conn Server sessions.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::gateway::{GatewayRequest, GatewayTransport, OrbitGateway};
use super::profile::{ProfileError, ProfileResult};
use super::projects::list_rows;
use super::tasks::PowerState;
use super::thread_start::{call_data, decode_operation, poll_operation};

/// Registration status of an Orbit Node or Instance on the Gateway.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrbitTargetStatus {
    Registered,
    SessionExpired,
}

/// Distinguishes a host Orbit Node from a per-project Orbit Instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OrbitTargetKind {
    /// Host `conn-server` running directly on an Orbit Node (e.g. `beast`, `nick`, `mini`).
    Node {
        node_name: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        roles: Vec<String>,
        /// The Gateway's `is_primary_agent`: this Node is the fleet's primary Conn entry point.
        #[serde(default)]
        is_primary_agent: bool,
    },
    /// Isolated Orbit Instance for a project branch on a Node.
    Instance {
        instance_id: i64,
        instance_name: String,
        project_id: Option<i64>,
        project_name: Option<String>,
        project_slug: Option<String>,
        node_name: Option<String>,
        instance_url: Option<String>,
        power_state: Option<PowerState>,
    },
}

/// One registered Orbit `conn-server` target — either a Node or an Instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrbitServerTarget {
    /// Gateway wire identifier (`environment_id` on the wire).
    pub server_id: String,
    pub label: String,
    pub url: String,
    pub server_version: Option<String>,
    pub registered_by: Option<String>,
    pub status: OrbitTargetStatus,
    pub cleanup_pending: bool,
    pub kind: OrbitTargetKind,
}

impl OrbitServerTarget {
    /// True when this target is an Orbit Node (`instance_id == None`).
    #[must_use]
    pub fn is_node(&self) -> bool {
        matches!(self.kind, OrbitTargetKind::Node { .. })
    }

    /// True when this target is an Orbit Instance (`instance_id == Some(_)`).
    #[must_use]
    pub fn is_instance(&self) -> bool {
        matches!(self.kind, OrbitTargetKind::Instance { .. })
    }

    /// Instance numeric id when this target is an Orbit Instance.
    #[must_use]
    pub fn instance_id(&self) -> Option<i64> {
        match &self.kind {
            OrbitTargetKind::Node { .. } => None,
            OrbitTargetKind::Instance { instance_id, .. } => Some(*instance_id),
        }
    }

    /// Power state for an Instance, or `None` for a host Node.
    #[must_use]
    pub fn power_state(&self) -> Option<PowerState> {
        match &self.kind {
            OrbitTargetKind::Node { .. } => None,
            OrbitTargetKind::Instance { power_state, .. } => *power_state,
        }
    }

    /// True for Nodes (always considered awake) and for running Instances.
    #[must_use]
    pub fn is_awake(&self) -> bool {
        match &self.kind {
            OrbitTargetKind::Node { .. } => true,
            OrbitTargetKind::Instance { power_state, .. } => {
                !matches!(power_state, Some(PowerState::Stopped))
            }
        }
    }

    /// Host node name (`beast`, `nick`, …) for both Nodes and Instances.
    #[must_use]
    pub fn node_name(&self) -> Option<&str> {
        match &self.kind {
            OrbitTargetKind::Node { node_name, .. } => Some(node_name.as_str()),
            OrbitTargetKind::Instance { node_name, .. } => {
                node_name.as_deref().or(self.registered_by.as_deref())
            }
        }
    }

    /// Orbit roles attached to this Node (empty for Instances or nodes without roles).
    #[must_use]
    pub fn roles(&self) -> &[String] {
        match &self.kind {
            OrbitTargetKind::Node { roles, .. } => roles.as_slice(),
            OrbitTargetKind::Instance { .. } => &[],
        }
    }

    /// True when this target is an Orbit Node carrying the `"agent"` role.
    #[must_use]
    pub fn has_agent_role(&self) -> bool {
        match &self.kind {
            OrbitTargetKind::Node { roles, .. } => {
                roles.iter().any(|r| r.eq_ignore_ascii_case("agent"))
            }
            OrbitTargetKind::Instance { .. } => false,
        }
    }

    /// True when the Gateway marks this Node as the primary agent (`is_primary_agent`).
    #[must_use]
    pub fn is_primary_agent(&self) -> bool {
        matches!(
            self.kind,
            OrbitTargetKind::Node {
                is_primary_agent: true,
                ..
            }
        )
    }

    /// Human-readable primary title (`beast` for a Node; `dlf-leden / task-6169` for an Instance).
    #[must_use]
    pub fn display_title(&self) -> String {
        match &self.kind {
            OrbitTargetKind::Node { .. } => self.label.clone(),
            OrbitTargetKind::Instance {
                instance_name,
                project_name,
                project_slug,
                ..
            } => {
                let project = project_name
                    .as_deref()
                    .or(project_slug.as_deref())
                    .filter(|s| !s.is_empty());
                match project {
                    Some(proj) => format!("{proj} / {instance_name}"),
                    None => self.label.clone(),
                }
            }
        }
    }

    /// Compact secondary description (`10.44.0.7:3773 · v0.1.6` or `on beast · running`).
    #[must_use]
    pub fn display_subtitle(&self) -> String {
        let short_url = self
            .url
            .strip_prefix("https://")
            .or_else(|| self.url.strip_prefix("http://"))
            .unwrap_or(&self.url);
        match &self.kind {
            OrbitTargetKind::Node { .. } => match &self.server_version {
                Some(ver) if !ver.is_empty() => format!("{short_url} · {ver}"),
                _ => short_url.to_owned(),
            },
            OrbitTargetKind::Instance {
                node_name,
                power_state,
                instance_url,
                ..
            } => {
                let mut parts = Vec::with_capacity(3);
                if let Some(node) = node_name.as_deref().or(self.registered_by.as_deref()) {
                    parts.push(format!("on {node}"));
                }
                if let Some(state) = power_state {
                    parts.push(match state {
                        PowerState::Running => "running".to_owned(),
                        PowerState::Stopped => "stopped".to_owned(),
                    });
                }
                if let Some(host) = instance_url.as_deref().and_then(|u| {
                    u.strip_prefix("https://")
                        .or_else(|| u.strip_prefix("http://"))
                }) {
                    parts.push(host.to_owned());
                } else {
                    parts.push(short_url.to_owned());
                }
                parts.join(" · ")
            }
        }
    }
}

/// A core Orbit Node record. Its addresses identify the Node itself.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct OrbitFleetNode {
    pub name: String,
    pub host: String,
    pub wireguard_ip: Option<String>,
    #[serde(default)]
    pub online: bool,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    roles: Vec<NodeRole>,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
struct NodeRole {
    role: String,
    status: String,
}

/// Recognizes an untagged Instance session saved on Orbit's default Conn proxy port range.
#[must_use]
pub fn is_legacy_instance_url(raw: &str) -> bool {
    server_url(raw)
        .and_then(|url| url.port())
        .is_some_and(|port| (3800..=3999).contains(&port))
}

/// Harmonized view of Orbit Nodes and Orbit Instances available to this caller.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrbitFleet {
    /// Conn environment IDs from a complete core Instance inventory, including inactive records.
    pub instance_environment_ids: Option<std::collections::HashSet<String>>,
    /// Orbit Nodes visible in the registry, including those without a Conn Server.
    pub registry_nodes: Vec<OrbitFleetNode>,
    pub nodes: Vec<OrbitServerTarget>,
    pub instances: Vec<OrbitServerTarget>,
    /// The local Node's name given to [`Self::from_targets`], for [`Self::primary_agent_node`].
    pub local_node_name: Option<String>,
}

impl OrbitFleet {
    /// Splits raw Gateway targets into sorted `nodes` (local node first) and `instances`
    /// (running instances first, then alphabetical by title).
    #[must_use]
    pub fn from_targets(targets: Vec<OrbitServerTarget>, local_node_name: Option<&str>) -> Self {
        let mut nodes = Vec::new();
        let mut instances = Vec::new();
        for target in targets {
            if target.cleanup_pending {
                continue;
            }
            if target.is_node() {
                nodes.push(target);
            } else {
                instances.push(target);
            }
        }

        nodes.sort_by(|a, b| {
            let a_local = local_node_name.is_some_and(|n| a.label.eq_ignore_ascii_case(n));
            let b_local = local_node_name.is_some_and(|n| b.label.eq_ignore_ascii_case(n));
            b_local.cmp(&a_local).then_with(|| {
                a.label
                    .to_ascii_lowercase()
                    .cmp(&b.label.to_ascii_lowercase())
            })
        });

        instances.sort_by(|a, b| {
            let a_running = matches!(a.power_state(), Some(PowerState::Running));
            let b_running = matches!(b.power_state(), Some(PowerState::Running));
            b_running.cmp(&a_running).then_with(|| {
                a.display_title()
                    .to_ascii_lowercase()
                    .cmp(&b.display_title().to_ascii_lowercase())
            })
        });

        Self {
            instance_environment_ids: None,
            registry_nodes: Vec::new(),
            nodes,
            instances,
            local_node_name: local_node_name.map(str::to_owned),
        }
    }

    /// Re-associates a saved standalone Conn Server with a core Node by name and address.
    /// The saved URL and environment ID remain authoritative for that connection.
    pub fn include_saved_node(&mut self, id: &str, label: &str, url: &str) {
        if self.find_by_server_id(id).is_some() {
            return;
        }
        let Some(url) = server_url(url) else {
            return;
        };
        let Some(node) = self.registry_nodes.iter().find(|node| {
            (node.name == label || node.name == id)
                && url.host_str().is_some_and(|host| {
                    host.eq_ignore_ascii_case(&node.host)
                        || node.wireguard_ip.as_deref() == Some(host)
                })
        }) else {
            return;
        };
        self.nodes.push(OrbitServerTarget {
            server_id: id.to_owned(),
            label: node.name.clone(),
            url: url.to_string(),
            server_version: None,
            registered_by: Some(node.name.clone()),
            status: OrbitTargetStatus::Registered,
            cleanup_pending: false,
            kind: OrbitTargetKind::Node {
                node_name: node.name.clone(),
                roles: node
                    .roles
                    .iter()
                    .filter(|role| role.status == "active")
                    .map(|role| role.role.clone())
                    .collect(),
                is_primary_agent: false,
            },
        });
        let local = self.local_node_name.as_deref();
        self.nodes.sort_by(|a, b| {
            deterministic_node_order(a, local).cmp(&deterministic_node_order(b, local))
        });
    }

    /// Looks up any Node or Instance by its Gateway `server_id`.
    #[must_use]
    pub fn find_by_server_id(&self, server_id: &str) -> Option<&OrbitServerTarget> {
        self.nodes
            .iter()
            .chain(self.instances.iter())
            .find(|t| t.server_id == server_id)
    }

    /// Looks up any Node or Instance matching `url` (ignoring trailing slashes).
    #[must_use]
    pub fn find_by_url(&self, url: &str) -> Option<&OrbitServerTarget> {
        let needle = url.trim_end_matches('/');
        self.nodes
            .iter()
            .chain(self.instances.iter())
            .find(|t| t.url.trim_end_matches('/') == needle)
    }

    /// Number of running Instances.
    #[must_use]
    pub fn running_instance_count(&self) -> usize {
        self.instances
            .iter()
            .filter(|t| matches!(t.power_state(), Some(PowerState::Running)))
            .count()
    }

    /// All Orbit Nodes carrying the `"agent"` role.
    #[must_use]
    pub fn agent_nodes(&self) -> Vec<&OrbitServerTarget> {
        self.nodes
            .iter()
            .filter(|node| node.has_agent_role())
            .collect()
    }

    /// Preferred default Orbit Node entry point: [`select_primary_agent_node`] with the local
    /// Node this fleet was built with.
    #[must_use]
    pub fn primary_agent_node(&self) -> Option<&OrbitServerTarget> {
        select_primary_agent_node(&self.nodes, self.local_node_name.as_deref())
    }

    /// Selects the primary `agent`-role Node from this fleet, falling back only to
    /// `local_node_name` when that local host Node is registered (otherwise `None`, e.g. on iOS).
    ///
    /// Delegates to [`select_primary_agent_node`]; see its docs for the full selection order and
    /// the Gateway pairing + token-exchange flow needed to connect to the selected node.
    #[must_use]
    pub fn select_primary_agent_node(
        &self,
        local_node_name: Option<&str>,
    ) -> Option<&OrbitServerTarget> {
        select_primary_agent_node(&self.nodes, local_node_name)
    }
}

fn matches_local_node(target: &OrbitServerTarget, local_node_name: Option<&str>) -> bool {
    let Some(needle) = local_node_name.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    target
        .node_name()
        .is_some_and(|name| name.eq_ignore_ascii_case(needle))
        || target.label.eq_ignore_ascii_case(needle)
}

fn deterministic_node_order<'a>(
    target: &'a OrbitServerTarget,
    local_node_name: Option<&str>,
) -> (bool, String, &'a str) {
    (
        !matches_local_node(target, local_node_name),
        target.label.to_ascii_lowercase(),
        target.server_id.as_str(),
    )
}

/// Selects the primary agent among connectable Nodes, falling back to the local Node.
#[must_use]
pub fn select_primary_agent_node<'a>(
    targets: &'a [OrbitServerTarget],
    local_node_name: Option<&str>,
) -> Option<&'a OrbitServerTarget> {
    agent_entry_node(targets, local_node_name).or_else(|| {
        eligible_nodes(targets)
            .filter(|node| matches_local_node(node, local_node_name))
            .min_by_key(|node| deterministic_node_order(node, local_node_name))
    })
}

/// The agent entry point among registered host Nodes: the Node the Gateway marks
/// `is_primary_agent`, else the only Node with the `"agent"` role. `None` when no Node is primary
/// and zero or several Nodes carry the role. `local_node_name` only breaks ties.
fn agent_entry_node<'a>(
    targets: &'a [OrbitServerTarget],
    local_node_name: Option<&str>,
) -> Option<&'a OrbitServerTarget> {
    if let Some(primary) = eligible_nodes(targets)
        .filter(|node| node.is_primary_agent())
        .min_by_key(|node| deterministic_node_order(node, local_node_name))
    {
        return Some(primary);
    }
    let mut agents = eligible_nodes(targets).filter(|node| node.has_agent_role());
    match (agents.next(), agents.next()) {
        (Some(only), None) => Some(only),
        _ => None,
    }
}

fn eligible_nodes(targets: &[OrbitServerTarget]) -> impl Iterator<Item = &OrbitServerTarget> {
    targets.iter().filter(|target| {
        target.is_node()
            && !target.cleanup_pending
            && target.status == OrbitTargetStatus::Registered
    })
}

/// One-time pairing link minted by Orbit Gateway for a Node or Instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrbitPairingTicket {
    pub server_id: String,
    pub pairing_url: String,
    pub expires_at: String,
}

impl OrbitPairingTicket {
    /// Extracts the `#token=<code>` pairing code from `pairing_url`.
    #[must_use]
    pub fn pairing_code(&self) -> Option<String> {
        let parsed = url::Url::parse(&self.pairing_url).ok()?;
        let code = parsed.fragment()?.strip_prefix("token=")?;
        if code.is_empty() {
            None
        } else {
            Some(code.to_owned())
        }
    }

    /// Extracts the normalized HTTP base URL (`http://host:port/`) from `pairing_url`.
    #[must_use]
    pub fn http_base_url(&self) -> Option<url::Url> {
        let mut parsed = url::Url::parse(&self.pairing_url).ok()?;
        parsed.set_path("/");
        parsed.set_query(None);
        parsed.set_fragment(None);
        Some(parsed)
    }
}

/// Outcome of checking whether a cached bearer token is still accepted by a `conn-server`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BearerCheckOutcome {
    /// The server accepted the bearer token (or does not expose `/api/auth/session`).
    Valid,
    /// The server explicitly rejected the bearer token (401/403 or `authenticated: false`).
    Rejected,
    /// The server could not be reached or answered 5xx; keep the cached token for retry.
    Unreachable,
}

/// Resolved connection plan for an Orbit `conn-server` target (steps 2–4 of the Orbit flow).
#[derive(Clone, PartialEq, Eq)]
pub enum EnvironmentConnectPlan {
    /// Reuse the caller's cached bearer token against `server_url`.
    ReuseBearer { server_url: String, bearer: String },
    /// Exchange a freshly minted single-use pairing code against `server_url`.
    PairWithCode {
        server_url: String,
        pairing_code: String,
        expires_at: String,
    },
}

impl std::fmt::Debug for EnvironmentConnectPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ReuseBearer { server_url, .. } => f
                .debug_struct("ReuseBearer")
                .field("server_url", server_url)
                .field("bearer", &"<redacted>")
                .finish(),
            Self::PairWithCode {
                server_url,
                expires_at,
                ..
            } => f
                .debug_struct("PairWithCode")
                .field("server_url", server_url)
                .field("pairing_code", &"<redacted>")
                .field("expires_at", expires_at)
                .finish(),
        }
    }
}

/// Probes `GET {server_url}/api/auth/session` with `Authorization: Bearer {bearer}` to distinguish
/// a revoked/expired cached bearer from a valid session or transient network failure.
pub async fn check_bearer_session(server_url: &str, bearer: &str) -> BearerCheckOutcome {
    let Ok(base) = url::Url::parse(server_url.trim()) else {
        return BearerCheckOutcome::Unreachable;
    };
    let Ok(session_url) = base.join("api/auth/session") else {
        return BearerCheckOutcome::Unreachable;
    };
    let Ok(client) = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .redirect(reqwest::redirect::Policy::none())
        .build()
    else {
        return BearerCheckOutcome::Unreachable;
    };
    let Ok(response) = client
        .get(session_url)
        .header(reqwest::header::ACCEPT, "application/json")
        .bearer_auth(bearer)
        .send()
        .await
    else {
        return BearerCheckOutcome::Unreachable;
    };
    let status = response.status().as_u16();
    if status == 401 || status == 403 {
        return BearerCheckOutcome::Rejected;
    }
    if (200..300).contains(&status) {
        if let Ok(body) = response.text().await
            && let Ok(parsed) = serde_json::from_str::<Value>(&body)
            && parsed.get("authenticated").and_then(Value::as_bool) == Some(false)
        {
            return BearerCheckOutcome::Rejected;
        }
        return BearerCheckOutcome::Valid;
    }
    if status == 404 {
        return BearerCheckOutcome::Valid;
    }
    BearerCheckOutcome::Unreachable
}

/// Client for Orbit Node & Instance discovery, pairing, and waking.
#[derive(Clone)]
pub struct OrbitFleetClient {
    transport: Arc<dyn GatewayTransport>,
}

impl std::fmt::Debug for OrbitFleetClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OrbitFleetClient").finish_non_exhaustive()
    }
}

impl OrbitFleetClient {
    /// Builds a fleet client backed by the live macOS `OrbitGateway`.
    pub fn live() -> Result<Self, super::gateway::GatewayError> {
        Ok(Self::new(Arc::new(OrbitGateway::new()?)))
    }

    /// Builds a fleet client backed by an arbitrary [`GatewayTransport`] (live or mock).
    #[must_use]
    pub fn new(transport: Arc<dyn GatewayTransport>) -> Self {
        Self { transport }
    }

    /// Lists connectable targets from the core fleet registries. A Node with a registered host
    /// Conn Server (`conn` object) appears in `fleet.nodes`; every Node appears in
    /// `fleet.registry_nodes`.
    pub async fn list_fleet(&self, local_node_name: Option<&str>) -> ProfileResult<OrbitFleet> {
        let (nodes, instances, projects) = tokio::try_join!(
            list_rows(&*self.transport, GatewayRequest::get("/nodes").at_root()),
            list_rows(
                &*self.transport,
                GatewayRequest::get("/instances").at_root()
            ),
            list_rows(&*self.transport, GatewayRequest::get("/projects").at_root()),
        )?;
        let project_names: std::collections::HashMap<_, _> = projects
            .iter()
            .filter_map(|row| Some((row["id"].as_i64()?, row["name"].as_str()?)))
            .collect();
        let mut targets: Vec<OrbitServerTarget> =
            nodes.iter().filter_map(decode_node_target).collect();
        targets.extend(instances.iter().filter_map(|row| {
            let project_name = row["project_id"]
                .as_i64()
                .and_then(|id| project_names.get(&id).copied());
            decode_instance_target(row, project_name)
        }));
        let mut fleet = OrbitFleet::from_targets(targets, local_node_name);
        fleet.instance_environment_ids = Some(
            instances
                .iter()
                .filter_map(|row| row["conn"]["environment_id"].as_str().map(str::to_owned))
                .collect(),
        );
        fleet.registry_nodes = nodes
            .into_iter()
            .filter_map(|row| serde_json::from_value(row).ok())
            .collect();
        Ok(fleet)
    }

    /// Retained for callers with pre-cutover pairing state.
    pub async fn mint_pairing(&self, _server_id: &str) -> ProfileResult<OrbitPairingTicket> {
        Err(ProfileError::Unsupported)
    }

    /// Reads the current held session, polling the hold Operation before reading it again.
    pub async fn held_session(&self, server_id: &str) -> ProfileResult<OrbitHeldSession> {
        let path = format!("/environments/{server_id}/session");
        let read = || self.transport.send(GatewayRequest::get(&path));
        tokio::time::timeout(Duration::from_secs(60), async {
            loop {
                let response = read()
                    .await
                    .map_err(|error| ProfileError::Unreachable(error.to_string()))?;
                let status = response.status;
                let data = match super::thread_start::parse_response_envelope(&path, response) {
                    Ok(envelope) => envelope
                        .get("data")
                        .cloned()
                        .ok_or_else(|| invalid(&path))?,
                    Err(ProfileError::Gateway {
                        code, status: 409, ..
                    }) if code == "conn.session_pending" => {
                        tokio::time::sleep(Duration::from_secs(2)).await;
                        continue;
                    }
                    Err(error) => return Err(error),
                };
                match status {
                    200 => {
                        return decode_held_session(&data, server_id).ok_or_else(|| invalid(&path));
                    }
                    202 => {
                        let op = decode_operation(&data, &path)?;
                        poll_operation(&*self.transport, op, Duration::from_secs(60)).await?;
                    }
                    _ => return Err(invalid(&path)),
                }
            }
        })
        .await
        .map_err(|_| ProfileError::Gateway {
            code: "conn.session_timeout".to_owned(),
            message: "Timed out waiting for an Orbit held session.".to_owned(),
            status: 504,
        })?
    }

    async fn start_wake(
        &self,
        instance_id: i64,
    ) -> ProfileResult<super::thread_start::OrbitOperation> {
        let path = format!("/instances/{instance_id}/wake");
        let data = call_data(&*self.transport, GatewayRequest::post(&path).at_root()).await?;
        decode_operation(&data, &path)
    }

    /// Requests Orbit to wake a stopped Instance and returns the Operation UUID.
    pub async fn wake_instance(&self, instance_id: i64) -> ProfileResult<Option<String>> {
        Ok(Some(self.start_wake(instance_id).await?.id))
    }

    /// Requests Orbit to wake a stopped Instance and waits for the Operation to finish.
    pub async fn wake_and_wait_instance(&self, instance_id: i64) -> ProfileResult<()> {
        let op = self.start_wake(instance_id).await?;
        poll_operation(&*self.transport, op, Duration::from_secs(60)).await?;
        Ok(())
    }

    /// Reuses a saved bearer when the Conn Server accepts it, or reads its held session.
    pub async fn resolve_environment_connect<F, Fut>(
        &self,
        server_id: &str,
        cached_bearer: Option<&str>,
        verify_bearer: F,
    ) -> ProfileResult<EnvironmentConnectPlan>
    where
        F: FnOnce(String, String) -> Fut,
        Fut: Future<Output = BearerCheckOutcome>,
    {
        if let Some(bearer) = cached_bearer.map(str::trim).filter(|s| !s.is_empty()) {
            let fleet = self.list_fleet(None).await?;
            if let Some(target) = fleet.find_by_server_id(server_id)
                && verify_bearer(target.url.clone(), bearer.to_owned()).await
                    != BearerCheckOutcome::Rejected
            {
                return Ok(EnvironmentConnectPlan::ReuseBearer {
                    server_url: target.url.clone(),
                    bearer: bearer.to_owned(),
                });
            }
        }
        let session = self.held_session(server_id).await?;
        Ok(EnvironmentConnectPlan::ReuseBearer {
            server_url: session.url.to_string(),
            bearer: session.access_token,
        })
    }

    /// Reads unpushed git work directly from the Instance's Conn Server using the held session.
    pub async fn instance_work(&self, environment_id: &str) -> ProfileResult<Value> {
        let client = reqwest::Client::builder()
            .use_preconfigured_tls(
                super::gateway::http_tls_config()
                    .map_err(|error| ProfileError::Unreachable(error.to_string()))?,
            )
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(15))
            .build()
            .map_err(|error| ProfileError::Unreachable(error.to_string()))?;
        for retry in [false, true] {
            let session = self.held_session(environment_id).await?;
            let url = session
                .url
                .join("/api/orbit/work")
                .map_err(|_| invalid("/api/orbit/work"))?;
            let response = client
                .get(url)
                .bearer_auth(session.access_token)
                .send()
                .await
                .map_err(|error| ProfileError::Unreachable(error.to_string()))?;
            if response.status().as_u16() == 401 && !retry {
                continue;
            }
            if !response.status().is_success() {
                return Err(ProfileError::Gateway {
                    code: "conn.work_read_failed".to_owned(),
                    message: format!(
                        "Conn Server answered {} while reading unpushed work.",
                        response.status()
                    ),
                    status: response.status().as_u16(),
                });
            }
            return response
                .json()
                .await
                .map_err(|_| invalid("/api/orbit/work"));
        }
        Err(invalid("/api/orbit/work"))
    }
}

/// A bearer session held by Omega for a single Conn environment.
#[derive(Clone, PartialEq, Eq)]
pub struct OrbitHeldSession {
    pub environment_id: String,
    pub url: url::Url,
    pub access_token: String,
    pub expires_at: Option<String>,
}

impl std::fmt::Debug for OrbitHeldSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OrbitHeldSession")
            .field("environment_id", &self.environment_id)
            .field("url", &self.url)
            .field("expires_at", &self.expires_at)
            .finish_non_exhaustive()
    }
}

fn server_url(raw: &str) -> Option<url::Url> {
    let url = url::Url::parse(raw).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && url.has_host()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none())
    .then_some(url)
}

fn decode_held_session(data: &Value, id: &str) -> Option<OrbitHeldSession> {
    if data["environment_id"] != id || data["token_type"] != "Bearer" {
        return None;
    }
    let access_token = data["access_token"].as_str()?.trim();
    if access_token.is_empty() {
        return None;
    }
    Some(OrbitHeldSession {
        environment_id: id.to_owned(),
        url: server_url(data["url"].as_str()?)?,
        access_token: access_token.to_owned(),
        expires_at: data["expires_at"].as_str().map(str::to_owned),
    })
}

pub(crate) fn decode_node_target(row: &Value) -> Option<OrbitServerTarget> {
    // Core Node records are keyed by `name` + `host` (unlike Instance rows, which carry numeric `id`).
    if row.get("id").is_some() || row.get("host").and_then(Value::as_str).is_none() {
        return None;
    }
    let conn = row.get("conn")?.as_object()?;
    let server_id = conn.get("environment_id")?.as_str()?.trim().to_owned();
    if server_id.is_empty() {
        return None;
    }
    let url = server_url(conn.get("url")?.as_str()?)?.to_string();
    let node_name = row.get("name")?.as_str()?.to_owned();
    let label = conn
        .get("label")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&node_name)
        .to_owned();
    let is_primary_agent = conn
        .get("is_primary_agent")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let roles = row
        .get("roles")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter(|item| item["status"] == "active")
                .filter_map(|item| item["role"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    Some(OrbitServerTarget {
        server_id,
        label,
        url,
        server_version: None,
        registered_by: Some(node_name.clone()),
        status: OrbitTargetStatus::Registered,
        cleanup_pending: false,
        kind: OrbitTargetKind::Node {
            node_name,
            roles,
            is_primary_agent,
        },
    })
}

pub(crate) fn decode_instance_target(
    row: &Value,
    project_name: Option<&str>,
) -> Option<OrbitServerTarget> {
    if row["status"] != "active" {
        return None;
    }
    let id = row["id"].as_i64()?;
    let name = row["name"].as_str()?.to_owned();
    let node = row["node"].as_str().map(str::to_owned);
    let server_id = row["conn"]["environment_id"].as_str()?.to_owned();
    let url = server_url(row["conn"]["url"].as_str()?)?.to_string();
    let power_state = match row["power"].as_str() {
        Some("awake") => Some(PowerState::Running),
        Some("asleep") => Some(PowerState::Stopped),
        _ => None,
    };
    Some(OrbitServerTarget {
        server_id,
        label: name.clone(),
        url,
        server_version: None,
        registered_by: node.clone(),
        status: OrbitTargetStatus::Registered,
        cleanup_pending: false,
        kind: OrbitTargetKind::Instance {
            instance_id: id,
            instance_name: name,
            project_id: row["project_id"].as_i64(),
            project_name: project_name.map(str::to_owned),
            project_slug: row["project"].as_str().map(str::to_owned),
            node_name: node,
            instance_url: row["url"].as_str().map(str::to_owned),
            power_state,
        },
    })
}

fn invalid(path: &str) -> ProfileError {
    ProfileError::InvalidResponse {
        path: path.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::gateway::{BoxFuture, GatewayError, GatewayResponse};

    struct MockGateway {
        handler:
            Mutex<Box<dyn FnMut(GatewayRequest) -> Result<GatewayResponse, GatewayError> + Send>>,
    }

    impl MockGateway {
        fn new(
            f: impl FnMut(GatewayRequest) -> Result<GatewayResponse, GatewayError> + Send + 'static,
        ) -> Arc<Self> {
            Arc::new(Self {
                handler: Mutex::new(Box::new(f)),
            })
        }
    }

    impl GatewayTransport for MockGateway {
        fn send(
            &self,
            request: GatewayRequest,
        ) -> BoxFuture<'_, Result<GatewayResponse, GatewayError>> {
            let res = (self.handler.lock().unwrap_or_else(|e| e.into_inner()))(request);
            Box::pin(async move { res })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn held_session_polls_uuid_then_rereads_session() {
        let session_path = "/environments/env-demo/session";
        let id = "9e0ca5d8-da15-4f2c-a30a-5e11629c94ec";
        let mut calls = 0;
        let transport = MockGateway::new(move |request| {
            assert!(super::super::gateway::checked_url(&request).is_ok());
            let (path, status, data) = match calls {
                0 => (
                    session_path,
                    202,
                    serde_json::json!({
                        "id": id, "kind":"conn.session_hold", "status":"running", "poll_after_seconds":2,
                        "input":{"held_id":7,"instance_id":42,"consumer":"phone"}
                    }),
                ),
                1 => {
                    assert!(request.root);
                    assert_eq!(request.path, format!("/operations/{id}"));
                    (
                        "/operations/9e0ca5d8-da15-4f2c-a30a-5e11629c94ec",
                        200,
                        serde_json::json!({
                            "id":id,"kind":"conn.session_hold","status":"succeeded","result":{"instance_id":42}
                        }),
                    )
                }
                2 => (
                    session_path,
                    200,
                    serde_json::json!({
                        "environment_id":"env-demo","url":"http://10.44.0.5:3800","token_type":"Bearer",
                        "access_token":"fixture-secret","expires_at":null
                    }),
                ),
                _ => panic!("unexpected call"),
            };
            calls += 1;
            assert_eq!(request.path, path);
            Ok(GatewayResponse {
                status,
                body: serde_json::json!({"data":data}).to_string(),
            })
        });
        let start = tokio::time::Instant::now();
        let held = OrbitFleetClient::new(transport)
            .held_session("env-demo")
            .await
            .expect("held");
        assert!(start.elapsed() >= Duration::from_secs(2));
        assert_eq!(held.access_token, "fixture-secret");
        assert!(!format!("{held:?}").contains("fixture-secret"));
    }

    #[test]
    fn deserializes_legacy_orbit_targets_without_agent_fields() {
        let legacy_target_json = serde_json::json!({
            "server_id": "node-nick",
            "label": "nick",
            "url": "http://10.44.0.6:3773",
            "server_version": "0.1.7",
            "registered_by": "nick",
            "status": "registered",
            "cleanup_pending": false,
            "kind": {
                "kind": "node",
                "node_name": "nick"
            }
        })
        .to_string();
        let target: OrbitServerTarget =
            serde_json::from_str(&legacy_target_json).expect("legacy OrbitServerTarget");
        assert!(target.is_node());
        assert!(target.roles().is_empty());
        assert!(!target.has_agent_role());
    }

    fn make_node(
        server_id: &str,
        label: &str,
        node_name: &str,
        roles: &[&str],
        status: OrbitTargetStatus,
        cleanup_pending: bool,
    ) -> OrbitServerTarget {
        OrbitServerTarget {
            server_id: server_id.to_owned(),
            label: label.to_owned(),
            url: format!("http://10.44.0.10:3773/{server_id}"),
            server_version: Some("0.1.7".to_owned()),
            registered_by: Some(node_name.to_owned()),
            status,
            cleanup_pending,
            kind: OrbitTargetKind::Node {
                node_name: node_name.to_owned(),
                roles: roles.iter().map(|r| (*r).to_owned()).collect(),
                is_primary_agent: false,
            },
        }
    }

    fn as_primary(mut node: OrbitServerTarget) -> OrbitServerTarget {
        if let OrbitTargetKind::Node {
            is_primary_agent, ..
        } = &mut node.kind
        {
            *is_primary_agent = true;
        }
        node
    }

    fn make_instance(server_id: &str, label: &str, instance_id: i64) -> OrbitServerTarget {
        OrbitServerTarget {
            server_id: server_id.to_owned(),
            label: label.to_owned(),
            url: format!("http://10.44.0.10:3800/{server_id}"),
            server_version: Some("0.1.7".to_owned()),
            registered_by: Some("beast".to_owned()),
            status: OrbitTargetStatus::Registered,
            cleanup_pending: false,
            kind: OrbitTargetKind::Instance {
                instance_id,
                instance_name: label.to_owned(),
                project_id: Some(1),
                project_name: Some("Orbit".to_owned()),
                project_slug: Some("orbit".to_owned()),
                node_name: Some("beast".to_owned()),
                instance_url: None,
                power_state: Some(PowerState::Running),
            },
        }
    }

    #[test]
    fn select_primary_agent_node_prefers_primary_then_sole_agent_then_local() {
        let nick = make_node(
            "node-nick",
            "nick",
            "nick",
            &[],
            OrbitTargetStatus::Registered,
            false,
        );
        let beast_agent = make_node(
            "node-beast",
            "beast",
            "beast",
            &["router", "agent"],
            OrbitTargetStatus::Registered,
            false,
        );
        let mini_agent = make_node(
            "node-mini",
            "mini",
            "mini",
            &["agent"],
            OrbitTargetStatus::Registered,
            false,
        );
        let instance = make_instance("inst-1", "orbit / main", 42);

        // 1. The Gateway's primary agent wins over the local node and the alphabetical order.
        let targets = vec![
            instance.clone(),
            nick.clone(),
            beast_agent.clone(),
            as_primary(mini_agent.clone()),
        ];
        assert_eq!(
            select_primary_agent_node(&targets, Some("nick")).map(|n| n.server_id.as_str()),
            Some("node-mini"),
            "is_primary_agent wins over the local node and the other agent node"
        );
        assert_eq!(
            select_primary_agent_node(&targets, None).map(|n| n.server_id.as_str()),
            Some("node-mini"),
            "iOS caller (no local_node_name) picks the primary agent node"
        );

        // 2. No primary and exactly one agent-role node: that node.
        let one_agent = vec![instance.clone(), nick.clone(), beast_agent.clone()];
        assert_eq!(
            select_primary_agent_node(&one_agent, Some("nick")).map(|n| n.server_id.as_str()),
            Some("node-beast"),
            "the only agent-role node wins over the local node"
        );

        // No primary and several agent-role nodes: no guess, only the local fallback.
        let two_agents = vec![beast_agent, mini_agent, nick.clone()];
        assert_eq!(
            select_primary_agent_node(&two_agents, Some("nick")).map(|n| n.server_id.as_str()),
            Some("node-nick"),
            "several agent nodes without a primary fall back to the local node"
        );
        assert_eq!(
            select_primary_agent_node(&two_agents, None),
            None,
            "several agent nodes without a primary and no local node: None"
        );

        // 3. No `"agent"`-role node: desktop falls back to local registered node; iOS gets None.
        let no_agents = vec![
            instance,
            make_node(
                "node-beast",
                "beast",
                "beast",
                &["router"],
                OrbitTargetStatus::Registered,
                false,
            ),
            nick,
        ];
        assert_eq!(
            select_primary_agent_node(&no_agents, Some("NICK")).map(|n| n.server_id.as_str()),
            Some("node-nick"),
            "desktop falls back to matching local node case-insensitively"
        );
        assert_eq!(
            select_primary_agent_node(&no_agents, Some("iphone")),
            None,
            "iOS node name not hosting conn-server returns None when no agent-role node exists"
        );
        assert_eq!(
            select_primary_agent_node(&no_agents, None),
            None,
            "unset local_node_name returns None when no agent-role node exists"
        );
        assert_eq!(
            select_primary_agent_node(&no_agents, Some("   ")),
            None,
            "whitespace-only local_node_name is treated as unset"
        );
        assert_eq!(
            select_primary_agent_node(&[], Some("nick")),
            None,
            "empty target list returns None"
        );
    }

    #[test]
    fn select_primary_agent_node_skips_expired_cleanup_and_instances() {
        let expired_agent = make_node(
            "node-mini",
            "mini",
            "mini",
            &["agent"],
            OrbitTargetStatus::SessionExpired,
            false,
        );
        let cleaning_agent = make_node(
            "node-old",
            "old",
            "old",
            &["agent"],
            OrbitTargetStatus::Registered,
            true,
        );
        let healthy_agent = make_node(
            "node-beast",
            "beast",
            "beast",
            &["agent"],
            OrbitTargetStatus::Registered,
            false,
        );
        let instance = make_instance("inst-99", "orbit / task", 99);

        let targets = vec![
            expired_agent.clone(),
            cleaning_agent.clone(),
            instance.clone(),
            healthy_agent.clone(),
        ];
        assert_eq!(
            select_primary_agent_node(&targets, None).map(|n| n.server_id.as_str()),
            Some("node-beast"),
            "expired and cleanup_pending agent nodes are skipped"
        );

        let only_unusable = vec![expired_agent, cleaning_agent, instance];
        assert_eq!(
            select_primary_agent_node(&only_unusable, Some("mini")),
            None,
            "expired local node is not selected"
        );

        let other_agent = make_node(
            "node-zed",
            "zed",
            "zed",
            &["agent"],
            OrbitTargetStatus::Registered,
            false,
        );
        let remote_agents =
            OrbitFleet::from_targets(vec![healthy_agent.clone(), other_agent], Some("nick"));
        assert_eq!(
            remote_agents.primary_agent_node(),
            None,
            "two unmarked remote agent nodes and no local node: no guess"
        );
        assert_eq!(
            select_primary_agent_node(&remote_agents.nodes, Some("nick")),
            None,
            "the standalone selector agrees"
        );

        let fleet = OrbitFleet::from_targets(vec![healthy_agent], Some("nick"));
        assert_eq!(
            fleet
                .select_primary_agent_node(Some("nick"))
                .map(|n| n.server_id.as_str()),
            Some("node-beast"),
            "OrbitFleet::select_primary_agent_node delegates consistently"
        );
    }

    #[tokio::test]
    async fn list_fleet_decodes_granted_host_nodes_and_instances() {
        let transport = MockGateway::new(|request| {
            let data = match request.path.as_str() {
                "/nodes" => serde_json::json!([
                    {
                        "name": "agent",
                        "host": "10.44.0.17",
                        "wireguard_ip": "10.44.0.17",
                        "online": false,
                        "roles": [],
                        "conn": {
                            "environment_id": "env-agent",
                            "label": "agent",
                            "url": "http://10.44.0.17:3773",
                            "is_primary_agent": true
                        }
                    },
                    {
                        "name": "nick",
                        "host": "10.44.0.6",
                        "wireguard_ip": "10.44.0.6",
                        "online": false,
                        "roles": [],
                        "conn": {
                            "environment_id": "env-nick",
                            "label": "nick",
                            "url": "http://10.44.0.6:3773",
                            "is_primary_agent": false
                        }
                    },
                    {
                        "name": "vpn",
                        "host": "10.44.0.1",
                        "wireguard_ip": "10.44.0.1",
                        "online": true,
                        "roles": [{"role": "vpn", "status": "active"}],
                        "conn": null
                    }
                ]),
                "/instances" => serde_json::json!([
                    {
                        "id": 42,
                        "project_id": 7,
                        "project": "orbit",
                        "node": "beast",
                        "name": "default",
                        "status": "active",
                        "power": "awake",
                        "conn": {
                            "environment_id": "env-inst-42",
                            "url": "http://10.44.0.7:3800"
                        }
                    }
                ]),
                "/projects" => serde_json::json!([{"id": 7, "name": "Orbit"}]),
                other => panic!("unexpected path: {other}"),
            };
            Ok(GatewayResponse {
                status: 200,
                body: serde_json::json!({"data": data}).to_string(),
            })
        });
        let fleet = OrbitFleetClient::new(transport)
            .list_fleet(None)
            .await
            .expect("fleet");
        assert_eq!(fleet.nodes.len(), 2);
        assert_eq!(fleet.instances.len(), 1);
        assert_eq!(
            fleet
                .select_primary_agent_node(None)
                .map(|n| n.server_id.as_str()),
            Some("env-agent")
        );
        assert!(
            fleet
                .find_by_server_id("env-nick")
                .is_some_and(|t| t.is_node())
        );
        assert!(
            fleet
                .find_by_server_id("env-inst-42")
                .is_some_and(|t| t.is_instance())
        );
    }
}
