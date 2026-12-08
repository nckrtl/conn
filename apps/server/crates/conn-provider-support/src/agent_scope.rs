//! Agent scopes: on Linux, every provider CLI runs in its own transient systemd user scope,
//! under a slice with its own memory limit. A runaway build an agent starts then meets that
//! limit, and the kernel's OOM killer stops the agent's scope, not the server's unit.
//!
//! T3's `AgentScope` (`apps/server/src/process/agentScope.ts` and
//! `packages/shared/src/AgentScope.ts`), with the same unit and slice names, properties,
//! limits, probes and fallbacks:
//!
//! - Every launch raises the agent's `oom_score_adj` to [`AGENT_OOM_SCORE_ADJ`], so the
//!   kernel picks an agent before the server.
//! - With `XDG_RUNTIME_DIR`, `systemd-run` and `systemctl`, and a user manager that accepts a
//!   probe scope, the agent runs as `systemd-run --user --scope` in
//!   `app-t3code-agents-<hash>.slice` (under `app-t3code-agents.slice`, which gets
//!   `MemoryHigh`/`MemoryMax` from the host's RAM). Without one of them the agent starts
//!   without a scope (the OOM score still rises), as in T3.
//! - One difference: on systemd 254 and later the scope gets `--expand-environment=no`, so an
//!   argument with `${NAME}`, `$$` or `$NAME` reaches the agent as given. T3 leaves
//!   `systemd-run`'s expansion on and changes such arguments.
//! - Elsewhere (macOS) [`AgentScope::default`] passes the command through unchanged.
//!
//! The server installs one scope at start ([`install`]); providers read it with [`current`].
//! A test binary installs none and gets the pass-through.
//!
//! Bounded: at most [`MAX_TRACKED_THREADS`] tracked threads, plus only scopes `systemctl`
//! proves still running; every background task ends within two minutes. Every `systemctl` run has a five-second deadline.

use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};

use conn_provider::BoxFuture;

use crate::process::LaunchSpec;

/// Above the user manager's default (200) so agents die before the session, but close to it:
/// jobs agents detach with `systemd-run --user` get that default, so a detached job using
/// most of memory dies before an agent does.
pub const AGENT_OOM_SCORE_ADJ: i32 = 300;

macro_rules! raise_oom_score_line {
    () => {
        "{ echo 300 >/proc/self/oom_score_adj; } 2>/dev/null"
    };
}

/// The shell line that raises the OOM score of the process that runs it.
pub const RAISE_OOM_SCORE_LINE: &str = raise_oom_score_line!();

const LAUNCH_SCRIPT: &str = concat!(raise_oom_score_line!(), "\n", "exec \"$@\"");

/// `systemd-run` needs `XDG_RUNTIME_DIR` to reach this user's manager.
const SCOPED_LAUNCH_SCRIPT: &str = concat!(
    raise_oom_score_line!(),
    "\n",
    ": \"${XDG_RUNTIME_DIR:=$1}\"\n",
    "export XDG_RUNTIME_DIR\n",
    "shift\n",
    "exec \"$@\""
);

const DEFAULT_SHELL: &str = "/bin/sh";

const AGENT_SLICE: &str = "app-t3code-agents.slice";
/// Owns every agent slice and competes with the server's unit or scope under `app.slice`.
const AGENTS_PARENT_SLICE: &str = "app-t3code.slice";
/// Low weights yield CPU and disk to the server under contention, where the user manager has
/// those controllers. `TasksMax` keeps agents below logind's 33% per-user task limit.
const AGENTS_PARENT_PROPERTIES: &[&str] = &["CPUWeight=10", "IOWeight=10", "TasksMax=25%"];
/// systemd's default 90 s stop timeout would outlast the leftover-agent wait. Delegation lets
/// rootless containers manage their own cgroups.
const SCOPE_OPTIONS: &[&str] = &["--property=TimeoutStopSec=10s", "--property=Delegate=yes"];

/// `systemd-run` expands `$NAME`, `${NAME}` and `$$` in the command's arguments from systemd
/// 254 on, unless told not to; that option came in the same release.
const NO_EXPAND_ENVIRONMENT: &str = "--expand-environment=no";
const EXPAND_ENVIRONMENT_SINCE: u32 = 254;

const RUN_TIMEOUT: Duration = Duration::from_secs(5);
const STOP_LEFTOVERS_TIMEOUT: Duration = Duration::from_secs(30);
const STOPPING_POLL_INTERVAL: Duration = Duration::from_millis(100);
const STOPPING_POLL_ATTEMPTS: usize = 20;
const CLEAR_FAILED_INTERVAL: Duration = Duration::from_secs(1);
const CLEAR_FAILED_ATTEMPTS: usize = 120;
/// The most threads whose scope is remembered for OOM diagnosis.
pub const MAX_TRACKED_THREADS: usize = 500;
/// Failed `systemctl show` runs after which an eviction scan stops.
const MAX_FAILED_PROBES: usize = 2;

const GIB: u64 = 1024 * 1024 * 1024;

/// The slice that holds this server's agents: one per state folder, so a restarted server
/// finds and stops what the previous one left.
pub fn owned_agent_slice(state_dir: &str) -> String {
    let hash = conn_support::hex::hex(&conn_support::hmac::sha256(state_dir.as_bytes()));
    format!(
        "app-t3code-agents-{}.slice",
        hash.get(..12).unwrap_or(&hash)
    )
}

