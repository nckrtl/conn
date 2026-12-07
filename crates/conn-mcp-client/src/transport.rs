//! The three MCP transports: stdio, Streamable HTTP, and legacy HTTP+SSE. Each one writes
//! messages out and feeds every message it reads into one inbound channel.

use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use reqwest::{Client, StatusCode};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use url::Url;

use super::events::Emitter;
use super::sse::SseParser;
use super::types::{McpEventKind, McpHeader};

/// How much stderr is kept to explain a failed connect.
const STDERR_TAIL_CHARS: usize = 2_000;
/// How long a stdio server gets to exit after its stdin closes, and again after SIGTERM.
const EXIT_GRACE: Duration = Duration::from_secs(2);
/// How long a failed connect waits for the last stderr of a server that exited.
const STDERR_SETTLE: Duration = Duration::from_millis(250);

const SESSION_HEADER: &str = "mcp-session-id";
const PROTOCOL_HEADER: &str = "mcp-protocol-version";

/// What a transport hands the dispatcher.
#[derive(Debug)]
pub(crate) enum Inbound {
    Message(Value),
    Closed,
}

pub(crate) type InboundTx = mpsc::UnboundedSender<Inbound>;

/// Sends a message, or each message of a batch, to the dispatcher.
fn deliver(inbound: &InboundTx, value: Value) {
    match value {
        Value::Array(messages) => {
            for message in messages {
                let _ = inbound.send(Inbound::Message(message));
            }
        }
        message => {
            let _ = inbound.send(Inbound::Message(message));
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One session's connection to its server.
#[derive(Debug)]
pub(crate) enum Transport {
    Stdio(StdioTransport),
    Http(HttpTransport),
    Sse(SseTransport),
}

impl Transport {
    pub(crate) async fn send(&self, message: &Value) -> Result<(), String> {
        match self {
            Self::Stdio(transport) => transport.send(message).await,
            Self::Http(transport) => transport.send(message).await,
            Self::Sse(transport) => transport.send(message).await,
        }
    }

    /// Tells HTTP transports the negotiated protocol version, for the `MCP-Protocol-Version` header.
    pub(crate) fn set_protocol_version(&self, version: &str) {
        let Ok(value) = HeaderValue::from_str(version) else {
            return;
        };
        match self {
            Self::Stdio(_) => {}
            Self::Http(transport) => *lock(&transport.protocol) = Some(value),
            Self::Sse(transport) => *lock(&transport.protocol) = Some(value),
        }
    }

    /// Stops the server or drops the connection.
    pub(crate) async fn close(&self) {
        match self {
            Self::Stdio(transport) => transport.close().await,
            Self::Http(transport) => transport.abort_tasks(),
            Self::Sse(transport) => transport.reader.abort(),
        }
    }

    /// Lets a stdio server's last stderr arrive before a failed connect reports it.
    pub(crate) async fn settle_stderr(&self) {
        if let Self::Stdio(transport) = self {
            let mut reader_done = transport.stderr_done.clone();
            let _ = tokio::time::timeout(STDERR_SETTLE, reader_done.wait_for(|done| *done)).await;
        }
    }
}

// ─── stdio ──────────────────────────────────────────────────────────────────

/// Why a stdio server did not start.
#[derive(Debug)]
pub(crate) enum SpawnError {
    NotFound,
    Other(String),
}

/// A local server process in its own process group.
#[derive(Debug)]
pub(crate) struct StdioTransport {
    stdin: tokio::sync::Mutex<Option<ChildStdin>>,
    child: tokio::sync::Mutex<Option<Child>>,
    pgid: Option<i32>,
    stopped: AtomicBool,
    stdout_reader: JoinHandle<()>,
    stderr_reader: Mutex<Option<JoinHandle<()>>>,
    stderr_done: tokio::sync::watch::Receiver<bool>,
}

/// What a stdio server runs.
#[derive(Debug)]
pub(crate) struct StdioSpawn<'a> {
    pub(crate) command: &'a str,
    pub(crate) args: &'a [String],
    pub(crate) env: HashMap<String, String>,
    pub(crate) cwd: &'a Path,
}

impl StdioTransport {
    pub(crate) fn spawn(
        spec: StdioSpawn<'_>,
        inbound: InboundTx,
        emitter: Emitter,
        stderr_tail: Arc<Mutex<String>>,
    ) -> Result<Self, SpawnError> {
        let mut child = spawn_stdio_child(&spec)?;
        let pgid = child.id().and_then(|pid| i32::try_from(pid).ok());
        let stdin = child.stdin.take();
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| SpawnError::Other("The server has no stdout.".into()))?;
        let stderr = child.stderr.take();

        let stdout_reader = tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if line.trim().is_empty() {
                    continue;
                }
                // Like the SDK, a line that is not JSON-RPC is skipped.
                if let Ok(value) = serde_json::from_str::<Value>(&line) {
                    deliver(&inbound, value);
                }
            }
            let _ = inbound.send(Inbound::Closed);
        });
        let (done_tx, stderr_done) = tokio::sync::watch::channel(false);
        let stderr_reader = stderr.map(|mut stderr| {
            tokio::spawn(async move {
                let mut buffer = vec![0_u8; 8_192];
                let mut carry: Vec<u8> = Vec::new();
                while let Ok(read) = stderr.read(&mut buffer).await {
                    if read == 0 {
                        break;
                    }
                    carry.extend_from_slice(&buffer[..read]);
                    let text = take_utf8(&mut carry);
                    if text.is_empty() {
                        continue;
                    }
                    push_tail(&stderr_tail, &text);
                    emitter.emit(McpEventKind::Stderr { text }).await;
                }
                if !carry.is_empty() {
                    let text = String::from_utf8_lossy(&carry).into_owned();
                    push_tail(&stderr_tail, &text);
                    emitter.emit(McpEventKind::Stderr { text }).await;
                }
                done_tx.send_replace(true);
            })
        });
        Ok(Self {
            stdin: tokio::sync::Mutex::new(stdin),
            child: tokio::sync::Mutex::new(Some(child)),
            pgid,
            stopped: AtomicBool::new(false),
            stdout_reader,
            stderr_reader: Mutex::new(stderr_reader),
            stderr_done,
        })
    }

    async fn send(&self, message: &Value) -> Result<(), String> {
        let mut stdin = self.stdin.lock().await;
        let Some(stdin) = stdin.as_mut() else {
            return Err("Not connected".into());
        };
        let mut line = message.to_string();
        line.push('\n');
        stdin
            .write_all(line.as_bytes())
            .await
            .map_err(write_error)?;
        stdin.flush().await.map_err(write_error)
    }

    /// Closes stdin, then SIGTERM and SIGKILL to the process group if the server lingers, and
    /// SIGTERM to whatever it left in its group.
    ///
    /// Exits are polled ([`conn_process::wait_polled`]), never awaited on SIGCHLD, which the
    /// embedded Chromium can disable. A server still alive after SIGKILL goes to the reaper.
    async fn close(&self) {
        drop(self.stdin.lock().await.take());
        let child = self.child.lock().await.take();
        if let Some(mut child) = child
            && tokio::time::timeout(EXIT_GRACE, conn_process::wait_polled(&mut child))
                .await
                .is_err()
        {
            signal_group(self.pgid, GroupSignal::Terminate);
            if tokio::time::timeout(EXIT_GRACE, conn_process::wait_polled(&mut child))
                .await
                .is_err()
            {
                signal_group(self.pgid, GroupSignal::Kill);
                conn_process::retire(child);
            }
        }
        signal_group(self.pgid, GroupSignal::Terminate);
        self.stopped.store(true, Ordering::SeqCst);
        self.stdout_reader.abort();
        if let Some(handle) = lock(&self.stderr_reader).take() {
            handle.abort();
        }
    }
}

