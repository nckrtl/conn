//! Orbit Project thread starts through core Projects, Instances, and Operations.

use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::fleet::{OrbitFleetClient, OrbitPairingTicket};
use super::gateway::{GatewayError, GatewayRequest, GatewayTransport, OrbitGateway};
use super::profile::{ProfileError, ProfileResult};
use super::projects::list_rows;

/// Workspace root Orbit creates for a cloned Project Instance (`orbitThreadStartRuntime.ts`).
pub const ORBIT_CLONE_WORKSPACE: &str = "/srv/workspace";

const ADMISSION_TIMEOUT: Duration = Duration::from_secs(60);
const CREATE_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const NAME_SLUG_LENGTH: usize = 40;
const NAME_SLUG_WORDS: usize = 6;

/// Status of one start-readiness check on an [`OrbitConnProject`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrbitConnProjectCheckStatus {
    Pass,
    Fail,
    NotChecked,
}

/// One start-readiness check reported on `GET /api/v1/conn/projects?include_unavailable=1`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrbitConnProjectCheck {
    pub key: String,
    pub label: Option<String>,
    pub status: OrbitConnProjectCheckStatus,
    pub code: Option<String>,
    pub message: Option<String>,
}

/// One row of `GET /api/v1/conn/projects` (mirrors `OrbitGatewayProjectListing`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrbitConnProject {
    pub id: i64,
    pub slug: String,
    pub name: String,
    pub node_id: Option<i64>,
    pub node_name: Option<String>,
    pub instance_domain_suffix: Option<String>,
    pub cloneable: bool,
    pub cloneable_reason: Option<String>,
    pub checks: Vec<OrbitConnProjectCheck>,
}

impl OrbitConnProject {
    /// True when a thread can start in this project (`startableOrbitProject`).
    #[must_use]
    pub fn is_startable(&self) -> bool {
        self.cloneable && self.node_name.is_some()
    }
}

/// Why an Instance name is unavailable (`GET /conn/projects/{id}/instances/check`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrbitInstanceNameReason {
    Taken,
    Invalid,
    Default,
    DomainInvalid,
}

/// Result of `GET /api/v1/conn/projects/{project}/instances/check?name=...`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrbitInstanceNameCheck {
    pub name: String,
    pub available: bool,
    pub reason: Option<OrbitInstanceNameReason>,
    pub domain: Option<String>,
}

/// Open pull request associated with a branch on `GET /conn/projects/{id}/branches`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrbitBranchPullRequest {
    pub number: i64,
    pub title: Option<String>,
    pub url: Option<String>,
}

/// Existing Orbit Instance currently working on a branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrbitBranchInstance {
    pub id: i64,
    pub name: String,
}

/// One branch returned by `GET /api/v1/conn/projects/{id}/branches`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrbitBranch {
    pub name: String,
    pub is_default: bool,
    pub pull_request: Option<OrbitBranchPullRequest>,
    pub instance: Option<OrbitBranchInstance>,
}

/// Response of `GET /api/v1/conn/projects/{id}/branches`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrbitBranches {
    pub branches: Vec<OrbitBranch>,
    pub pull_requests_unavailable: bool,
}

/// Branch choice when creating or finalizing an Orbit Project Instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum OrbitBranchSelection {
    /// Cut a new branch named after the Instance from `from`.
    New { from: String },
    /// Check out and push to existing branch `name`.
    Existing { name: String },
}

/// Lifecycle state of a pre-warmed clone reservation (`/conn/reservations/{id}`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrbitReservationState {
    Preparing,
    Ready,
    Finalizing,
    Finalized,
    Failed,
    Expired,
    Released,
}

/// Pre-warmed clone reservation (`POST /conn/projects/{id}/reservations`, `GET /conn/reservations/{id}`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrbitReservation {
    pub id: String,
    pub project_id: i64,
    pub instance_id: Option<i64>,
    pub state: OrbitReservationState,
    pub expires_at: Option<String>,
    pub create_operation_id: Option<i64>,
    pub environment_id: Option<String>,
    pub finalize_operation_id: Option<i64>,
    pub error_code: Option<String>,
    /// One-time pairing ticket delivered once by a `ready` reservation `GET`.
    pub pairing: Option<OrbitPairingTicket>,
}