/// `MemoryHigh` (`None` is `infinity`) and `MemoryMax` of the agents slice.
///
/// Agents leave about 6 GiB free before throttling and 4 GiB before an OOM kill (at least half
/// and three quarters of RAM go to agents), so the server and sshd keep working. Without swap,
/// `MemoryHigh` stalls every agent and never reaches the kill.
fn agent_slice_memory_limits(total: u64, has_swap: bool) -> (Option<u64>, u64) {
    let high = has_swap.then(|| total.saturating_sub(6 * GIB).max(total / 2));
    let three_quarters = u64::try_from(u128::from(total) * 3 / 4).unwrap_or(u64::MAX);
    (high, total.saturating_sub(4 * GIB).max(three_quarters))
}

fn memory_properties(total: u64, has_swap: bool) -> Vec<String> {
    let (high, max) = agent_slice_memory_limits(total, has_swap);
    vec![
        format!(
            "MemoryHigh={}",
            high.map_or_else(|| "infinity".to_owned(), |h| h.to_string())
        ),
        format!("MemoryMax={max}"),
    ]
}

/// A systemd scope a command runs in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SystemdScope {
    pub systemd_run: String,
    pub slice: String,
    pub unit: String,
    pub runtime_dir: String,
    pub options: Vec<String>,
}

/// What to run instead of the agent's own command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScopeCommand {
    pub command: String,
    pub args: Vec<String>,
    /// The systemd scope the command runs in, for [`AgentScope::stop`].
    pub unit: Option<String>,
}

/// `agentScopeCommand`: exec at every step keeps the agent's pid, stdio and signals;
/// `systemd-run` places it and its descendants in the scope.
pub fn agent_scope_command(
    command: &str,
    args: &[String],
    scope: Option<&SystemdScope>,
    shell: &str,
) -> ScopeCommand {
    let mut argv = vec!["-c".to_owned()];
    match scope {
        None => {
            argv.push(LAUNCH_SCRIPT.to_owned());
            argv.push("t3-agent".to_owned());
        }
        Some(scope) => {
            argv.push(SCOPED_LAUNCH_SCRIPT.to_owned());
            argv.push("t3-agent".to_owned());
            argv.push(scope.runtime_dir.clone());
            argv.push(scope.systemd_run.clone());
            argv.extend(["--user", "--scope", "--quiet"].map(str::to_owned));
            argv.push(format!("--slice={}", scope.slice));
            argv.push(format!("--unit={}", scope.unit));
            argv.extend(scope.options.iter().cloned());
            argv.push("--".to_owned());
        }
    }
    argv.push(command.to_owned());
    argv.extend(args.iter().cloned());
    ScopeCommand {
        command: shell.to_owned(),
        args: argv,
        unit: None,
    }
}

/// What a launch asks of the scope.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScopeTarget {
    /// Names the unit: `t3code-<name>-<8 hex>.scope`, such as `claude`, `codex`, `acp`.
    pub name: &'static str,
    /// The thread whose turn fails as "out of memory" when this scope is OOM-killed.
    pub thread_id: Option<String>,
    /// Terminals may survive restarts; agents stay eligible for orphan cleanup.
    pub survives_restart: bool,
    /// A process several threads share (Codex's app-server): it keeps running after a tool's
    /// OOM kill where systemd supports it.
    pub shared: bool,
}

impl ScopeTarget {
    /// One thread's own agent.
    pub fn thread(name: &'static str, thread_id: impl Into<String>) -> Self {
        Self {
            name,
            thread_id: Some(thread_id.into()),
            ..Self::default()
        }
    }

    /// A process that serves several threads.
    pub fn shared(name: &'static str) -> Self {
        Self {
            name,
            shared: true,
            ..Self::default()
        }
    }
}

/// A launch spec after [`AgentScope::wrap_spec`], with the scope it runs in.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ScopedLaunch {
    pub spec: LaunchSpec,
    pub unit: Option<String>,
}

impl From<LaunchSpec> for ScopedLaunch {
    fn from(spec: LaunchSpec) -> Self {
        Self { spec, unit: None }
    }
}

/// One finished command.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RunOutput {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/// What the scope reads and runs on the host; tests give a fake one.
pub trait SystemHost: Send + Sync {
    /// Runs a command to its end; `None` when it cannot start or misses `timeout`.
    fn run(
        &self,
        program: String,
        args: Vec<String>,
        timeout: Duration,
    ) -> BoxFuture<'_, Option<RunOutput>>;
    /// A file's text; `None` when unreadable.
    fn read_file(&self, path: PathBuf) -> BoxFuture<'_, Option<String>>;
    fn write_file(&self, path: PathBuf, data: &'static str) -> BoxFuture<'_, bool>;
    fn exists(&self, path: PathBuf) -> BoxFuture<'_, bool>;
    /// The executable a command names: a path with a `/` as given, else the first match on
    /// `path`. Relative when the match is.
    fn resolve(&self, command: String, path: Option<OsString>) -> BoxFuture<'_, Option<String>>;
    /// The server's working directory.
    fn cwd(&self) -> Option<PathBuf>;
}

/// The real host. File and `PATH` work runs on the blocking pool.
#[derive(Debug)]
pub struct RealHost;

impl SystemHost for RealHost {
    fn run(
        &self,
        program: String,
        args: Vec<String>,
        timeout: Duration,
    ) -> BoxFuture<'_, Option<RunOutput>> {
        Box::pin(async move {
            let mut command = tokio::process::Command::new(program);
            // An inherited `SYSTEMD_COLORS=1` colors systemd's output even on a pipe, and the
            // parsers read plain text. Agents never start through here: their environment
            // stays as T3 gives it.
            command
                .env("SYSTEMD_COLORS", "0")
                .args(args)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
            let output = tokio::time::timeout(timeout, command.output())
                .await
                .ok()?
                .ok()?;
            Some(RunOutput {
                code: output.status.code(),
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            })
        })
    }