impl Drop for StdioTransport {
    fn drop(&mut self) {
        if !self.stopped.load(Ordering::SeqCst) {
            signal_group(self.pgid, GroupSignal::Terminate);
        }
        // `kill_on_drop` alone leaves the exit to Tokio, which needs SIGCHLD.
        if let Some(child) = self.child.get_mut().take() {
            conn_process::retire(child);
        }
        self.stdout_reader.abort();
        if let Some(handle) = lock(&self.stderr_reader).take() {
            handle.abort();
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum GroupSignal {
    Terminate,
    Kill,
}

#[cfg(unix)]
fn signal_group(pgid: Option<i32>, signal: GroupSignal) {
    use nix::sys::signal::{Signal, killpg};
    use nix::unistd::Pid;
    let Some(pgid) = pgid.filter(|pgid| *pgid > 1) else {
        return;
    };
    let signal = match signal {
        GroupSignal::Terminate => Signal::SIGTERM,
        GroupSignal::Kill => Signal::SIGKILL,
    };
    let _ = killpg(Pid::from_raw(pgid), signal);
}

#[cfg(not(unix))]
fn signal_group(_pgid: Option<i32>, _signal: GroupSignal) {}

fn build_stdio_command(program: &OsStr, spec: &StdioSpawn<'_>) -> Command {
    let mut command = Command::new(program);
    command
        .args(spec.args)
        .env_clear()
        .envs(&spec.env)
        .current_dir(spec.cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);
    command
}

#[cfg(target_os = "macos")]
fn spawn_stdio_child(spec: &StdioSpawn<'_>) -> Result<Child, SpawnError> {
    spawn_resolved_candidates(spec)
}

#[cfg(not(target_os = "macos"))]
fn spawn_stdio_child(spec: &StdioSpawn<'_>) -> Result<Child, SpawnError> {
    build_stdio_command(OsStr::new(spec.command), spec)
        .spawn()
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                SpawnError::NotFound
            } else {
                SpawnError::Other(error.to_string())
            }
        })
}

/// Spawns `spec` by evaluating absolute Unix executable candidates strictly in `PATH` order and
/// falling through on `PermissionDenied` or `NotFound` (e.g. a broken shebang interpreter) so
/// later `PATH` entries still get a chance, matching POSIX `execvp`.
#[cfg(any(target_os = "macos", all(unix, test)))]
fn spawn_resolved_candidates(spec: &StdioSpawn<'_>) -> Result<Child, SpawnError> {
    let candidates = unix_exec::resolve_executable_candidates(spec.command, &spec.env, spec.cwd)?;
    let mut permission_denied: Option<String> = None;
    for candidate in candidates {
        match candidate {
            unix_exec::PathCandidate::Denied(message) => {
                permission_denied.get_or_insert(message);
            }
            unix_exec::PathCandidate::Executable(program) => {
                match build_stdio_command(program.as_os_str(), spec).spawn() {
                    Ok(child) => return Ok(child),
                    Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                        permission_denied
                            .get_or_insert_with(|| format!("{}: {error}", program.display()));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(SpawnError::Other(error.to_string())),
                }
            }
        }
    }
    Err(permission_denied.map_or(SpawnError::NotFound, SpawnError::Other))
}

#[cfg(any(target_os = "macos", all(unix, test)))]
mod unix_exec {
    use std::collections::HashMap;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::{Path, PathBuf};

    use nix::errno::Errno;
    use nix::fcntl::{AT_FDCWD, AtFlags};
    use nix::unistd::{AccessFlags, faccessat};

    use super::SpawnError;

    /// Darwin's `_PATH_DEFPATH` (used by `execvp` when `PATH` is unset in the child environment).
    #[cfg(target_os = "macos")]
    const DEFAULT_PATH: &str = "/usr/bin:/bin";
    #[cfg(not(target_os = "macos"))]
    const DEFAULT_PATH: &str = "/bin:/usr/bin";

    /// One screened entry in `PATH` order: either an absolute executable candidate to try spawning
    /// or an `EACCES` denial remembered in case no candidate succeeds.
    #[derive(Debug, PartialEq, Eq)]
    pub(super) enum PathCandidate {
        Executable(PathBuf),
        Denied(String),
    }

    #[derive(Debug)]
    enum CandidateStatus {
        Executable,
        NotFound,
        NotADirectory(String),
        Directory,
        NotExecutable,
        PermissionDenied(String),
        Other(String),
    }