/// Lifecycle status of a Gateway Operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrbitOperationStatus {
    Queued,
    Running,
    Waiting,
    Succeeded,
    Failed,
    Cancelled,
    Interrupted,
}

impl OrbitOperationStatus {
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Succeeded | Self::Failed | Self::Cancelled | Self::Interrupted
        )
    }
}

/// Subset of an Orbit Gateway Operation followed during instance creation/finalization.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrbitOperation {
    pub id: String,
    pub kind: String,
    pub status: OrbitOperationStatus,
    pub target_id: Option<i64>,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
    pub poll_after_seconds: Option<u64>,
    pub result_environment_id: Option<String>,
    pub result_branch: Option<String>,
    pub result_base_branch: Option<String>,
    pub completion_operation_id: Option<i64>,
}

/// Ready clone Instance ready for Conn pairing and `orchestration.launchThread`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedOrbitInstance {
    pub environment_id: String,
    pub server_url: String,
    pub instance_id: Option<i64>,
    pub instance_name: String,
    /// One-time pairing delivered by a pre-warmed reservation, if available.
    pub pairing: Option<OrbitPairingTicket>,
}

/// Derives a valid Orbit Instance name from the thread's first message plus a random suffix
/// (port of `orbitThreadInstanceName` in `packages/client-runtime/src/orbitGateway/threadStart.ts`).
#[must_use]
pub fn orbit_thread_instance_name(message: &str, suffix: &str, slug_length: usize) -> String {
    let clean_suffix: String = suffix
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '-')
        .collect();
    let suffix_part = if clean_suffix.is_empty() {
        "clone"
    } else {
        clean_suffix.as_str()
    };

    if slug_length == 0 {
        return format!("thread-{suffix_part}");
    }

    let cleaned: String = message
        .chars()
        .map(|c| {
            let lower = c.to_ascii_lowercase();
            if lower.is_ascii_lowercase() || lower.is_ascii_digit() {
                lower
            } else {
                ' '
            }
        })
        .collect();

    let joined = cleaned
        .split_whitespace()
        .take(NAME_SLUG_WORDS)
        .collect::<Vec<_>>()
        .join("-");

    let truncated: String = joined.chars().take(slug_length).collect();
    let slug = truncated.trim_end_matches('-');
    if slug.is_empty() {
        format!("thread-{suffix_part}")
    } else {
        format!("{slug}-{suffix_part}")
    }
}

#[derive(Clone)]
pub struct OrbitThreadStartClient {
    transport: Arc<dyn GatewayTransport>,
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<OrbitThreadStartClient>();
};

impl std::fmt::Debug for OrbitThreadStartClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OrbitThreadStartClient")
            .finish_non_exhaustive()
    }
}

impl OrbitThreadStartClient {
    /// Builds a client backed by the live [`OrbitGateway`].
    ///
    /// # Errors
    /// Returns [`GatewayError`] if the underlying HTTP client fails to initialize.
    pub fn live() -> Result<Self, GatewayError> {
        Ok(Self::new(Arc::new(OrbitGateway::new()?)))
    }

    /// Builds a client backed by an arbitrary [`GatewayTransport`] (live or mock).
    #[must_use]
    pub fn new(transport: Arc<dyn GatewayTransport>) -> Self {
        Self { transport }
    }

    /// Lists Projects with an active development default Instance.
    pub async fn conn_projects(&self) -> ProfileResult<Vec<OrbitConnProject>> {
        Ok(self
            .conn_projects_including_unavailable()
            .await?
            .into_iter()
            .filter(OrbitConnProject::is_startable)
            .collect())
    }

