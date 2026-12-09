//! The Orbit Gateway call, with Conn's allowlist.
//!
//! Port of `apps/desktop/src/ipc/methods/orbitGateway.ts`. Conn runs this in the Electron main
//! process because the Gateway refuses requests that carry a page `Origin`, and only the main
//! process trusts the Orbit root CA from the keychain. Here it is a plain `reqwest` client backed
//! by `rustls-platform-verifier`, and it never sends `Origin`.
//!
//! Every Conn call goes below `/api/v1/conn`. A `root` call goes below `/api/v1`, and only the
//! exact calls in [`resolve_root_url`] may go that way.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use rustls_platform_verifier::BuilderVerifierExt as _;
use url::Url;

/// The Gateway every call goes to.
pub const DEFAULT_ORBIT_GATEWAY_URL: &str = "https://gateway.orbit";
const CONN_PREFIX: &str = "/api/v1/conn";
const DEFAULT_TIMEOUT: Duration = Duration::from_millis(15_000);
const MAX_BODY_LEN: usize = 2_000_000;

/// The message for a path outside the allowlist.
pub const PATH_NOT_ALLOWED: &str = "That Gateway path is not allowed.";
/// The message for a query outside the allowlist.
pub const QUERY_NOT_ALLOWED: &str = "That Gateway query is not allowed.";
/// The message for a call that ran past its time limit.
pub const TIMED_OUT: &str = "The Orbit Gateway did not answer in time.";

/// The HTTP methods the Gateway client may use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GatewayMethod {
    Get,
    Post,
    Put,
    Patch,
    Delete,
}

impl GatewayMethod {
    fn as_reqwest(self) -> reqwest::Method {
        match self {
            Self::Get => reqwest::Method::GET,
            Self::Post => reqwest::Method::POST,
            Self::Put => reqwest::Method::PUT,
            Self::Patch => reqwest::Method::PATCH,
            Self::Delete => reqwest::Method::DELETE,
        }
    }
}

/// One Gateway call. Mirrors Conn's `OrbitGatewayRequest` IPC payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayRequest {
    pub method: GatewayMethod,
    /// A path below `/api/v1/conn` (or below `/api/v1` when `root`), such as `/me`.
    pub path: String,
    /// A JSON body, already serialized.
    pub body: Option<String>,
    /// Checked against the allowlist; a path without an entry takes no query.
    pub query: BTreeMap<String, String>,
    /// A longer limit for a call the Gateway answers slowly (1–120 s).
    pub timeout: Option<Duration>,
    /// Sent as `Idempotency-Key`.
    pub idempotency_key: Option<String>,
    /// The path is below `/api/v1`; only the calls in [`resolve_root_url`] go out this way.
    pub root: bool,
}

impl GatewayRequest {
    /// A `GET` below `/api/v1/conn`.
    pub fn get(path: impl Into<String>) -> Self {
        Self::with_method(GatewayMethod::Get, path)
    }

    /// A `POST` below `/api/v1/conn`.
    pub fn post(path: impl Into<String>) -> Self {
        Self::with_method(GatewayMethod::Post, path)
    }

    /// A `PUT` below `/api/v1/conn`.
    pub fn put(path: impl Into<String>) -> Self {
        Self::with_method(GatewayMethod::Put, path)
    }

    /// A `PATCH` below `/api/v1/conn`.
    pub fn patch(path: impl Into<String>) -> Self {
        Self::with_method(GatewayMethod::Patch, path)
    }

    /// Constructs a DELETE request. Omega currently exposes no allowed DELETE calls.
    pub fn delete(path: impl Into<String>) -> Self {
        Self::with_method(GatewayMethod::Delete, path)
    }

    fn with_method(method: GatewayMethod, path: impl Into<String>) -> Self {
        Self {
            method,
            path: path.into(),
            body: None,
            query: BTreeMap::new(),
            timeout: None,
            idempotency_key: None,
            root: false,
        }
    }

    /// Attaches a serialized JSON request body.
    #[must_use]
    pub fn with_body(mut self, body: impl Into<String>) -> Self {
        self.body = Some(body.into());
        self
    }