    /// Resolves `command` into screened candidates strictly in `PATH` order using the child's
    /// effective `PATH` and `cwd`.
    ///
    /// Passing an absolute program path to `tokio::process::Command` keeps `std::process` on
    /// `posix_spawn` on macOS even when `.env_clear()`, `.current_dir(...)`, and
    /// `.process_group(0)` are combined. A bare or relative program path with a cleared/modified
    /// `PATH` or child `cwd` forces stdlib to fall back to `fork()` + `execve()`, which can crash
    /// in multithreaded macOS processes inside `libSystem_atfork_child` -> `_notify_fork_child`.
    pub(super) fn resolve_executable_candidates(
        command: &str,
        env: &HashMap<String, String>,
        cwd: &Path,
    ) -> Result<Vec<PathCandidate>, SpawnError> {
        if command.is_empty() {
            return Err(SpawnError::NotFound);
        }

        let base_cwd = anchor_cwd(cwd)?;
        let path = Path::new(command);
        if path.is_absolute() || command.contains('/') {
            let candidate = if path.is_absolute() {
                path.to_path_buf()
            } else {
                join_relative(&base_cwd, path)
            };
            return match inspect_candidate(&candidate) {
                CandidateStatus::Executable => Ok(vec![PathCandidate::Executable(candidate)]),
                CandidateStatus::NotFound => Err(SpawnError::NotFound),
                CandidateStatus::Directory | CandidateStatus::NotExecutable => {
                    Err(SpawnError::Other(permission_denied_message(&candidate)))
                }
                CandidateStatus::PermissionDenied(message)
                | CandidateStatus::NotADirectory(message)
                | CandidateStatus::Other(message) => Err(SpawnError::Other(message)),
            };
        }

        // Unset PATH falls back to `_PATH_DEFPATH`; explicitly empty `PATH=""` searches `cwd`.
        let path_var = env.get("PATH").map_or(DEFAULT_PATH, String::as_str);
        let mut candidates = Vec::new();
        let mut has_executable = false;
        let mut first_denied: Option<String> = None;
        for entry in std::env::split_paths(path_var) {
            let dir = if entry.as_os_str().is_empty() {
                base_cwd.clone()
            } else if entry.is_absolute() {
                entry
            } else {
                join_relative(&base_cwd, &entry)
            };
            let candidate = dir.join(command);
            match inspect_candidate(&candidate) {
                CandidateStatus::Executable => {
                    has_executable = true;
                    candidates.push(PathCandidate::Executable(candidate));
                }
                CandidateStatus::NotFound | CandidateStatus::NotADirectory(_) => {}
                CandidateStatus::Directory | CandidateStatus::NotExecutable => {
                    let message = permission_denied_message(&candidate);
                    first_denied.get_or_insert_with(|| message.clone());
                    candidates.push(PathCandidate::Denied(message));
                }
                CandidateStatus::PermissionDenied(message) => {
                    first_denied.get_or_insert_with(|| message.clone());
                    candidates.push(PathCandidate::Denied(message));
                }
                CandidateStatus::Other(_) => {}
            }
        }

        if !has_executable {
            return Err(first_denied.map_or(SpawnError::NotFound, SpawnError::Other));
        }

        Ok(candidates)
    }

    fn anchor_cwd(cwd: &Path) -> Result<PathBuf, SpawnError> {
        if cwd.is_absolute() {
            Ok(cwd.to_path_buf())
        } else {
            let current = std::env::current_dir().map_err(|error| {
                SpawnError::Other(format!(
                    "Could not determine current directory to resolve {}: {error}",
                    cwd.display()
                ))
            })?;
            Ok(join_relative(&current, cwd))
        }
    }

    /// Joins a relative path onto `base`, stripping redundant leading `./` segments while
    /// preserving symlinks and `..` segments untouched.
    fn join_relative(base: &Path, relative: &Path) -> PathBuf {
        let mut trimmed = relative;
        while let Ok(rest) = trimmed.strip_prefix(".") {
            if rest.as_os_str().len() == trimmed.as_os_str().len() {
                break;
            }
            trimmed = rest;
        }
        if trimmed.as_os_str().is_empty() {
            base.to_path_buf()
        } else {
            base.join(trimmed)
        }
    }

    fn inspect_candidate(path: &Path) -> CandidateStatus {
        let metadata = match std::fs::metadata(path) {
            Ok(metadata) => metadata,
            Err(error) => {
                return match error.kind() {
                    std::io::ErrorKind::NotFound => CandidateStatus::NotFound,
                    std::io::ErrorKind::NotADirectory => {
                        CandidateStatus::NotADirectory(error.to_string())
                    }
                    std::io::ErrorKind::PermissionDenied => {
                        CandidateStatus::PermissionDenied(error.to_string())
                    }
                    _ => CandidateStatus::Other(error.to_string()),
                };
            }
        };
        if metadata.is_dir() {
            return CandidateStatus::Directory;
        }
        if !metadata.is_file() || metadata.permissions().mode() & 0o111 == 0 {
            return CandidateStatus::NotExecutable;
        }
        #[cfg(not(target_os = "android"))]
        let flags = AtFlags::AT_EACCESS;
        #[cfg(target_os = "android")]
        let flags = AtFlags::empty();
        match faccessat(AT_FDCWD, path, AccessFlags::X_OK, flags) {
            Ok(()) => CandidateStatus::Executable,
            Err(Errno::EACCES | Errno::EPERM) => CandidateStatus::NotExecutable,
            Err(Errno::ENOENT) => CandidateStatus::NotFound,
            Err(Errno::ENOTDIR) => {
                CandidateStatus::NotADirectory(std::io::Error::from(Errno::ENOTDIR).to_string())
            }
            Err(errno) => CandidateStatus::Other(std::io::Error::from(errno).to_string()),
        }
    }

    fn permission_denied_message(path: &Path) -> String {
        let error = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        format!("{}: {error}", path.display())
    }
}