    fn read_file(&self, path: PathBuf) -> BoxFuture<'_, Option<String>> {
        Box::pin(async move {
            tokio::task::spawn_blocking(move || std::fs::read_to_string(path).ok())
                .await
                .ok()
                .flatten()
        })
    }

    fn write_file(&self, path: PathBuf, data: &'static str) -> BoxFuture<'_, bool> {
        Box::pin(async move {
            tokio::task::spawn_blocking(move || std::fs::write(path, data).is_ok())
                .await
                .unwrap_or(false)
        })
    }

    fn exists(&self, path: PathBuf) -> BoxFuture<'_, bool> {
        Box::pin(async move {
            tokio::task::spawn_blocking(move || path.exists())
                .await
                .unwrap_or(false)
        })
    }

    fn resolve(&self, command: String, path: Option<OsString>) -> BoxFuture<'_, Option<String>> {
        Box::pin(async move {
            tokio::task::spawn_blocking(move || resolve_command(&command, path.as_deref()))
                .await
                .ok()
                .flatten()
        })
    }

    fn cwd(&self) -> Option<PathBuf> {
        std::env::current_dir().ok()
    }
}

/// A `PATH` search as `resolveCommandPath` does it on Linux: a command with a `/` names a file;
/// otherwise each `PATH` entry in order. Only an executable regular file matches.
pub fn resolve_command(command: &str, path: Option<&std::ffi::OsStr>) -> Option<String> {
    if command.is_empty() {
        return None;
    }
    if command.contains('/') {
        return is_executable(Path::new(command)).then(|| command.to_owned());
    }
    std::env::split_paths(path?)
        .map(|dir| dir.join(command))
        .find(|candidate| is_executable(candidate))
        .map(|found| found.to_string_lossy().into_owned())
}

fn is_executable(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        metadata.is_file()
    }
}

/// What `systemctl show` and the scope's cgroup say about a scope.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct ScopeState {
    load_state: String,
    active_state: String,
    result: String,
    oom_policy: String,
    oom_kills: Option<u64>,
    populated: Option<bool>,
}

#[derive(Debug, PartialEq, Eq)]
enum ScopeStatus {
    OomKilled,
    Gone,
    Running,
    Stopping,
}

/// Pipes can close before systemd records the OOM kill; stopping, empty or OOM-counted scopes
/// stay pending.
fn classify(state: &ScopeState) -> ScopeStatus {
    if state.result == "oom-kill" {
        return ScopeStatus::OomKilled;
    }
    if state.load_state != "loaded"
        || state.active_state == "inactive"
        || state.active_state == "failed"
    {
        return ScopeStatus::Gone;
    }
    if state.active_state == "deactivating"
        || state.oom_kills.unwrap_or(0) > 0
        || state.populated == Some(false)
    {
        return ScopeStatus::Stopping;
    }
    ScopeStatus::Running
}

fn key_value<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    text.lines().find_map(|line| {
        let (name, value) = line.split_once('=')?;
        (!name.is_empty() && name == key).then(|| value.trim())
    })
}

/// A `<key> <number>` line of a cgroup file such as `memory.events`.
fn cgroup_counter(text: &str, key: &str) -> Option<u64> {
    text.lines().find_map(|line| {
        let value = line.strip_prefix(key)?.strip_prefix(' ')?;
        if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        value.parse().ok()
    })
}

fn cgroup_file(control_group: &str, file: &str) -> PathBuf {
    Path::new("/sys/fs/cgroup")
        .join(control_group.trim_start_matches('/'))
        .join(file)
}

/// The version `systemd-run --version` prints on its first line: `systemd 259 (259.9-1)`.
/// systemd wraps `systemd 259` in color codes when `SYSTEMD_COLORS` asks for them, even on a
/// pipe; they are skipped.
fn systemd_version(text: &str) -> Option<u32> {
    let first = without_ansi_escapes(text.lines().next()?);
    let mut words = first.split_whitespace();
    if words.next()? != "systemd" {
        return None;
    }
    words.next()?.parse().ok()
}

/// `text` without ANSI escape sequences: `ESC [ <parameters> <final byte>` (CSI, as colors
/// use) and two-character `ESC <byte>` ones.
fn without_ansi_escapes(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        if chars.next() == Some('[') {
            // Parameter and intermediate bytes, then one final byte in `@`..=`~`.
            for c in chars.by_ref() {
                if ('@'..='~').contains(&c) {
                    break;
                }
            }
        }
    }
    out
}