    /// The same request with one query parameter added.
    #[must_use]
    pub fn with_query(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.query.insert(key.into(), value.into());
        self
    }

    /// Sets a custom request timeout (must be between 1 and 120 seconds).
    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    /// Attaches an `Idempotency-Key` header.
    #[must_use]
    pub fn with_idempotency_key(mut self, key: impl Into<String>) -> Self {
        self.idempotency_key = Some(key.into());
        self
    }

    /// The same request, sent below `/api/v1` instead of `/api/v1/conn`.
    #[must_use]
    pub fn at_root(mut self) -> Self {
        self.root = true;
        self
    }
}

/// The Gateway's answer: any HTTP status, with the body as text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayResponse {
    pub status: u16,
    pub body: String,
}

/// Why a call did not reach the Gateway or got no answer.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GatewayError {
    #[error("That Gateway path is not allowed.")]
    PathNotAllowed,
    #[error("That Gateway query is not allowed.")]
    QueryNotAllowed,
    /// The request itself is malformed (bad idempotency key, body too large, bad timeout).
    #[error("{0}")]
    InvalidRequest(String),
    #[error("The Orbit Gateway did not answer in time.")]
    Timeout,
    /// Any other network failure, with the client's message.
    #[error("{0}")]
    Network(String),
}

/// A boxed, sendable future, so transports can be trait objects.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Anything that answers Gateway requests: the live Gateway or the offline fixtures.
pub trait GatewayTransport: Send + Sync {
    fn send(&self, request: GatewayRequest)
    -> BoxFuture<'_, Result<GatewayResponse, GatewayError>>;
}

impl<T: GatewayTransport + ?Sized> GatewayTransport for Arc<T> {
    fn send(
        &self,
        request: GatewayRequest,
    ) -> BoxFuture<'_, Result<GatewayResponse, GatewayError>> {
        (**self).send(request)
    }
}

/// Builds a `rustls::ClientConfig` backed by `rustls-platform-verifier` and `ring`.
///
/// Why `rustls-platform-verifier` instead of `rustls-tls-native-roots` (`rustls-native-certs`):
/// - `rustls-native-certs` 0.8 only queries Apple's keychain under `#[cfg(target_os = "macos")]`.
///   On `target_os = "ios"` it falls through to `#[cfg(all(unix, not(target_os = "macos")))]`,
///   which runs `openssl-probe` against `/etc/ssl/certs` and never reads the iOS device trust
///   store — so Orbit's root CA (installed via iOS Configuration Profile + Certificate Trust
///   Settings) would be rejected on iOS.
/// - `rustls-platform-verifier` compiles its Apple verifier under `#[cfg(target_vendor = "apple")]`
///   (macOS, iOS, iPadOS, visionOS, tvOS) and delegates chain verification directly to Apple's
///   `Security.framework` (`SecPolicy::create_ssl` + `SecTrust::create_with_certificates` +
///   `SecTrustEvaluateWithError`), trusting both system roots and user-trusted CAs on macOS and
///   iOS without dumping raw certificates.
/// - Passing `rustls::crypto::ring::default_provider()` explicitly avoids panicking if an iOS
///   or UniFFI host has not installed a process-wide default `CryptoProvider`.
///
/// iOS deployment notes (not compile-verified on this macOS-only host):
/// - The iOS `.xcframework` link step must link `-framework Security -framework CoreFoundation`.
/// - On iOS devices, installing the Orbit root CA profile also requires enabling full trust in
///   Settings → General → About → Certificate Trust Settings.
pub fn platform_tls_config() -> Result<rustls::ClientConfig, rustls::Error> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    Ok(rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_platform_verifier()?
        .with_no_client_auth())
}

pub(crate) fn http_tls_config() -> Result<rustls::ClientConfig, rustls::Error> {
    let mut config = platform_tls_config()?;
    // Workspace `reqwest` enables HTTP/1.1 (`default-features = false`); advertise ALPN `http/1.1`
    // explicitly because `use_preconfigured_tls` bypasses reqwest's automatic ALPN setup.
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(config)
}