    /// Lists Projects and derives clone placement from their default Instances.
    pub async fn conn_projects_including_unavailable(
        &self,
    ) -> ProfileResult<Vec<OrbitConnProject>> {
        let (projects, instances) = tokio::try_join!(
            list_rows(&*self.transport, GatewayRequest::get("/projects").at_root()),
            self.instances(None),
        )?;
        projects
            .iter()
            .map(|row| {
                let default = default_instance(&instances, row["id"].as_i64());
                decode_conn_project(row, default)
            })
            .collect()
    }

    async fn instances(&self, project: Option<&str>) -> ProfileResult<Vec<Value>> {
        let mut request = GatewayRequest::get("/instances").at_root();
        if let Some(project) = project {
            request = request.with_query("project", project);
        }
        list_rows(&*self.transport, request).await
    }

    async fn project(&self, id: i64) -> ProfileResult<Value> {
        list_rows(&*self.transport, GatewayRequest::get("/projects").at_root())
            .await?
            .into_iter()
            .find(|row| row["id"].as_i64() == Some(id))
            .ok_or_else(|| ProfileError::Gateway {
                code: "not_found".to_owned(),
                message: format!("Orbit Project {id} was not found."),
                status: 404,
            })
    }

    /// Checks the local name rules and the Project's existing Instances.
    pub async fn check_instance_name(
        &self,
        project_id: i64,
        name: &str,
    ) -> ProfileResult<OrbitInstanceNameCheck> {
        let project = self.project(project_id).await?;
        let slug = project["slug"]
            .as_str()
            .ok_or_else(|| invalid("/projects"))?;
        let reason = if name.is_empty()
            || name.len() > 63
            || name.starts_with('-')
            || name.ends_with('-')
            || !name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            Some(OrbitInstanceNameReason::Invalid)
        } else if name == "default" || project["default_branch"].as_str() == Some(name) {
            Some(OrbitInstanceNameReason::Default)
        } else if self
            .instances(Some(slug))
            .await?
            .iter()
            .any(|row| row["name"] == name)
        {
            Some(OrbitInstanceNameReason::Taken)
        } else {
            None
        };
        Ok(OrbitInstanceNameCheck {
            name: name.to_owned(),
            available: reason.is_none(),
            reason,
            domain: None,
        })
    }

    /// Derives a name for core Instance creation, which accepts up to 63 characters.
    pub async fn fit_instance_name(
        &self,
        _project_id: i64,
        message: &str,
        suffix: &str,
    ) -> ProfileResult<String> {
        Ok(orbit_thread_instance_name(
            message,
            suffix,
            NAME_SLUG_LENGTH,
        ))
    }

    /// Lists the default branch and branches known from the Project's Instances.
    pub async fn branches(
        &self,
        project_id: i64,
        query: Option<&str>,
    ) -> ProfileResult<OrbitBranches> {
        let project = self.project(project_id).await?;
        let slug = project["slug"]
            .as_str()
            .ok_or_else(|| invalid("/projects"))?;
        let instances = self.instances(Some(slug)).await?;
        let default = optional_text(project.get("default_branch")).or_else(|| {
            default_instance(&instances, Some(project_id))
                .and_then(|row| optional_text(row.get("branch")))
        });
        let mut branches = std::collections::BTreeMap::new();
        if let Some(name) = &default {
            branches.insert(
                name.clone(),
                OrbitBranch {
                    name: name.clone(),
                    is_default: true,
                    pull_request: None,
                    instance: None,
                },
            );
        }
        for row in &instances {
            if row["kind"] == "production" {
                continue;
            }
            if let (Some(branch), Some(id), Some(name)) = (
                optional_text(row.get("branch")),
                row["id"].as_i64(),
                optional_text(row.get("name")),
            ) {
                let entry = branches
                    .entry(branch.clone())
                    .or_insert_with(|| OrbitBranch {
                        is_default: default.as_ref() == Some(&branch),
                        name: branch,
                        pull_request: None,
                        instance: None,
                    });
                if entry.instance.is_none() || name == "default" {
                    entry.instance = Some(OrbitBranchInstance { id, name });
                }
            }
        }
        let query = query.unwrap_or_default().trim().to_lowercase();
        let mut branches: Vec<_> = branches
            .into_values()
            .filter(|row| row.name.to_lowercase().contains(&query))
            .collect();
        branches.sort_by_key(|row| !row.is_default);
        Ok(OrbitBranches {
            branches,
            pull_requests_unavailable: true,
        })
    }

    /// Retained for callers with pre-cutover reservation state.
    pub async fn reserve(
        &self,
        _project_id: i64,
        _idempotency_key: Option<&str>,
    ) -> ProfileResult<OrbitReservation> {
        Err(ProfileError::Unsupported)
    }

    /// Retained for callers with pre-cutover reservation state.
    pub async fn reservation(&self, _reservation_id: &str) -> ProfileResult<OrbitReservation> {
        Err(ProfileError::Unsupported)
    }

    /// Drops a pre-cutover reservation reference.
    pub async fn release_reservation(&self, _reservation_id: &str) -> ProfileResult<Option<i64>> {
        Ok(None)
    }

    /// Retained for callers with pre-cutover reservation state.
    pub async fn finalize_reservation(
        &self,
        _reservation_id: &str,
        _name: &str,
        _idempotency_key: &str,
        _branch: Option<&OrbitBranchSelection>,
    ) -> ProfileResult<OrbitOperation> {
        Err(ProfileError::Unsupported)
    }

    /// Creates a development Instance on the Project's default Instance node.
    pub async fn create_thread_instance(
        &self,
        project_id: i64,
        name: &str,
        idempotency_key: &str,
        branch: Option<&OrbitBranchSelection>,
    ) -> ProfileResult<OrbitOperation> {
        let project = self.project(project_id).await?;
        let slug = project["slug"]
            .as_str()
            .ok_or_else(|| invalid("/projects"))?;
        let instances = self.instances(Some(slug)).await?;
        let default = default_instance(&instances, Some(project_id)).ok_or_else(|| {
            ProfileError::Gateway {
                code: "instance.default_missing".to_owned(),
                message: "Orbit lists no active development default Instance for this Project."
                    .to_owned(),
                status: 409,
            }
        })?;
        let node = default["node"]
            .as_str()
            .ok_or_else(|| invalid("/instances"))?;
        let mut body = json!({"project": slug, "node": node, "name": name});
        match branch {
            Some(OrbitBranchSelection::Existing { name }) => body["branch"] = json!(name),
            Some(OrbitBranchSelection::New { from })
                if default["branch"]
                    .as_str()
                    .or_else(|| project["default_branch"].as_str())
                    != Some(from.as_str()) =>
            {
                return Err(ProfileError::Gateway {
                    code: "instance.branch_base_unsupported".to_owned(),
                    message: "Orbit can create a new branch from the default Instance's seed. Choose its branch as the base or select an existing branch.".to_owned(),
                    status: 422,
                });
            }
            _ => {}
        }
        let path = "/instances";
        let data = call_data(
            &*self.transport,
            GatewayRequest::post(path)
                .at_root()
                .with_body(body.to_string())
                .with_timeout(ADMISSION_TIMEOUT)
                .with_idempotency_key(idempotency_key),
        )
        .await?;
        decode_operation(&data, path)
    }

    /// Reads an Omega Operation by UUID.
    pub async fn operation(&self, operation_id: &str) -> ProfileResult<OrbitOperation> {
        read_operation(&*self.transport, operation_id).await
    }

    /// Creates an Instance and finds its Conn Server after Orbit reports success.
    #[expect(
        clippy::too_many_arguments,
        reason = "keeps the existing thread-start call contract"
    )]
    pub async fn prepare_new_instance(
        &self,
        fleet: &OrbitFleetClient,
        project_id: i64,
        instance_name: Option<&str>,
        message: &str,
        _reservation_id: Option<&str>,
        _cached_reservation_pairing: Option<OrbitPairingTicket>,
        branch: Option<&OrbitBranchSelection>,
        suffix: &str,
        idempotency_prefix: &str,
    ) -> ProfileResult<PreparedOrbitInstance> {
        let resolved_name = instance_name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map_or_else(
                || orbit_thread_instance_name(message, suffix, NAME_SLUG_LENGTH),
                str::to_owned,
            );
        let started = self
            .create_thread_instance(
                project_id,
                &resolved_name,
                &format!("{idempotency_prefix}:create"),
                branch,
            )
            .await?;
        let op = poll_operation(&*self.transport, started, CREATE_TIMEOUT).await?;
        let fleet = fleet.list_fleet(None).await?;
        let target = fleet
            .instances
            .iter()
            .find(|t| {
                op.result_environment_id.as_deref() == Some(&t.server_id)
                    || t.instance_id() == op.target_id
            })
            .ok_or_else(|| ProfileError::Gateway {
                code: "conn.environment_missing".to_owned(),
                message: "Orbit created the Instance but lists no Conn Server for it.".to_owned(),
                status: 404,
            })?;
        Ok(PreparedOrbitInstance {
            environment_id: target.server_id.clone(),
            server_url: target.url.clone(),
            instance_id: target.instance_id(),
            instance_name: resolved_name,
            pairing: None,
        })
    }
}