/// The valid UTF-8 prefix of `bytes`, leaving an incomplete trailing character for later.
fn take_utf8(bytes: &mut Vec<u8>) -> String {
    let valid = match std::str::from_utf8(bytes) {
        Ok(_) => bytes.len(),
        Err(error) if error.error_len().is_none() => error.valid_up_to(),
        Err(_) => {
            let text = String::from_utf8_lossy(bytes).into_owned();
            bytes.clear();
            return text;
        }
    };
    let rest = bytes.split_off(valid);
    let text = String::from_utf8_lossy(bytes).into_owned();
    *bytes = rest;
    text
}

/// A server that exited before reading its input closes the connection, as its EOF does.
fn write_error(error: std::io::Error) -> String {
    if error.kind() == std::io::ErrorKind::BrokenPipe {
        super::rpc::CONNECTION_CLOSED.to_owned()
    } else {
        error.to_string()
    }
}

fn push_tail(tail: &Mutex<String>, text: &str) {
    let mut tail = lock(tail);
    tail.push_str(text);
    let chars = tail.chars().count();
    if chars > STDERR_TAIL_CHARS {
        let cut = tail
            .char_indices()
            .nth(chars - STDERR_TAIL_CHARS)
            .map_or(0, |(index, _)| index);
        tail.drain(..cut);
    }
}

// ─── HTTP ───────────────────────────────────────────────────────────────────

/// Parses and checks a server URL with Conn's messages.
pub(crate) fn parse_server_url(url: &str) -> Result<Url, String> {
    let url = Url::parse(url).map_err(|_| "Enter a full URL, such as https://app.test/mcp.")?;
    if url.scheme() != "http" && url.scheme() != "https" {
        return Err("Only http and https URLs can be used.".into());
    }
    Ok(url)
}

/// The user's headers; rows without a name are skipped.
pub(crate) fn header_map(headers: &[McpHeader]) -> Result<HeaderMap, String> {
    let mut map = HeaderMap::new();
    for header in headers {
        let name = header.name.trim();
        if name.is_empty() {
            continue;
        }
        let name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| format!("{name} is not a valid header name."))?;
        let value = HeaderValue::from_str(&header.value)
            .map_err(|_| format!("The {name} header has a value that cannot be sent."))?;
        map.append(name, value);
    }
    Ok(map)
}

pub(crate) fn http_client() -> Result<Client, String> {
    Client::builder()
        .build()
        .map_err(|error| format!("Could not set up HTTP: {error}"))
}

fn is_event_stream(headers: &HeaderMap) -> bool {
    headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("text/event-stream"))
}

fn error_text(error: &reqwest::Error) -> String {
    let mut text = error.to_string();
    let mut source = std::error::Error::source(error);
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    text
}

/// Reads JSON-RPC messages from an event stream until it ends. `endpoint` takes the legacy
/// transport's `endpoint` event.
async fn read_event_stream(
    mut response: reqwest::Response,
    inbound: &InboundTx,
    mut endpoint: Option<oneshot::Sender<String>>,
) {
    let mut parser = SseParser::default();
    while let Ok(Some(chunk)) = response.chunk().await {
        for event in parser.push(&chunk) {
            match event.event.as_str() {
                "endpoint" => {
                    if let Some(sender) = endpoint.take() {
                        let _ = sender.send(event.data);
                    }
                }
                "" | "message" => {
                    if let Ok(value) = serde_json::from_str::<Value>(&event.data) {
                        deliver(inbound, value);
                    }
                }
                _ => {}
            }
        }
    }
}

/// Streamable HTTP: each message is a POST; answers come back as JSON or an event stream.
#[derive(Debug)]
pub(crate) struct HttpTransport {
    client: Client,
    url: Url,
    headers: HeaderMap,
    session: Mutex<Option<HeaderValue>>,
    protocol: Mutex<Option<HeaderValue>>,
    inbound: InboundTx,
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

impl HttpTransport {
    pub(crate) fn new(url: Url, headers: HeaderMap, inbound: InboundTx) -> Result<Self, String> {
        Ok(Self {
            client: http_client()?,
            url,
            headers,
            session: Mutex::new(None),
            protocol: Mutex::new(None),
            inbound,
            tasks: Mutex::new(Vec::new()),
        })
    }

    fn request_headers(&self) -> HeaderMap {
        let mut headers = self.headers.clone();
        if let Some(session) = lock(&self.session).clone() {
            headers.insert(SESSION_HEADER, session);
        }
        if let Some(protocol) = lock(&self.protocol).clone() {
            headers.insert(PROTOCOL_HEADER, protocol);
        }
        headers
    }

    fn track(&self, handle: JoinHandle<()>) {
        let mut tasks = lock(&self.tasks);
        tasks.retain(|task| !task.is_finished());
        tasks.push(handle);
    }

    fn abort_tasks(&self) {
        for task in lock(&self.tasks).drain(..) {
            task.abort();
        }
    }

    async fn send(&self, message: &Value) -> Result<(), String> {
        let response = self
            .client
            .post(self.url.clone())
            .headers(self.request_headers())
            .header(ACCEPT, "application/json, text/event-stream")
            .header(CONTENT_TYPE, "application/json")
            .body(message.to_string())
            .send()
            .await
            .map_err(|error| error_text(&error))?;
        if let Some(session) = response.headers().get(SESSION_HEADER) {
            *lock(&self.session) = Some(session.clone());
        }
        let status = response.status();
        if !status.is_success() {
            let text = response.text().await.unwrap_or_default();
            return Err(format!(
                "Error POSTing to endpoint (HTTP {}): {text}",
                status.as_u16()
            ));
        }
        if status == StatusCode::ACCEPTED {
            if message.get("method").and_then(Value::as_str) == Some("notifications/initialized") {
                self.open_get_stream();
            }
            return Ok(());
        }
        let is_request = message.get("method").is_some() && message.get("id").is_some();
        if is_event_stream(response.headers()) {
            let inbound = self.inbound.clone();
            self.track(tokio::spawn(async move {
                read_event_stream(response, &inbound, None).await;
            }));
            return Ok(());
        }
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_owned();
        if content_type.starts_with("application/json") {
            let body = response.text().await.map_err(|error| error_text(&error))?;
            let value: Value = serde_json::from_str(&body)
                .map_err(|error| format!("The server sent invalid JSON: {error}"))?;
            deliver(&self.inbound, value);
            return Ok(());
        }
        if is_request {
            return Err(format!("Unexpected content type: {content_type}"));
        }
        Ok(())
    }