/// The live Gateway over HTTPS, trusting the OS certificate verifier (macOS Keychain and iOS
/// device trust store via `rustls-platform-verifier`).
#[derive(Debug, Clone)]
pub struct OrbitGateway {
    http: reqwest::Client,
    base_url: Url,
}

impl OrbitGateway {
    /// Builds the client targeting [`DEFAULT_ORBIT_GATEWAY_URL`]. Redirects are off, so no answer
    /// can lead a call off the allowlist.
    ///
    /// # Errors
    /// Returns [`GatewayError::Network`] if the platform TLS verifier or HTTP client fails to
    /// initialize.
    pub fn new() -> Result<Self, GatewayError> {
        Self::with_base_url(DEFAULT_ORBIT_GATEWAY_URL)
    }

    /// Builds the client targeting a custom Orbit Gateway origin (`http://` or `https://`).
    ///
    /// # Errors
    /// Returns [`GatewayError::InvalidRequest`] if `base_url` is not a valid `http://` or
    /// `https://` URL with a host, or [`GatewayError::Network`] if the TLS/HTTP client fails to
    /// initialize.
    pub fn with_base_url(base_url: &str) -> Result<Self, GatewayError> {
        let parsed = parse_gateway_base_url(base_url)?;
        let tls = http_tls_config().map_err(|error| GatewayError::Network(error.to_string()))?;
        let http = reqwest::Client::builder()
            .use_preconfigured_tls(tls)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| GatewayError::Network(error.to_string()))?;
        Ok(Self {
            http,
            base_url: parsed,
        })
    }

    /// Normalized base origin this Gateway client targets.
    #[must_use]
    pub fn base_url(&self) -> &Url {
        &self.base_url
    }

    /// Sends one allowed call and returns any HTTP answer. Port of `send` in `orbitGateway.ts`.
    pub async fn send(&self, request: &GatewayRequest) -> Result<GatewayResponse, GatewayError> {
        let mut url = checked_url_with_base(&self.base_url, request)?;
        if !request.query.is_empty() {
            let mut pairs = url.query_pairs_mut();
            for (key, value) in &request.query {
                pairs.append_pair(key, value);
            }
        }
        let mut builder = self
            .http
            .request(request.method.as_reqwest(), url)
            .header(reqwest::header::ACCEPT, "application/json")
            .timeout(request.timeout.unwrap_or(DEFAULT_TIMEOUT));
        if let Some(body) = &request.body {
            builder = builder
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(body.clone());
        }
        if let Some(key) = &request.idempotency_key {
            builder = builder.header("Idempotency-Key", key);
        }
        let response = builder.send().await.map_err(network_error)?;
        let status = response.status().as_u16();
        let body = response.text().await.map_err(network_error)?;
        Ok(GatewayResponse { status, body })
    }
}

impl GatewayTransport for OrbitGateway {
    fn send(
        &self,
        request: GatewayRequest,
    ) -> BoxFuture<'_, Result<GatewayResponse, GatewayError>> {
        Box::pin(async move { OrbitGateway::send(self, &request).await })
    }
}

fn network_error(error: reqwest::Error) -> GatewayError {
    if error.is_timeout() {
        GatewayError::Timeout
    } else {
        GatewayError::Network(error.to_string())
    }
}

fn parse_gateway_base_url(raw: &str) -> Result<Url, GatewayError> {
    let mut parsed = Url::parse(raw.trim()).map_err(|err| {
        GatewayError::InvalidRequest(format!("invalid Orbit Gateway URL `{raw}`: {err}"))
    })?;
    if !matches!(parsed.scheme(), "http" | "https") || !parsed.has_host() {
        return Err(GatewayError::InvalidRequest(format!(
            "expected http:// or https:// Orbit Gateway URL with host, got `{raw}`"
        )));
    }
    parsed.set_path("");
    parsed.set_query(None);
    parsed.set_fragment(None);
    Ok(parsed)
}