fn default_instance(rows: &[Value], project: Option<i64>) -> Option<&Value> {
    let project = project?;
    rows.iter().find(|row| {
        row["project_id"].as_i64() == Some(project)
            && row["name"] == "default"
            && row["kind"] == "development"
            && row["status"] == "active"
    })
}

pub(crate) async fn poll_operation(
    transport: &dyn GatewayTransport,
    mut op: OrbitOperation,
    limit: Duration,
) -> ProfileResult<OrbitOperation> {
    tokio::time::timeout(limit, async {
        loop {
            match op.status {
                OrbitOperationStatus::Succeeded => return Ok(op),
                status if status.is_terminal() => {
                    return Err(ProfileError::Gateway {
                        code: op
                            .error_code
                            .unwrap_or_else(|| format!("operation.{status:?}").to_lowercase()),
                        message: op
                            .error_message
                            .unwrap_or_else(|| format!("Orbit {} did not succeed.", op.kind)),
                        status: 500,
                    });
                }
                _ => {}
            }
            tokio::time::sleep(Duration::from_secs(
                op.poll_after_seconds.unwrap_or(2).clamp(1, 15),
            ))
            .await;
            op = read_operation(transport, &op.id).await?;
        }
    })
    .await
    .map_err(|_| ProfileError::Gateway {
        code: "operation.timeout".to_owned(),
        message: "Timed out waiting for the Orbit operation.".to_owned(),
        status: 504,
    })?
}