/// `/proc/meminfo` says the host has swap. Unreadable keeps the throttle, as T3 does.
fn has_swap(meminfo: Option<&str>) -> bool {
    meminfo.is_none_or(|text| {
        !text.lines().any(|line| {
            line.strip_prefix("SwapTotal:")
                .is_some_and(|rest| rest.trim() == "0 kB")
        })
    })
}

/// `MemTotal` in bytes.
fn total_memory(meminfo: Option<&str>) -> Option<u64> {
    let line = meminfo?
        .lines()
        .find_map(|line| line.strip_prefix("MemTotal:"))?;
    let kib: u64 = line.trim().strip_suffix("kB")?.trim().parse().ok()?;
    kib.checked_mul(1024)
}

struct Systemd {
    systemd_run: String,
    systemctl: String,
    runtime_dir: String,
    supports_oom_policy: bool,
    /// Pass [`NO_EXPAND_ENVIRONMENT`], so the agent gets its arguments as given.
    no_expand_environment: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Tracked {
    unit: String,
    oom_killed: bool,
    shared: bool,
}

struct Live {
    host: Arc<dyn SystemHost>,
    host_path: Option<OsString>,
    shell: String,
    owned_slice: String,
    systemd: Option<Systemd>,
    /// Oldest first; a thread moves to the end when it launches again.
    tracked: Mutex<Vec<(String, Tracked)>>,
    /// The RAM total and swap the slice's memory limits came from.
    applied: tokio::sync::Mutex<Option<(u64, bool)>>,
}

/// The agent scope service. The default passes every command through unchanged, as T3's
/// does off Linux.
#[derive(Clone, Default)]
pub struct AgentScope {
    live: Option<Arc<Live>>,
}

impl std::fmt::Debug for AgentScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentScope")
            .field("linux", &self.live.is_some())
            .field(
                "systemd",
                &self.live.as_ref().is_some_and(|l| l.systemd.is_some()),
            )
            .finish()
    }
}

static GLOBAL: OnceLock<AgentScope> = OnceLock::new();

thread_local! {
    /// Set on a blocking-pool thread by [`spawn_blocking`]: only there may
    /// [`AgentScope::wrap_spec_blocking`] wait on the runtime. Tokio offers no public way to
    /// tell a `spawn_blocking` thread from the runtime thread: both have a current handle and
    /// a task id.
    static BLOCKING_THREAD: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// `tokio::task::spawn_blocking` for work that may call [`AgentScope::wrap_spec_blocking`],
/// such as a provider's spawner. Blocking-pool threads only ever run blocking closures, so the
/// mark stays true for the thread.
pub fn spawn_blocking<F, R>(work: F) -> tokio::task::JoinHandle<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    tokio::task::spawn_blocking(move || {
        BLOCKING_THREAD.with(|marked| marked.set(true));
        work()
    })
}

/// Makes `scope` the one [`current`] returns. The first install wins.
pub fn install(scope: AgentScope) {
    let _ = GLOBAL.set(scope);
}