/// Validates the whole request against [`DEFAULT_ORBIT_GATEWAY_URL`] and returns its URL.
pub fn checked_url(request: &GatewayRequest) -> Result<Url, GatewayError> {
    let base = gateway_base().ok_or(GatewayError::PathNotAllowed)?;
    checked_url_with_base(&base, request)
}

/// Validates the whole request (the IPC schema's rules, then the allowlist) against `base` and
/// returns its URL.
pub fn checked_url_with_base(base: &Url, request: &GatewayRequest) -> Result<Url, GatewayError> {
    if !is_request_path(&request.path) || !is_allowed_conn_method(request) {
        return Err(GatewayError::PathNotAllowed);
    }
    if let Some(body) = &request.body
        && body.len() > MAX_BODY_LEN
    {
        return Err(GatewayError::InvalidRequest(
            "The Gateway request body is too large.".to_owned(),
        ));
    }
    if let Some(timeout) = request.timeout
        && !(Duration::from_millis(1_000)..=Duration::from_millis(120_000)).contains(&timeout)
    {
        return Err(GatewayError::InvalidRequest(
            "The Gateway request timeout must be 1 to 120 seconds.".to_owned(),
        ));
    }
    if let Some(key) = &request.idempotency_key
        && !is_idempotency_key(key)
    {
        return Err(GatewayError::InvalidRequest(
            "The Gateway idempotency key is not valid.".to_owned(),
        ));
    }
    if !is_allowed_conn_query(request) {
        return Err(GatewayError::QueryNotAllowed);
    }
    let url = if request.root {
        resolve_root_url_with_base(base, request)
    } else {
        resolve_conn_url_with_base(base, &request.path)
    };
    url.ok_or(GatewayError::PathNotAllowed)
}

/// Checks the method and path against the appropriate Omega API namespace.
#[must_use]
pub fn is_allowed_conn_method(request: &GatewayRequest) -> bool {
    if request.root {
        return is_root_call(request.method, &request.path);
    }
    use GatewayMethod::*;
    matches!(
        (request.method, segments(&request.path).as_deref()),
        (Get, Some(["me" | "profiles"]))
            | (Put, Some(["me", "profile"]))
            | (Post, Some(["profiles"]))
    ) || match (request.method, segments(&request.path).as_deref()) {
        (Get | Patch, Some(["profiles", id, "settings"])) => is_orbit_id(id),
        (Get, Some(["environments", id, "session"])) => is_key(id),
        _ => false,
    }
}

/// `^\/[A-Za-z0-9/_.%-]{0,512}$`
fn is_request_path(path: &str) -> bool {
    let Some(rest) = path.strip_prefix('/') else {
        return false;
    };
    rest.len() <= 512
        && rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'.' | b'%' | b'-'))
}

/// `^[A-Za-z0-9:._-]{1,128}$`
fn is_idempotency_key(key: &str) -> bool {
    (1..=128).contains(&key.len())
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'.' | b'_' | b'-'))
}