async fn read_operation(
    transport: &dyn GatewayTransport,
    id: &str,
) -> ProfileResult<OrbitOperation> {
    let path = format!("/operations/{id}");
    let data = call_data(transport, GatewayRequest::get(&path).at_root()).await?;
    decode_operation(&data, &path)
}

pub(crate) async fn call_data(
    transport: &dyn GatewayTransport,
    request: GatewayRequest,
) -> ProfileResult<Value> {
    let path = request.path.clone();
    let response = transport
        .send(request)
        .await
        .map_err(|err| ProfileError::Unreachable(err.to_string()))?;
    parse_response_envelope(&path, response)?
        .get("data")
        .cloned()
        .ok_or_else(|| invalid(&path))
}

pub(crate) fn parse_response_envelope(
    path: &str,
    response: super::gateway::GatewayResponse,
) -> ProfileResult<Value> {
    let parsed: Option<Value> = serde_json::from_str(&response.body).ok();
    if !(200..300).contains(&response.status) {
        let err_obj = parsed
            .as_ref()
            .and_then(Value::as_object)
            .and_then(|o| o.get("error"))
            .and_then(Value::as_object);
        let code = err_obj
            .and_then(|e| e.get("code"))
            .and_then(Value::as_str)
            .unwrap_or("gateway.request_failed")
            .to_owned();
        let message = err_obj
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
            .map_or_else(
                || format!("The Orbit Gateway answered {}.", response.status),
                ToOwned::to_owned,
            );
        return Err(ProfileError::Gateway {
            code,
            message,
            status: response.status,
        });
    }
    let json = parsed.ok_or_else(|| invalid(path))?;
    if !json.is_object() || json.get("data").is_none() {
        return Err(invalid(path));
    }
    Ok(json)
}