/// The installed scope, or the pass-through.
pub fn current() -> AgentScope {
    GLOBAL.get().cloned().unwrap_or_default()
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl AgentScope {
    /// The server's scope for `state_dir`, from its own environment. Off Linux, the
    /// pass-through. Stops agents a killed server left in this state folder's slice before it
    /// returns: the caller starts recovery after it.
    pub async fn start(state_dir: &Path) -> Self {
        if !cfg!(target_os = "linux") {
            return Self::default();
        }
        Self::start_on(
            Arc::new(RealHost),
            &state_dir.to_string_lossy(),
            std::env::var("XDG_RUNTIME_DIR").ok(),
            std::env::var_os("PATH"),
        )
        .await
    }

    /// [`AgentScope::start`] on a given host, as on Linux.
    pub async fn start_on(
        host: Arc<dyn SystemHost>,
        state_dir: &str,
        runtime_dir: Option<String>,
        host_path: Option<OsString>,
    ) -> Self {
        let anchor = |resolved: String| anchor(host.cwd().as_deref(), resolved);
        // Hosts without /bin/sh (Termux) have an `sh` on PATH.
        let shell = if host.exists(PathBuf::from(DEFAULT_SHELL)).await {
            DEFAULT_SHELL.to_owned()
        } else {
            host.resolve("sh".to_owned(), host_path.clone())
                .await
                .map_or_else(|| DEFAULT_SHELL.to_owned(), anchor)
        };
        let owned_slice = owned_agent_slice(state_dir);
        let mut live = Live {
            host,
            host_path,
            shell,
            owned_slice,
            systemd: None,
            tracked: Mutex::new(Vec::new()),
            applied: tokio::sync::Mutex::new(None),
        };
        live.systemd = live.detect_systemd(runtime_dir).await;
        Self {
            live: Some(Arc::new(live)),
        }
    }

    /// The command to start instead of `command args`. A command that cannot be found is
    /// returned as given, and its spawn fails as before.
    pub async fn wrap(
        &self,
        command: &str,
        args: &[String],
        target: ScopeTarget,
        path: Option<OsString>,
    ) -> ScopeCommand {
        let unchanged = || ScopeCommand {
            command: command.to_owned(),
            args: args.to_vec(),
            unit: None,
        };
        let Some(live) = &self.live else {
            return unchanged();
        };
        let path = path.or_else(|| live.host_path.clone());
        let Some(resolved) = live.host.resolve(command.to_owned(), path).await else {
            return unchanged();
        };
        let Some(systemd) = &live.systemd else {
            return agent_scope_command(&resolved, args, None, &live.shell);
        };
        live.apply_memory_limits(systemd).await;
        let id = conn_support::uuid_v4();
        let unit = format!(
            "t3code-{}-{}.scope",
            target.name,
            id.get(..8).unwrap_or(&id)
        );
        // A continuing shared scope cannot attribute a tool's OOM to one thread; clear the
        // launch thread's previous scope instead.
        let continuing = target.shared && systemd.supports_oom_policy;
        let owned = target.thread_id.is_some() && !continuing;
        if let Some(thread_id) = &target.thread_id {
            live.track(
                systemd,
                thread_id,
                owned.then(|| unit.clone()),
                target.shared,
            )
            .await;
        }
        let mut options: Vec<String> = SCOPE_OPTIONS.iter().map(|o| (*o).to_owned()).collect();
        if systemd.supports_oom_policy {
            options.push(format!(
                "--property=OOMPolicy={}",
                if continuing { "continue" } else { "stop" }
            ));
        }
        // Without an owning thread nothing reads the result: let systemd unload the unit even
        // when it fails.
        if !owned {
            options.push("--collect".to_owned());
        }
        if systemd.no_expand_environment {
            options.push(NO_EXPAND_ENVIRONMENT.to_owned());
        }
        let scope = SystemdScope {
            systemd_run: systemd.systemd_run.clone(),
            slice: if target.survives_restart {
                AGENT_SLICE.to_owned()
            } else {
                live.owned_slice.clone()
            },
            unit: unit.clone(),
            runtime_dir: systemd.runtime_dir.clone(),
            options,
        };
        let resolved = anchor(live.host.cwd().as_deref(), resolved);
        ScopeCommand {
            unit: Some(unit),
            ..agent_scope_command(&resolved, args, Some(&scope), &live.shell)
        }
    }

    /// [`AgentScope::wrap`] for a [`LaunchSpec`]: the command is found on the `PATH` the child
    /// gets.
    pub async fn wrap_spec(&self, spec: LaunchSpec, target: ScopeTarget) -> ScopedLaunch {
        if self.live.is_none() {
            return spec.into();
        }
        let path = child_path(&spec);
        let command = spec.program.to_string_lossy().into_owned();
        let wrapped = self.wrap(&command, &spec.args, target, path).await;
        ScopedLaunch {
            spec: LaunchSpec {
                program: PathBuf::from(wrapped.command),
                args: wrapped.args,
                ..spec
            },
            unit: wrapped.unit,
        }
    }

    /// [`AgentScope::wrap_spec`] from a thread that [`spawn_blocking`] started. Anywhere else
    /// (a task, the runtime thread, an unmarked blocking thread) waiting on the runtime could
    /// panic or stall it: the spec comes back unwrapped, with a warning, and the agent starts
    /// without a scope.
    pub fn wrap_spec_blocking(&self, spec: LaunchSpec, target: ScopeTarget) -> ScopedLaunch {
        if self.live.is_none() {
            return spec.into();
        }
        let handle = match tokio::runtime::Handle::try_current() {
            Ok(handle) if BLOCKING_THREAD.with(std::cell::Cell::get) => handle,
            _ => {
                eprintln!(
                    "agent scope: {} starts without a scope: its launch was not on a blocking thread",
                    spec.program.display()
                );
                return spec.into();
            }
        };
        handle.block_on(self.wrap_spec(spec, target))
    }

    /// The thread's newest scope was killed for memory. Waits up to two seconds for a stopping
    /// scope to settle. Stays true until [`AgentScope::clear`] or the thread's next launch.
    pub async fn oom_killed(&self, thread_id: &str) -> bool {
        let Some(live) = &self.live else {
            return false;
        };
        let Some(tracked) = live.tracked(thread_id) else {
            return false;
        };
        if tracked.oom_killed {
            return true;
        }
        let Some(systemd) = &live.systemd else {
            return false;
        };
        for _ in 0..STOPPING_POLL_ATTEMPTS {
            let Some(state) = live.read_scope(systemd, &tracked.unit).await else {
                return false;
            };
            match classify(&state) {
                ScopeStatus::Running => return false,
                ScopeStatus::Stopping => {
                    tokio::time::sleep(STOPPING_POLL_INTERVAL).await;
                }
                status => {
                    live.forget(&tracked.unit);
                    if status == ScopeStatus::Gone {
                        return false;
                    }
                    eprintln!(
                        "agent scope: Agent scope was killed: out of memory (thread {thread_id}, unit {})",
                        tracked.unit
                    );
                    let mut all = lock(&live.tracked);
                    if let Some((_, entry)) = all
                        .iter_mut()
                        .find(|(t, entry)| t == thread_id && entry.unit == tracked.unit)
                    {
                        entry.oom_killed = true;
                    }
                    return true;
                }
            }
        }
        false
    }

    /// Reaps what an exited agent left in its scope (`setsid` daemons outside its process
    /// group). Leaves a scope systemd is about to mark OOM-killed alone.
    pub async fn stop(&self, unit: &str) {
        if !unit.starts_with("t3code-") || !unit.ends_with(".scope") {
            return;
        }
        let Some(live) = &self.live else { return };
        let Some(systemd) = &live.systemd else { return };
        let Some(state) = live.read_scope(systemd, unit).await else {
            return;
        };
        if state.load_state != "loaded"
            || state.active_state != "active"
            || state.result == "oom-kill"
            || state.populated == Some(false)
        {
            return;
        }
        // The kernel counts OOM kills before it signals the victim. Let OOMPolicy record the
        // result before a manual stop can overwrite it; an unreadable counter cannot rule out
        // that race. Older managers need the stop, and a continuing shared scope records no
        // OOM result.
        if systemd.supports_oom_policy
            && state.oom_policy != "continue"
            && state.oom_kills.is_none_or(|kills| kills > 0)
        {
            return;
        }
        let stopped = live
            .run(&systemd.systemctl, &["--user", "stop", "--no-block", unit])
            .await;
        if stopped.as_ref().is_none_or(|out| out.code != Some(0)) {
            eprintln!(
                "agent scope: Could not stop an exited agent's scope {unit} (exit {:?})",
                stopped.and_then(|out| out.code)
            );
        }
    }

    /// SIGKILLs every process in the thread's own scope, which works even while the kernel
    /// throttles them. Shared scopes serve other threads and are never killed here.
    pub async fn kill(&self, thread_id: &str) -> bool {
        let Some(live) = &self.live else {
            return false;
        };
        let Some(tracked) = live.tracked(thread_id) else {
            return false;
        };
        if tracked.shared {
            return false;
        }
        let Some(systemd) = &live.systemd else {
            return false;
        };
        let Some(shown) = live
            .run(
                &systemd.systemctl,
                &[
                    "--user",
                    "show",
                    &tracked.unit,
                    "--property=ActiveState,ControlGroup",
                ],
            )
            .await
            .filter(|out| out.code == Some(0))
        else {
            return false;
        };
        if key_value(&shown.stdout, "ActiveState") != Some("active") {
            return false;
        }
        let control_group = key_value(&shown.stdout, "ControlGroup").unwrap_or_default();
        // cgroup.kill (Linux 5.14+) kills the whole tree at once; systemd's kill is the
        // fallback.
        if !control_group.is_empty()
            && live
                .host
                .write_file(cgroup_file(control_group, "cgroup.kill"), "1")
                .await
        {
            return true;
        }
        live.run(
            &systemd.systemctl,
            &["--user", "kill", "--signal=SIGKILL", &tracked.unit],
        )
        .await
        .is_some_and(|out| out.code == Some(0))
    }

    /// Forgets the thread's scope. Called before a provider session opens, so a scope answers
    /// only for the session that launched it.
    pub async fn clear(&self, thread_id: &str) {
        let Some(live) = &self.live else { return };
        if live.tracked(thread_id).is_none() {
            return;
        }
        if let Some(systemd) = &live.systemd {
            live.track(systemd, thread_id, None, false).await;
        }
    }
}

/// The `PATH` a child of `spec` gets: its own setting, else the login shell's, else the
/// server's.
fn child_path(spec: &LaunchSpec) -> Option<OsString> {
    if let Some((_, value)) = spec.env_set.iter().rev().find(|(key, _)| key == "PATH") {
        return Some(value.into());
    }
    if spec.env_remove.iter().any(|key| key == "PATH") {
        return None;
    }
    conn_support::login_env::var_os("PATH")
}

/// systemd-run does not search the caller's cwd: anchor a relative path to it. `..` stays as
/// spelled, since collapsing it would skip a symlinked parent.
fn anchor(cwd: Option<&Path>, resolved: String) -> String {
    if resolved.starts_with('/') {
        return resolved;
    }
    match cwd {
        Some(cwd) => format!("{}/{resolved}", cwd.to_string_lossy()),
        None => resolved,
    }
}

impl Live {
    async fn run(&self, program: &str, args: &[&str]) -> Option<RunOutput> {
        self.host
            .run(
                program.to_owned(),
                args.iter().map(|a| (*a).to_owned()).collect(),
                RUN_TIMEOUT,
            )
            .await
    }

    async fn read_cgroup_file(&self, control_group: &str, file: &str) -> String {
        self.host
            .read_file(cgroup_file(control_group, file))
            .await
            .unwrap_or_default()
    }

    fn tracked(&self, thread_id: &str) -> Option<Tracked> {
        lock(&self.tracked)
            .iter()
            .find(|(t, _)| t == thread_id)
            .map(|(_, tracked)| tracked.clone())
    }

    async fn detect_systemd(&self, runtime_dir: Option<String>) -> Option<Systemd> {
        let Some(runtime_dir) = runtime_dir.filter(|dir| !dir.is_empty()) else {
            eprintln!("agent scope: Agent scopes are off: XDG_RUNTIME_DIR is not set");
            return None;
        };
        let systemd_run = self
            .host
            .resolve("systemd-run".to_owned(), self.host_path.clone())
            .await;
        let systemctl = self
            .host
            .resolve("systemctl".to_owned(), self.host_path.clone())
            .await;
        let (Some(systemd_run), Some(systemctl)) = (systemd_run, systemctl) else {
            eprintln!("agent scope: Agent scopes are off: systemd-run or systemctl not found");
            return None;
        };
        self.stop_leftover_agents(&systemctl).await;
        // Scopes take OOMPolicy from systemd 253; older managers still get scopes.
        let mut with_policy: Vec<&str> = SCOPE_OPTIONS.to_vec();
        with_policy.push("--property=OOMPolicy=stop");
        let supports_oom_policy = self.probe(&systemd_run, &with_policy).await;
        if !supports_oom_policy && !self.probe(&systemd_run, SCOPE_OPTIONS).await {
            eprintln!("agent scope: Agent scopes are off: no systemd user manager");
            return None;
        }
        // T3 leaves expansion on, so a `${X}`, `$$` or `$X` in a user's arguments changes on
        // systemd 254 and later. Older systemd neither expands nor knows the option.
        let version = self
            .run(&systemd_run, &["--version"])
            .await
            .and_then(|out| systemd_version(&out.stdout));
        let no_expand_environment = version.is_some_and(|v| v >= EXPAND_ENVIRONMENT_SINCE);
        let systemd = Systemd {
            systemd_run,
            systemctl,
            runtime_dir,
            supports_oom_policy,
            no_expand_environment,
        };
        self.apply_memory_limits(&systemd).await;
        self.set_properties(&systemd, AGENTS_PARENT_SLICE, AGENTS_PARENT_PROPERTIES)
            .await;
        let limits = *self.applied.lock().await;
        eprintln!(
            "agent scope: Agent scopes are on (slice {AGENT_SLICE}, limits {}, oomPolicy {supports_oom_policy}, systemd {})",
            limits.map_or_else(
                || "not set".to_owned(),
                |(total, swap)| memory_properties(total, swap).join(" ")
            ),
            version.map_or_else(|| "unknown".to_owned(), |v| v.to_string()),
        );
        Some(systemd)
    }

    async fn probe(&self, systemd_run: &str, options: &[&str]) -> bool {
        let slice = format!("--slice={AGENT_SLICE}");
        let mut args = vec!["--user", "--scope", "--quiet", "--collect", &slice];
        args.extend_from_slice(options);
        args.extend(["--", "true"]);
        self.run(systemd_run, &args)
            .await
            .is_some_and(|out| out.code == Some(0))
    }

    /// Old agents keep their scopes when the server is killed, and the restarted server resumes
    /// their sessions. Stop them first, so two copies of one session never work in the same
    /// worktree. (T3 skips this while another live server shares the home; the state folder's
    /// ownership lock rules that out here.)
    async fn stop_leftover_agents(&self, systemctl: &str) {
        let Some(shown) = self
            .run(
                systemctl,
                &[
                    "--user",
                    "show",
                    &self.owned_slice,
                    "--property=ActiveState,ControlGroup",
                ],
            )
            .await
        else {
            return;
        };
        if key_value(&shown.stdout, "ActiveState") != Some("active") {
            return;
        }
        let control_group = key_value(&shown.stdout, "ControlGroup").unwrap_or_default();
        let events = if control_group.is_empty() {
            String::new()
        } else {
            self.read_cgroup_file(control_group, "cgroup.events").await
        };
        if cgroup_counter(&events, "populated") == Some(0) {
            return;
        }
        eprintln!(
            "agent scope: Stopping agents left by a previous server ({})",
            self.owned_slice
        );
        let stopped = self
            .host
            .run(
                systemctl.to_owned(),
                vec!["--user".into(), "stop".into(), self.owned_slice.clone()],
                STOP_LEFTOVERS_TIMEOUT,
            )
            .await;
        if stopped.as_ref().is_none_or(|out| out.code != Some(0)) {
            eprintln!(
                "agent scope: Could not stop agents left by a previous server ({}): {}",
                self.owned_slice,
                stopped.map(|out| out.stderr).unwrap_or_default().trim()
            );
        }
    }

    async fn set_properties(&self, systemd: &Systemd, slice: &str, properties: &[&str]) -> bool {
        let mut args = vec!["--user", "set-property", "--runtime", slice];
        args.extend_from_slice(properties);
        let result = self.run(&systemd.systemctl, &args).await;
        if result.as_ref().is_some_and(|out| out.code == Some(0)) {
            return true;
        }
        eprintln!(
            "agent scope: Could not set resource limits on an agents slice ({slice}, {properties:?}): {}",
            result.map(|out| out.stderr).unwrap_or_default().trim()
        );
        false
    }

    /// VMs and containers can resize RAM live, so each launch re-checks the total the limits
    /// came from. A failed update is retried by the next launch.
    async fn apply_memory_limits(&self, systemd: &Systemd) {
        let mut applied = self.applied.lock().await;
        let meminfo = self.host.read_file(PathBuf::from("/proc/meminfo")).await;
        let Some(total) = total_memory(meminfo.as_deref()) else {
            return;
        };
        let swap = has_swap(meminfo.as_deref());
        if *applied == Some((total, swap)) {
            return;
        }
        let properties = memory_properties(total, swap);
        let refs: Vec<&str> = properties.iter().map(String::as_str).collect();
        if !self.set_properties(systemd, AGENT_SLICE, &refs).await {
            return;
        }
        if let Some((previous, _)) = *applied {
            eprintln!(
                "agent scope: Agent memory limits follow a memory change ({previous} -> {total}): {}",
                properties.join(" ")
            );
        }
        *applied = Some((total, swap));
    }

    async fn read_scope(&self, systemd: &Systemd, unit: &str) -> Option<ScopeState> {
        let shown = self
            .run(
                &systemd.systemctl,
                &[
                    "--user",
                    "show",
                    unit,
                    "--property=LoadState,ActiveState,Result,OOMPolicy,ControlGroup",
                ],
            )
            .await
            .filter(|out| out.code == Some(0))?;
        let value = |key| key_value(&shown.stdout, key).unwrap_or_default().to_owned();
        let control_group = value("ControlGroup");
        let (memory_events, cgroup_events) = if control_group.is_empty() {
            (String::new(), String::new())
        } else {
            (
                self.read_cgroup_file(&control_group, "memory.events").await,
                self.read_cgroup_file(&control_group, "cgroup.events").await,
            )
        };
        Some(ScopeState {
            load_state: value("LoadState"),
            active_state: value("ActiveState"),
            result: value("Result"),
            oom_policy: value("OOMPolicy"),
            oom_kills: cgroup_counter(&memory_events, "oom_kill"),
            populated: cgroup_counter(&cgroup_events, "populated").map(|p| p == 1),
        })
    }

    /// Resets a failed scope so systemd unloads it, in the background.
    fn forget(self: &Arc<Self>, unit: &str) {
        let Some(_) = &self.systemd else { return };
        let (live, unit) = (self.clone(), unit.to_owned());
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move { live.clear_failed(&unit).await });
        }
    }

    async fn clear_failed(&self, unit: &str) {
        let Some(systemd) = &self.systemd else { return };
        for _ in 0..CLEAR_FAILED_ATTEMPTS {
            let Some(state) = self.read_scope(systemd, unit).await else {
                return;
            };
            if state.active_state == "failed" {
                let _ = self
                    .run(&systemd.systemctl, &["--user", "reset-failed", unit])
                    .await;
                return;
            }
            if state.active_state != "deactivating" {
                return;
            }
            tokio::time::sleep(CLEAR_FAILED_INTERVAL).await;
        }
    }

    async fn track(
        self: &Arc<Self>,
        systemd: &Systemd,
        thread_id: &str,
        unit: Option<String>,
        shared: bool,
    ) {
        let previous = {
            let mut all = lock(&self.tracked);
            let previous = all
                .iter()
                .position(|(t, _)| t == thread_id)
                .map(|at| all.remove(at).1);
            if let Some(unit) = unit {
                all.push((
                    thread_id.to_owned(),
                    Tracked {
                        unit,
                        oom_killed: false,
                        shared,
                    },
                ));
            }
            previous
        };
        if let Some(previous) = previous {
            self.forget(&previous.unit);
        }
        if lock(&self.tracked).len() > MAX_TRACKED_THREADS {
            self.evict_oldest(systemd).await;
        }
    }

    /// Brings the list back to [`MAX_TRACKED_THREADS`]: drops the oldest thread whose scope has
    /// ended. Running scopes move to the end, and the scan goes on until one entry goes or every
    /// entry was checked once. A scope whose probe failed cannot be proven live: it goes when
    /// no ended one is found, and after [`MAX_FAILED_PROBES`] failed probes the scan stops
    /// there, so a hung manager costs at most that many timeouts. Only when every scope is
    /// proven running does the list stay over the bound: each one is a real agent.
    async fn evict_oldest(self: &Arc<Self>, systemd: &Systemd) {
        let checks = lock(&self.tracked).len();
        let mut unproven: Option<(String, Tracked)> = None;
        let mut failed_probes = 0;
        for _ in 0..checks {
            let oldest = {
                let all = lock(&self.tracked);
                if all.len() <= MAX_TRACKED_THREADS {
                    return;
                }
                all.first().cloned()
            };
            let Some((thread_id, tracked)) = oldest else {
                return;
            };
            let state = self.read_scope(systemd, &tracked.unit).await;
            match state.as_ref().map(classify) {
                Some(ScopeStatus::Running | ScopeStatus::Stopping) => {
                    self.move_to_end(&thread_id, &tracked);
                }
                Some(ScopeStatus::Gone | ScopeStatus::OomKilled) => {
                    self.untrack(&thread_id, &tracked);
                    return;
                }
                None => {
                    self.move_to_end(&thread_id, &tracked);
                    unproven.get_or_insert((thread_id, tracked));
                    failed_probes += 1;
                    if failed_probes >= MAX_FAILED_PROBES {
                        break;
                    }
                }
            }
        }
        if let Some((thread_id, tracked)) = unproven {
            self.untrack(&thread_id, &tracked);
        }
    }

    /// Moves an entry to the end of the list, if it is still there unchanged.
    fn move_to_end(&self, thread_id: &str, tracked: &Tracked) {
        let mut all = lock(&self.tracked);
        if let Some(at) = all
            .iter()
            .position(|(t, entry)| t == thread_id && entry == tracked)
        {
            let entry = all.remove(at);
            all.push(entry);
        }
    }

    /// Drops an entry, if it is still there unchanged, and lets systemd unload its scope.
    fn untrack(self: &Arc<Self>, thread_id: &str, tracked: &Tracked) {
        let removed = {
            let mut all = lock(&self.tracked);
            all.iter()
                .position(|(t, entry)| t == thread_id && entry == tracked)
                .map(|at| all.remove(at))
        };
        if removed.is_some() {
            self.forget(&tracked.unit);
        }
    }
}

#[cfg(test)]
#[path = "agent_scope_tests.rs"]
mod tests;