/// `decodeURIComponent`: `None` for a malformed escape or bytes that are not UTF-8.
fn decode_uri_component(segment: &str) -> Option<String> {
    let bytes = segment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = bytes.get(index + 1..index + 3)?;
            let text = std::str::from_utf8(hex).ok()?;
            out.push(u8::from_str_radix(text, 16).ok()?);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// True when a path segment is `.` or `..` (also percent-encoded), or holds an encoded slash.
pub fn has_unsafe_segment(path: &str) -> bool {
    path.split('/')
        .any(|segment| match decode_uri_component(segment) {
            None => true,
            Some(decoded) => {
                decoded == "." || decoded == ".." || decoded.contains('/') || decoded.contains('\\')
            }
        })
}

fn gateway_base() -> Option<Url> {
    Url::parse(DEFAULT_ORBIT_GATEWAY_URL).ok()
}

/// The Gateway URL for a Conn path, or `None` when the path would leave `/api/v1/conn`.
pub fn resolve_conn_url(path: &str) -> Option<Url> {
    resolve_conn_url_with_base(&gateway_base()?, path)
}

/// The Gateway URL for a Conn path under `base`, or `None` when the path would leave `/api/v1/conn`.
pub fn resolve_conn_url_with_base(base: &Url, path: &str) -> Option<Url> {
    if !is_request_path(path)
        || has_unsafe_segment(path)
        || ![
            GatewayMethod::Get,
            GatewayMethod::Post,
            GatewayMethod::Put,
            GatewayMethod::Patch,
        ]
        .into_iter()
        .any(|method| is_allowed_conn_method(&GatewayRequest::with_method(method, path)))
    {
        return None;
    }
    let origin = base.origin().ascii_serialization();
    let url = Url::parse(&format!("{origin}{CONN_PREFIX}{path}")).ok()?;
    let inside = url.path() == CONN_PREFIX || url.path().starts_with(&format!("{CONN_PREFIX}/"));
    (inside && url.origin() == base.origin()).then_some(url)
}

/// Positive numeric Orbit resource ID.
pub(crate) fn is_orbit_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    !bytes.is_empty()
        && bytes[0] != b'0'
        && bytes.iter().all(u8::is_ascii_digit)
        && value.parse::<i64>().is_ok()
}

/// Splits `path` into segments after the leading slash.
fn segments(path: &str) -> Option<Vec<&str>> {
    path.strip_prefix('/').map(|rest| rest.split('/').collect())
}

/// The Tasks board's insights: one of the board's periods, and optionally one Project.
fn is_task_insights_query(query: &BTreeMap<String, String>) -> bool {
    query.iter().all(|(key, value)| match key.as_str() {
        "period" => super::tasks::InsightsPeriod::ALL
            .iter()
            .any(|period| period.as_str() == value),
        "project_id" => is_orbit_id(value),
        _ => false,
    })
}