fn invalid(path: &str) -> ProfileError {
    ProfileError::InvalidResponse {
        path: path.to_owned(),
    }
}

fn optional_text(value: Option<&Value>) -> Option<String> {
    let trimmed = value?.as_str()?.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn decode_conn_project(value: &Value, default: Option<&Value>) -> ProfileResult<OrbitConnProject> {
    let invalid = || invalid("/projects");
    let id = value["id"].as_i64().ok_or_else(invalid)?;
    let slug = optional_text(value.get("slug")).ok_or_else(invalid)?;
    let name = optional_text(value.get("name")).ok_or_else(invalid)?;
    let node_name = default.and_then(|row| optional_text(row.get("node")));
    let cloneable = node_name.is_some() && value["type"] != "generic";
    Ok(OrbitConnProject {
        id,
        slug,
        name,
        node_id: None,
        node_name,
        instance_domain_suffix: None,
        cloneable,
        cloneable_reason: (!cloneable)
            .then(|| "No active development default Instance.".to_owned()),
        checks: Vec::new(),
    })
}

pub(crate) fn decode_operation(value: &Value, path: &str) -> ProfileResult<OrbitOperation> {
    let obj = value.as_object().ok_or_else(|| invalid(path))?;
    let id = obj
        .get("id")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid(path))?
        .to_owned();
    let kind = obj
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let status = match obj.get("status").and_then(Value::as_str) {
        Some("queued") => OrbitOperationStatus::Queued,
        Some("running") => OrbitOperationStatus::Running,
        Some("waiting") => OrbitOperationStatus::Waiting,
        Some("succeeded") => OrbitOperationStatus::Succeeded,
        Some("failed") => OrbitOperationStatus::Failed,
        Some("cancelled") => OrbitOperationStatus::Cancelled,
        Some("interrupted") => OrbitOperationStatus::Interrupted,
        _ => return Err(invalid(path)),
    };
    let target_id = obj
        .get("result")
        .and_then(|v| v.get("instance_id"))
        .and_then(Value::as_i64)
        .or_else(|| {
            obj.get("input")
                .and_then(|v| v.get("instance_id"))
                .and_then(Value::as_i64)
        });
    let error_code = optional_text(obj.get("error_code")).or_else(|| {
        obj.get("error")
            .and_then(Value::as_object)
            .and_then(|e| optional_text(e.get("code")))
    });
    let error_message = obj.get("error").and_then(|e| {
        optional_text(e.get("detail"))
            .or_else(|| optional_text(e.get("message")))
            .or_else(|| optional_text(Some(e)))
    });
    let result = obj.get("result").and_then(Value::as_object);
    let result_environment_id = result
        .and_then(|r| r.get("conn").or_else(|| r.get("t3")))
        .and_then(Value::as_object)
        .and_then(|t3| optional_text(t3.get("environment_id")));
    let result_branch = result.and_then(|r| optional_text(r.get("branch")));
    let result_base_branch = result.and_then(|r| optional_text(r.get("base_branch")));
    let completion_operation_id = result
        .and_then(|r| r.get("completion_operation_id"))
        .and_then(Value::as_i64);

    Ok(OrbitOperation {
        id,
        kind,
        status,
        target_id,
        error_code,
        error_message,
        poll_after_seconds: obj.get("poll_after_seconds").and_then(Value::as_u64),
        result_environment_id,
        result_branch,
        result_base_branch,
        completion_operation_id,
    })
}