    /// The optional GET stream for messages the server starts; a 405 means it has none.
    fn open_get_stream(&self) {
        let request = self
            .client
            .get(self.url.clone())
            .headers(self.request_headers())
            .header(ACCEPT, "text/event-stream");
        let inbound = self.inbound.clone();
        self.track(tokio::spawn(async move {
            let Ok(response) = request.send().await else {
                return;
            };
            if response.status().is_success() && is_event_stream(response.headers()) {
                read_event_stream(response, &inbound, None).await;
            }
        }));
    }
}

impl Drop for HttpTransport {
    fn drop(&mut self) {
        self.abort_tasks();
    }
}

/// Aborts a spawned task if dropped before ownership is transferred to `SseTransport`.
struct AbortOnDrop(Option<JoinHandle<()>>);

impl AbortOnDrop {
    fn into_inner(mut self) -> Option<JoinHandle<()>> {
        self.0.take()
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

/// Legacy HTTP+SSE: one GET event stream for everything the server sends, and POSTs to the
/// endpoint its first event names.
#[derive(Debug)]
pub(crate) struct SseTransport {
    client: Client,
    endpoint: Url,
    headers: HeaderMap,
    protocol: Mutex<Option<HeaderValue>>,
    reader: JoinHandle<()>,
}

impl SseTransport {
    pub(crate) async fn connect(
        url: Url,
        headers: HeaderMap,
        inbound: InboundTx,
    ) -> Result<Self, String> {
        let client = http_client()?;
        let response = client
            .get(url.clone())
            .headers(headers.clone())
            .header(ACCEPT, "text/event-stream")
            .send()
            .await
            .map_err(|error| format!("SSE error: {}", error_text(&error)))?;
        let status = response.status();
        if !status.is_success() {
            return Err(format!(
                "SSE error: Non-200 status code ({})",
                status.as_u16()
            ));
        }
        let (endpoint_tx, endpoint_rx) = oneshot::channel();
        let reader = AbortOnDrop(Some(tokio::spawn(async move {
            read_event_stream(response, &inbound, Some(endpoint_tx)).await;
            let _ = inbound.send(Inbound::Closed);
        })));
        let Ok(path) = endpoint_rx.await else {
            return Err("SSE error: the stream ended before the server named its endpoint.".into());
        };
        let endpoint = match url.join(&path) {
            Ok(endpoint) if endpoint.origin() == url.origin() => endpoint,
            Ok(endpoint) => {
                return Err(format!(
                    "Endpoint origin does not match connection origin: {}",
                    endpoint.origin().ascii_serialization()
                ));
            }
            Err(error) => {
                return Err(format!("SSE error: bad endpoint {path}: {error}"));
            }
        };
        let Some(reader) = reader.into_inner() else {
            return Err("SSE error: reader task missing.".into());
        };
        Ok(Self {
            client,
            endpoint,
            headers,
            protocol: Mutex::new(None),
            reader,
        })
    }

    async fn send(&self, message: &Value) -> Result<(), String> {
        let mut headers = self.headers.clone();
        if let Some(protocol) = lock(&self.protocol).clone() {
            headers.insert(PROTOCOL_HEADER, protocol);
        }
        let response = self
            .client
            .post(self.endpoint.clone())
            .headers(headers)
            .header(CONTENT_TYPE, "application/json")
            .body(message.to_string())
            .send()
            .await
            .map_err(|error| error_text(&error))?;
        let status = response.status();
        if !status.is_success() {
            let text = response.text().await.unwrap_or_default();
            return Err(format!(
                "Error POSTing to endpoint (HTTP {}): {text}",
                status.as_u16()
            ));
        }
        Ok(())
    }
}

impl Drop for SseTransport {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_split_utf8_for_the_next_chunk() {
        let mut bytes = "é".as_bytes()[..1].to_vec();
        assert_eq!(take_utf8(&mut bytes), "", "nothing yet");
        bytes.extend_from_slice(&"é".as_bytes()[1..]);
        bytes.extend_from_slice(b"x");
        assert_eq!(take_utf8(&mut bytes), "éx", "whole char");
        assert!(bytes.is_empty(), "drained");
    }

    #[test]
    fn keeps_the_stderr_tail() {
        let tail = Mutex::new(String::new());
        push_tail(&tail, &"a".repeat(1_500));
        push_tail(&tail, &"b".repeat(1_000));
        let tail = lock(&tail);
        assert_eq!(tail.len(), STDERR_TAIL_CHARS, "capped");
        assert!(tail.ends_with('b') && tail.starts_with('a'), "newest kept");
    }

    #[test]
    fn checks_urls_and_headers() {
        assert_eq!(
            parse_server_url("app.test/mcp").err().as_deref(),
            Some("Enter a full URL, such as https://app.test/mcp."),
            "relative"
        );
        assert_eq!(
            parse_server_url("ftp://x/").err().as_deref(),
            Some("Only http and https URLs can be used."),
            "scheme"
        );
        let headers = header_map(&[
            McpHeader {
                name: " Authorization ".into(),
                value: "Bearer t".into(),
            },
            McpHeader {
                name: " ".into(),
                value: "skipped".into(),
            },
        ])
        .expect("headers");
        assert_eq!(headers.len(), 1, "blank name skipped");
        assert_eq!(
            headers
                .get("authorization")
                .and_then(|value| value.to_str().ok()),
            Some("Bearer t"),
            "trimmed name"
        );
    }

    #[cfg(unix)]
    mod unix_exec_tests {
        use std::os::unix::fs::PermissionsExt as _;
        use std::path::PathBuf;

        use super::*;
        use crate::transport::unix_exec::{PathCandidate, resolve_executable_candidates};

        fn executable_paths(candidates: &[PathCandidate]) -> Vec<PathBuf> {
            candidates
                .iter()
                .filter_map(|candidate| match candidate {
                    PathCandidate::Executable(path) => Some(path.clone()),
                    PathCandidate::Denied(_) => None,
                })
                .collect()
        }

        fn has_denied(candidates: &[PathCandidate]) -> bool {
            candidates
                .iter()
                .any(|candidate| matches!(candidate, PathCandidate::Denied(_)))
        }

        struct TempDir(PathBuf);

        impl TempDir {
            fn new(name: &str) -> Self {
                use std::sync::atomic::{AtomicU64, Ordering};
                static NEXT_ID: AtomicU64 = AtomicU64::new(0);
                let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
                let path = std::env::temp_dir().join(format!(
                    "conn-mcp-transport-{name}-{}-{id}",
                    std::process::id()
                ));
                std::fs::create_dir_all(&path).expect("create temp dir");
                Self(path)
            }

            fn path(&self) -> &Path {
                &self.0
            }
        }

        impl Drop for TempDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        fn write_script(path: &Path, body: &str, mode: u32) {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("create parent dir");
            }
            std::fs::write(path, body).expect("write script");
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
                .expect("set permissions");
        }

        fn write_executable(path: &Path) {
            write_script(path, "#!/bin/sh\nexit 0\n", 0o755);
        }

        fn env_with_path(path: &str) -> HashMap<String, String> {
            HashMap::from([("PATH".to_owned(), path.to_owned())])
        }

        /// Spawns `spec`, retrying while a candidate is briefly `ETXTBSY`.
        ///
        /// These tests write a script and then exec it. Other test threads spawn children at the
        /// same time. A child forked while `write_script` holds its write fd keeps a copy of that
        /// fd until it execs (`O_CLOEXEC` closes it only at exec), so Linux can reject our exec
        /// with "Text file busy". The fd goes away within microseconds, so a short retry is enough.
        fn spawn_retrying_text_file_busy(spec: &StdioSpawn<'_>) -> Result<Child, SpawnError> {
            let busy = std::io::Error::from(nix::errno::Errno::ETXTBSY).to_string();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                match spawn_resolved_candidates(spec) {
                    Err(SpawnError::Other(message))
                        if message.contains(&busy) && std::time::Instant::now() < deadline =>
                    {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    result => return result,
                }
            }
        }

        #[test]
        fn resolves_absolute_executable_and_preserves_symlinks() {
            let dir = TempDir::new("abs");
            let exe = dir.path().join("server");
            write_executable(&exe);
            let env = HashMap::new();

            let resolved =
                resolve_executable_candidates(exe.to_str().expect("utf8 path"), &env, dir.path())
                    .expect("abs");
            assert_eq!(
                executable_paths(&resolved),
                vec![exe.clone()],
                "absolute executable returned unchanged"
            );
            assert!(
                executable_paths(&resolved)
                    .iter()
                    .all(|path| path.is_absolute()),
                "resolved path is absolute"
            );

            let link = dir.path().join("server-link");
            std::os::unix::fs::symlink(&exe, &link).expect("symlink");
            let linked =
                resolve_executable_candidates(link.to_str().expect("utf8 link"), &env, dir.path())
                    .expect("symlink");
            assert_eq!(
                executable_paths(&linked),
                vec![link],
                "symlink path is preserved rather than canonicalized"
            );

            let missing = dir.path().join("missing");
            assert!(
                matches!(
                    resolve_executable_candidates(
                        missing.to_str().expect("utf8 missing"),
                        &env,
                        dir.path()
                    ),
                    Err(SpawnError::NotFound)
                ),
                "missing absolute path reports NotFound"
            );

            let subdir = dir.path().join("subdir");
            std::fs::create_dir_all(&subdir).expect("subdir");
            let dir_err =
                resolve_executable_candidates(subdir.to_str().expect("utf8 dir"), &env, dir.path())
                    .expect_err("directory is not executable");
            assert!(
                matches!(dir_err, SpawnError::Other(ref msg) if msg.to_ascii_lowercase().contains("permission denied")),
                "directory reports permission denied: {dir_err:?}"
            );

            let non_exec = dir.path().join("nonexec");
            write_script(&non_exec, "#!/bin/sh\nexit 0\n", 0o644);
            let perm_err = resolve_executable_candidates(
                non_exec.to_str().expect("utf8 nonexec"),
                &env,
                dir.path(),
            )
            .expect_err("non-executable absolute path must fail");
            assert!(
                matches!(perm_err, SpawnError::Other(ref msg) if msg.to_ascii_lowercase().contains("permission denied")),
                "non-executable absolute path reports permission denied: {perm_err:?}"
            );
        }

        #[test]
        fn resolves_relative_slash_command_against_cwd() {
            let dir = TempDir::new("rel");
            let local = dir.path().join("tool");
            let nested = dir.path().join("bin").join("nested");
            write_executable(&local);
            write_executable(&nested);
            let env = HashMap::new();

            let from_dot =
                resolve_executable_candidates("./tool", &env, dir.path()).expect("./tool");
            assert_eq!(
                executable_paths(&from_dot),
                vec![local.clone()],
                "./tool resolves against cwd"
            );

            let from_double_dot_slash =
                resolve_executable_candidates("././tool", &env, dir.path()).expect("././tool");
            assert_eq!(
                executable_paths(&from_double_dot_slash),
                vec![local],
                "././tool strips redundant leading ./"
            );

            let from_subdir =
                resolve_executable_candidates("bin/nested", &env, dir.path()).expect("bin/nested");
            assert_eq!(
                executable_paths(&from_subdir),
                vec![nested],
                "bin/nested resolves against cwd"
            );

            assert!(
                matches!(
                    resolve_executable_candidates("./missing", &env, dir.path()),
                    Err(SpawnError::NotFound)
                ),
                "missing relative path reports NotFound"
            );

            let non_exec = dir.path().join("not-exec");
            write_script(&non_exec, "#!/bin/sh\nexit 0\n", 0o644);
            let perm_err = resolve_executable_candidates("./not-exec", &env, dir.path())
                .expect_err("non-executable relative path must fail");
            assert!(
                matches!(perm_err, SpawnError::Other(ref msg) if msg.to_ascii_lowercase().contains("permission denied")),
                "non-executable relative path reports permission denied: {perm_err:?}"
            );
        }

        #[test]
        fn resolves_bare_command_from_child_path_with_relative_empty_and_unset_path() {
            let dir = TempDir::new("path");
            let cwd = dir.path().join("work");
            let abs_bin = dir.path().join("abs-bin");
            let rel_bin = cwd.join("local-bin");
            std::fs::create_dir_all(&cwd).expect("cwd");

            let abs_tool = abs_bin.join("alpha");
            let rel_tool = rel_bin.join("beta");
            let cwd_tool = cwd.join("gamma");
            write_executable(&abs_tool);
            write_executable(&rel_tool);
            write_executable(&cwd_tool);

            let path_val = format!("{}:local-bin:./missing-rel", abs_bin.display());
            let env = env_with_path(&path_val);

            let found_abs =
                resolve_executable_candidates("alpha", &env, &cwd).expect("alpha in abs PATH");
            assert_eq!(
                executable_paths(&found_abs),
                vec![abs_tool],
                "found in absolute PATH entry"
            );

            let found_rel =
                resolve_executable_candidates("beta", &env, &cwd).expect("beta in rel PATH");
            assert_eq!(
                executable_paths(&found_rel),
                vec![rel_tool],
                "found in relative PATH entry"
            );

            // Empty PATH segments (leading, middle, trailing, and bare empty) mean `.` (cwd).
            for (label, empty_path) in [
                ("leading empty", format!(":{}", abs_bin.display())),
                (
                    "middle empty",
                    format!("{}::{}", abs_bin.display(), rel_bin.display()),
                ),
                ("trailing empty", format!("{}:", abs_bin.display())),
                ("empty PATH", String::new()),
            ] {
                let env = env_with_path(&empty_path);
                let found = resolve_executable_candidates("gamma", &env, &cwd).expect(label);
                assert_eq!(
                    executable_paths(&found),
                    vec![cwd_tool.clone()],
                    "{label} searches cwd"
                );
            }

            // Explicitly empty PATH searches cwd only and does not fall back to _PATH_DEFPATH.
            assert!(
                matches!(
                    resolve_executable_candidates("sh", &env_with_path(""), &cwd),
                    Err(SpawnError::NotFound)
                ),
                "empty PATH searches cwd only, not _PATH_DEFPATH"
            );

            // Unset PATH falls back to _PATH_DEFPATH and resolves `/bin/sh`.
            let sh_from_default =
                resolve_executable_candidates("sh", &HashMap::new(), &cwd).expect("unset PATH sh");
            assert!(
                executable_paths(&sh_from_default).contains(&PathBuf::from("/bin/sh")),
                "unset PATH resolves /bin/sh via _PATH_DEFPATH: {sh_from_default:?}"
            );

            assert!(
                matches!(
                    resolve_executable_candidates("missing-cmd", &env, &cwd),
                    Err(SpawnError::NotFound)
                ),
                "missing command reports NotFound"
            );
            assert!(
                matches!(
                    resolve_executable_candidates("", &env, &cwd),
                    Err(SpawnError::NotFound)
                ),
                "empty command reports NotFound"
            );
        }

        #[test]
        fn skips_non_executable_zero_mode_and_directories_in_path_or_reports_permission_error() {
            let dir = TempDir::new("perms");
            let first = dir.path().join("first");
            let second = dir.path().join("second");
            let regular_file_as_path_entry = dir.path().join("not-a-dir");
            std::fs::write(&regular_file_as_path_entry, "file").expect("regular file");

            // `shadowed-644`: mode 0644 in `first`, executable in `second`.
            write_script(&first.join("shadowed-644"), "#!/bin/sh\nexit 0\n", 0o644);
            let shadowed_644_exec = second.join("shadowed-644");
            write_executable(&shadowed_644_exec);

            // `shadowed-000`: mode 0000 in `first`, executable in `second`.
            write_script(&first.join("shadowed-000"), "#!/bin/sh\nexit 0\n", 0o000);
            let shadowed_000_exec = second.join("shadowed-000");
            write_executable(&shadowed_000_exec);

            // Sole non-executable matches (0644 and 0000) -> permission denied.
            write_script(&first.join("only-644"), "#!/bin/sh\nexit 0\n", 0o644);
            write_script(&first.join("only-000"), "#!/bin/sh\nexit 0\n", 0o000);

            // `dir-shadowed`: directory in `first`, executable in `second`.
            std::fs::create_dir_all(first.join("dir-shadowed")).expect("dir-shadowed");
            let dir_shadowed_exec = second.join("dir-shadowed");
            write_executable(&dir_shadowed_exec);

            // `only-dir`: directory in `first`, absent in `second` -> permission denied (EACCES).
            std::fs::create_dir_all(first.join("only-dir")).expect("only-dir");

            let path_val = format!(
                "{}:{}:{}",
                regular_file_as_path_entry.display(),
                first.display(),
                second.display()
            );
            let env = env_with_path(&path_val);

            let shadowed_644 =
                resolve_executable_candidates("shadowed-644", &env, dir.path()).expect("644");
            assert_eq!(
                executable_paths(&shadowed_644),
                vec![shadowed_644_exec],
                "0644 earlier PATH entry skipped for later executable"
            );
            assert!(
                has_denied(&shadowed_644),
                "0644 earlier PATH entry records fallback permission error"
            );

            let shadowed_000 =
                resolve_executable_candidates("shadowed-000", &env, dir.path()).expect("000");
            assert_eq!(
                executable_paths(&shadowed_000),
                vec![shadowed_000_exec],
                "0000 earlier PATH entry skipped for later executable"
            );
            assert!(
                has_denied(&shadowed_000),
                "0000 earlier PATH entry records fallback permission error"
            );

            for name in ["only-644", "only-000", "only-dir"] {
                let perm_err = resolve_executable_candidates(name, &env, dir.path())
                    .expect_err("sole non-executable or directory PATH match must fail");
                assert!(
                    matches!(perm_err, SpawnError::Other(ref msg) if msg.to_ascii_lowercase().contains("permission denied")),
                    "{name} must report permission denied: {perm_err:?}"
                );
            }

            let dir_shadowed = resolve_executable_candidates("dir-shadowed", &env, dir.path())
                .expect("dir-shadowed");
            assert_eq!(
                executable_paths(&dir_shadowed),
                vec![dir_shadowed_exec],
                "directory in earlier PATH entry skipped for later executable"
            );
            assert!(
                has_denied(&dir_shadowed),
                "directory in earlier PATH entry remembers EACCES"
            );
        }

        #[test]
        fn every_resolved_candidate_is_absolute() {
            let dir = TempDir::new("all-abs");
            let cwd = dir.path().join("work");
            let rel_bin = cwd.join("bin");
            let second_bin = dir.path().join("other-bin");
            std::fs::create_dir_all(&cwd).expect("cwd");

            let direct = cwd.join("direct");
            let bin_tool = rel_bin.join("multi");
            let second_tool = second_bin.join("multi");
            write_executable(&direct);
            write_executable(&bin_tool);
            write_executable(&second_tool);

            let cases: Vec<(&str, &str, HashMap<String, String>, &Path)> = vec![
                (
                    "absolute command",
                    direct.to_str().expect("utf8"),
                    HashMap::new(),
                    &cwd,
                ),
                ("dot-slash command", "./direct", HashMap::new(), &cwd),
                ("relative subdir command", "bin/multi", HashMap::new(), &cwd),
                (
                    "relative PATH + multiple matches",
                    "multi",
                    env_with_path(&format!("bin:{}", second_bin.display())),
                    &cwd,
                ),
                ("empty PATH segment", "direct", env_with_path(""), &cwd),
                ("unset PATH default", "sh", HashMap::new(), Path::new(".")),
            ];

            for (label, command, env, case_cwd) in cases {
                let resolved = resolve_executable_candidates(command, &env, case_cwd).expect(label);
                let paths = executable_paths(&resolved);
                assert!(!paths.is_empty(), "{label} returned at least one candidate");
                assert!(
                    paths.iter().all(|path| path.is_absolute()),
                    "{label} returned a non-absolute candidate: {paths:?}"
                );
            }
        }

        #[tokio::test]
        async fn broken_shebang_in_earlier_path_falls_through_to_valid_executable() {
            let dir = TempDir::new("shebang");
            let nonexec_dir = dir.path().join("nonexec");
            let broken_dir = dir.path().join("broken");
            let good_dir = dir.path().join("good");

            let broken = broken_dir.join("probe");
            let good = good_dir.join("probe");
            write_script(&broken, "#!/nonexistent/conn-missing-interpreter\n", 0o755);
            write_script(&good, "#!/bin/sh\nprintf 'from-second'\n", 0o755);

            let env = env_with_path(&format!("{}:{}", broken_dir.display(), good_dir.display()));
            let resolved =
                resolve_executable_candidates("probe", &env, dir.path()).expect("candidates");
            assert_eq!(
                executable_paths(&resolved),
                vec![broken.clone(), good.clone()],
                "both executable candidates returned in PATH order"
            );

            let spec = StdioSpawn {
                command: "probe",
                args: &[],
                env,
                cwd: dir.path(),
            };
            let mut child =
                spawn_retrying_text_file_busy(&spec).expect("falls through broken shebang to good");
            let mut stdout = child.stdout.take().expect("stdout");
            let mut output = String::new();
            stdout.read_to_string(&mut output).await.expect("read");
            let status = child.wait().await.expect("wait");
            assert!(status.success(), "second candidate exited cleanly");
            assert_eq!(output, "from-second", "ran second candidate");

            // If an earlier PATH entry was non-executable and the only runnable candidate fails
            // with a broken shebang, the remembered permission-denied error surfaces.
            write_script(&nonexec_dir.join("probe"), "#!/bin/sh\nexit 0\n", 0o644);
            let failing_spec = StdioSpawn {
                command: "probe",
                args: &[],
                env: env_with_path(&format!(
                    "{}:{}",
                    nonexec_dir.display(),
                    broken_dir.display()
                )),
                cwd: dir.path(),
            };
            let error = spawn_retrying_text_file_busy(&failing_spec)
                .expect_err("must fail when no candidate spawns");
            assert!(
                matches!(error, SpawnError::Other(ref msg) if msg.to_ascii_lowercase().contains("permission denied")),
                "remembered EACCES surfaces after broken shebang fails: {error:?}"
            );
        }

        #[tokio::test]
        async fn preserves_path_order_for_first_permission_denied_error() {
            let dir = TempDir::new("eo");
            let first = dir.path().join("d1");
            let second = dir.path().join("d2");
            let denied_interp = dir.path().join("ni");

            write_script(&denied_interp, "", 0o000);
            let first_script = first.join("probe");
            write_script(
                &first_script,
                &format!("#!{}\n", denied_interp.display()),
                0o755,
            );
            let second_dir_match = second.join("probe");
            std::fs::create_dir_all(&second_dir_match).expect("second dir match");

            let spec = StdioSpawn {
                command: "probe",
                args: &[],
                env: env_with_path(&format!("{}:{}", first.display(), second.display())),
                cwd: dir.path(),
            };
            let error = spawn_retrying_text_file_busy(&spec)
                .expect_err("must fail when entry #1 denies at spawn and entry #2 is a directory");
            let first_str = first_script.to_string_lossy();
            let second_str = second_dir_match.to_string_lossy();
            assert!(
                matches!(
                    error,
                    SpawnError::Other(ref msg)
                        if msg.to_ascii_lowercase().contains("permission denied")
                            && msg.contains(first_str.as_ref())
                            && !msg.contains(second_str.as_ref())
                ),
                "must report entry #1's EACCES ({first_str}), not entry #2 ({second_str}): {error:?}"
            );
        }
    }
}