fn is_key(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn is_operation_id(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(index, b)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}

/// The exact calls below `/api/v1`.
fn is_root_call(method: GatewayMethod, path: &str) -> bool {
    use GatewayMethod::*;
    match (method, segments(path).as_deref()) {
        (
            Get,
            Some(["projects" | "nodes" | "instances" | "tasks" | "task-insights" | "realtime"]),
        )
        | (Post, Some(["instances"]))
        | (Post, Some(["realtime", "auth"])) => true,
        (Get, Some(["tasks", id])) | (Post, Some(["instances", id, "wake"])) => is_orbit_id(id),
        (Get, Some(["operations", id])) => is_operation_id(id),
        _ => false,
    }
}

/// The Gateway URL of an allowed call below `/api/v1`.
pub fn resolve_root_url(request: &GatewayRequest) -> Option<Url> {
    resolve_root_url_with_base(&gateway_base()?, request)
}

/// The Gateway URL of an allowed call below `/api/v1` under `base`.
pub fn resolve_root_url_with_base(base: &Url, request: &GatewayRequest) -> Option<Url> {
    if !is_root_call(request.method, &request.path) || !is_allowed_conn_query(request) {
        return None;
    }
    let origin = base.origin().ascii_serialization();
    Url::parse(&format!("{origin}/api/v1{}", request.path)).ok()
}

/// Checks the query for this Omega endpoint.
pub fn is_allowed_conn_query(request: &GatewayRequest) -> bool {
    if request.query.is_empty() {
        return true;
    }
    if !request.root || request.method != GatewayMethod::Get {
        return false;
    }
    if request.path == "/task-insights" {
        return is_task_insights_query(&request.query);
    }
    request
        .query
        .iter()
        .all(|(key, value)| match (request.path.as_str(), key.as_str()) {
            ("/tasks", "project_id") => is_orbit_id(value),
            ("/tasks", "needs_attention") => matches!(value.as_str(), "true" | "false"),
            ("/tasks", "status") => matches!(
                value.as_str(),
                "backlog"
                    | "todo"
                    | "running"
                    | "reviewing"
                    | "waiting_for_review"
                    | "completed"
                    | "failed"
                    | "cancelled"
            ),
            ("/tasks" | "/nodes" | "/instances" | "/projects", "limit") => {
                value.parse::<u16>().is_ok_and(|n| (1..=200).contains(&n))
            }
            ("/tasks" | "/nodes" | "/instances" | "/projects", "cursor") => {
                (1..=1024).contains(&value.len()) && !value.chars().any(char::is_control)
            }
            ("/instances" | "/projects", "node") | ("/instances", "project") => is_key(value),
            _ => false,
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permits_only_the_omega_methods_and_namespaces() {
        let operation = "/operations/9e0ca5d8-da15-4f2c-a30a-5e11629c94ec";
        for request in [
            GatewayRequest::get("/tasks")
                .at_root()
                .with_query("project_id", "7")
                .with_query("cursor", "4-_opaque"),
            GatewayRequest::get("/tasks/42").at_root(),
            GatewayRequest::get("/task-insights")
                .at_root()
                .with_query("period", "24h"),
            GatewayRequest::get("/nodes")
                .at_root()
                .with_query("limit", "200"),
            GatewayRequest::get("/instances")
                .at_root()
                .with_query("project", "conn"),
            GatewayRequest::post("/instances").at_root(),
            GatewayRequest::post("/instances/42/wake").at_root(),
            GatewayRequest::get("/projects").at_root(),
            GatewayRequest::get(operation).at_root(),
            GatewayRequest::get("/realtime").at_root(),
            GatewayRequest::post("/realtime/auth").at_root(),
            GatewayRequest::get("/me"),
            GatewayRequest::put("/me/profile"),
            GatewayRequest::get("/profiles"),
            GatewayRequest::post("/profiles"),
            GatewayRequest::get("/profiles/1/settings"),
            GatewayRequest::patch("/profiles/1/settings"),
            GatewayRequest::get("/environments/d0b0-1/session"),
        ] {
            let url = checked_url(&request).expect("allowed");
            let namespace = if request.root {
                "/api/v1"
            } else {
                "/api/v1/conn"
            };
            assert_eq!(url.path(), format!("{namespace}{}", request.path));
        }
        for request in [
            GatewayRequest::get("/tasks"),
            GatewayRequest::post("/tasks").at_root(),
            GatewayRequest::get("/environments"),
            GatewayRequest::get("/projects/42/branches"),
            GatewayRequest::post("/environments/example/pairings"),
            GatewayRequest::get("/environments/%2f/session"),
            GatewayRequest::get("/environments/%2e%2e/session"),
            GatewayRequest::get("/environments/../session"),
            GatewayRequest::get("/environments//session"),
            GatewayRequest::get("/environments/example/session?x=1"),
            GatewayRequest::get("/%2e%2e/tasks").at_root(),
            GatewayRequest::get("//other-host/nodes").at_root(),
            GatewayRequest::get("/operations/42").at_root(),
            GatewayRequest::put("/profiles/1/settings"),
        ] {
            assert_eq!(
                checked_url(&request),
                Err(GatewayError::PathNotAllowed),
                "{request:?}"
            );
        }
        for request in [
            GatewayRequest::get("/tasks")
                .at_root()
                .with_query("instance", "1"),
            GatewayRequest::get("/tasks")
                .at_root()
                .with_query("limit", "201"),
            GatewayRequest::get("/task-insights")
                .at_root()
                .with_query("period", "all"),
            GatewayRequest::get("/profiles").with_query("token", "value"),
        ] {
            assert_eq!(
                checked_url(&request),
                Err(GatewayError::QueryNotAllowed),
                "{request:?}"
            );
        }
    }

    #[test]
    fn initializes_platform_tls_and_keeps_a_custom_gateway_origin() {
        assert!(platform_tls_config().is_ok());
        let client = OrbitGateway::with_base_url("http://127.0.0.1:8080/path").unwrap();
        let url = checked_url_with_base(client.base_url(), &GatewayRequest::get("/me")).unwrap();
        assert_eq!(url.as_str(), "http://127.0.0.1:8080/api/v1/conn/me");
    }
}
