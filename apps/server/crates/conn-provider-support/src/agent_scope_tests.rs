//! T3's `agentScope.test.ts` and `AgentScope.test.ts`, on a fake systemd.

use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use conn_provider::BoxFuture;

use super::*;

const GIB_KB: u64 = 1024 * 1024;

#[derive(Clone, Default)]
struct FakeUnit {
    active_state: String,
    result: String,
    oom_policy: String,
    control_group: String,
}

#[derive(Default)]
struct FakeState {
    units: HashMap<String, FakeUnit>,
    calls: Vec<Vec<String>>,
    failing_verbs: HashSet<String>,
    /// `show` reports a unit it does not know as running, as a scope that just started.
    unknown_units_run: bool,
    /// Files under the fake `/sys/fs/cgroup`, keyed by their real path.
    files: HashMap<PathBuf, String>,
    mem_total_kb: u64,
    swap_kb: u64,
}

struct Fake {
    state: Mutex<FakeState>,
    oom_policy: bool,
    no_manager: bool,
    no_bin_sh: bool,
    no_systemd: bool,
    /// What `systemd-run --version` prints.
    version: &'static str,
}

const SYSTEMD_259: &str = "systemd 259 (259.9-0ubuntu0.1)\n+PAM +AUDIT +SELINUX\n";
/// What systemd 259 prints with `SYSTEMD_COLORS=1`, even on a pipe (recorded on Ubuntu).
const SYSTEMD_259_COLORED: &str =
    "\u{1b}[0;1;39msystemd 259\u{1b}[0m (259.9-0ubuntu0.1)\n+PAM +AUDIT +SELINUX\n";

impl Fake {
    fn new() -> Self {
        Self {
            state: Mutex::new(FakeState {
                mem_total_kb: 16 * GIB_KB,
                swap_kb: 2 * GIB_KB,
                ..FakeState::default()
            }),
            oom_policy: true,
            no_manager: false,
            no_bin_sh: false,
            no_systemd: false,
            version: SYSTEMD_259,
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, FakeState> {
        lock(&self.state)
    }

    fn set_unit(&self, unit: &str, active: &str, result: &str) {
        self.state().units.insert(
            unit.to_owned(),
            FakeUnit {
                active_state: active.into(),
                result: result.into(),
                ..FakeUnit::default()
            },
        );
    }

    /// An active scope as systemd and the kernel report it, with the agent itself gone.
    fn exited_agent(&self, unit: &str, populated: bool, oom_kills: Option<u64>, policy: &str) {
        let control_group = format!("/{unit}");
        let mut state = self.state();
        state.files.insert(
            cgroup_file(&control_group, "cgroup.events"),
            format!("populated {}\nfrozen 0\n", u8::from(populated)),
        );
        if let Some(kills) = oom_kills {
            state.files.insert(
                cgroup_file(&control_group, "memory.events"),
                format!("low 0\nhigh 0\nmax 0\noom {kills}\noom_kill {kills}\noom_group_kill 0\n"),
            );
        }
        state.units.insert(
            unit.to_owned(),
            FakeUnit {
                active_state: "active".into(),
                result: "success".into(),
                oom_policy: policy.into(),
                control_group,
            },
        );
    }

    fn calls_with_verb(&self, verb: &str) -> Vec<Vec<String>> {
        self.state()
            .calls
            .iter()
            .filter(|args| args.get(1).map(String::as_str) == Some(verb))
            .cloned()
            .collect()
    }
}

fn output(stdout: impl Into<String>, code: i32) -> Option<RunOutput> {
    Some(RunOutput {
        code: Some(code),
        stdout: stdout.into(),
        stderr: String::new(),
    })
}

impl SystemHost for Fake {
    fn run(
        &self,
        _program: String,
        args: Vec<String>,
        _timeout: Duration,
    ) -> BoxFuture<'_, Option<RunOutput>> {
        Box::pin(async move {
            let mut state = self.state();
            state.calls.push(args.clone());
            if args == ["--version"] {
                return output(self.version, 0);
            }
            if args.first().map(String::as_str) == Some("--user")
                && args.get(1).map(String::as_str) == Some("--scope")
            {
                // A probe.
                if self.no_manager
                    || (!self.oom_policy
                        && args.iter().any(|a| a.starts_with("--property=OOMPolicy=")))
                {
                    return output("", 1);
                }
                return output("", 0);
            }
            let verb = args.get(1).cloned().unwrap_or_default();
            let unit = args.get(2).cloned().unwrap_or_default();
            if state.failing_verbs.contains(&verb) {
                return output("", 1);
            }
            if verb == "reset-failed" {
                state.units.remove(&unit);
            }
            if verb != "show" {
                return output("", 0);
            }
            match state.units.get(&unit) {
                None if state.unknown_units_run => {
                    output("LoadState=loaded\nActiveState=active\nResult=success\n", 0)
                }
                None => output(
                    "LoadState=not-found\nActiveState=inactive\nResult=success\n",
                    0,
                ),
                Some(u) => output(
                    format!(
                        "LoadState=loaded\nActiveState={}\nResult={}\nOOMPolicy={}\nControlGroup={}\n",
                        u.active_state, u.result, u.oom_policy, u.control_group
                    ),
                    0,
                ),
            }
        })
    }

    fn read_file(&self, path: PathBuf) -> BoxFuture<'_, Option<String>> {
        Box::pin(async move {
            let state = self.state();
            if path == Path::new("/proc/meminfo") {
                return Some(format!(
                    "MemTotal:       {} kB\nSwapTotal:      {} kB\n",
                    state.mem_total_kb, state.swap_kb
                ));
            }
            state.files.get(&path).cloned()
        })
    }

    fn write_file(&self, path: PathBuf, data: &'static str) -> BoxFuture<'_, bool> {
        Box::pin(async move {
            let mut state = self.state();
            let known_group = path
                .parent()
                .is_some_and(|dir| state.files.keys().any(|f| f.parent() == Some(dir)));
            if known_group {
                state.files.insert(path, data.to_owned());
            }
            known_group
        })
    }

    fn exists(&self, path: PathBuf) -> BoxFuture<'_, bool> {
        Box::pin(async move { !(self.no_bin_sh && path == Path::new("/bin/sh")) })
    }

    fn resolve(&self, command: String, _path: Option<OsString>) -> BoxFuture<'_, Option<String>> {
        Box::pin(async move {
            match command.as_str() {
                "systemd-run" | "systemctl" if self.no_systemd => None,
                "missing" => None,
                "sh" => Some("bin/sh".to_owned()),
                c if c.contains('/') => Some(c.to_owned()),
                c => Some(format!("/fake/bin/{c}")),
            }
        })
    }

    fn cwd(&self) -> Option<PathBuf> {
        Some(PathBuf::from("/work"))
    }
}

async fn scope_on(fake: &Arc<Fake>, runtime_dir: Option<&str>) -> AgentScope {
    AgentScope::start_on(
        fake.clone(),
        "/state",
        runtime_dir.map(str::to_owned),
        Some("/fake/bin".into()),
    )
    .await
}

async fn started(fake: Fake) -> (Arc<Fake>, AgentScope) {
    let fake = Arc::new(fake);
    let scope = scope_on(&fake, Some("/run/user/1")).await;
    (fake, scope)
}

fn flag<'a>(launch: &'a ScopeCommand, name: &str) -> &'a str {
    launch
        .args
        .iter()
        .find_map(|arg| arg.strip_prefix(name))
        .unwrap_or_default()
}

fn unit_of(launch: &ScopeCommand) -> String {
    flag(launch, "--unit=").to_owned()
}

async fn agent(scope: &AgentScope, thread: &str) -> ScopeCommand {
    scope
        .wrap("agent", &[], ScopeTarget::thread("t", thread), None)
        .await
}

async fn codex(scope: &AgentScope) -> ScopeCommand {
    scope
        .wrap(
            "agent",
            &["app-server".to_owned()],
            ScopeTarget::shared("codex"),
            None,
        )
        .await
}

#[test]
fn owned_slice_matches_t3() {
    // node -e 'crypto.createHash("sha256").update("/state").digest("hex").slice(0,12)'
    let hash = conn_support::hex::hex(&conn_support::hmac::sha256(b"/state"));
    assert_eq!(
        owned_agent_slice("/state"),
        format!("app-t3code-agents-{}.slice", &hash[..12])
    );
    assert_eq!(
        owned_agent_slice("/state").len(),
        "app-t3code-agents-.slice".len() + 12
    );
}

#[test]
fn memory_limits_follow_t3() {
    const GIB: u64 = super::GIB;
    assert_eq!(
        memory_properties(16 * GIB, true),
        [
            format!("MemoryHigh={}", 10 * GIB),
            format!("MemoryMax={}", 12 * GIB)
        ]
    );
    assert_eq!(
        memory_properties(22 * GIB, true),
        [
            format!("MemoryHigh={}", 16 * GIB),
            format!("MemoryMax={}", 18 * GIB)
        ]
    );
    // Without swap, MemoryHigh only throttles; MemoryMax must OOM-kill the runaway.
    assert_eq!(
        memory_properties(18 * GIB, false),
        [
            "MemoryHigh=infinity".to_owned(),
            format!("MemoryMax={}", 14 * GIB)
        ]
    );
    // A small host: at least half and three quarters go to agents (an 8 GiB container).
    assert_eq!(
        memory_properties(8 * GIB, true),
        [
            format!("MemoryHigh={}", 4 * GIB),
            format!("MemoryMax={}", 6 * GIB)
        ]
    );
}

#[test]
fn reads_meminfo_and_cgroup_files() {
    let meminfo = "MemTotal:        8388608 kB\nSwapTotal:             0 kB\n";
    assert_eq!(total_memory(Some(meminfo)), Some(8 * super::GIB));
    assert!(!has_swap(Some(meminfo)));
    assert!(has_swap(Some("SwapTotal:     1024 kB\n")));
    assert!(has_swap(None), "an unreadable meminfo keeps the throttle");
    assert_eq!(total_memory(Some("MemTotal: lots\n")), None);
    let events = "low 0\noom 2\noom_kill 1\noom_group_kill 0\n";
    assert_eq!(cgroup_counter(events, "oom_kill"), Some(1));
    assert_eq!(cgroup_counter(events, "oom"), Some(2));
    assert_eq!(cgroup_counter("populated x\n", "populated"), None);
    assert_eq!(
        key_value("A=1\nActiveState= active \n", "ActiveState"),
        Some("active")
    );
}

#[test]
fn builds_t3s_launch_commands() {
    let plain = agent_scope_command("/bin/agent", &["a b".to_owned()], None, "/bin/sh");
    assert_eq!(plain.command, "/bin/sh");
    assert_eq!(
        plain.args,
        [
            "-c",
            "{ echo 300 >/proc/self/oom_score_adj; } 2>/dev/null\nexec \"$@\"",
            "t3-agent",
            "/bin/agent",
            "a b"
        ]
    );
    let scope = SystemdScope {
        systemd_run: "/usr/bin/systemd-run".into(),
        slice: "s.slice".into(),
        unit: "t3code-x-12345678.scope".into(),
        runtime_dir: "/run/user/1".into(),
        options: vec!["--property=TimeoutStopSec=10s".into()],
    };
    let scoped = agent_scope_command("/bin/agent", &["x".to_owned()], Some(&scope), "/bin/sh");
    assert_eq!(
        scoped.args,
        [
            "-c",
            "{ echo 300 >/proc/self/oom_score_adj; } 2>/dev/null\n: \"${XDG_RUNTIME_DIR:=$1}\"\nexport XDG_RUNTIME_DIR\nshift\nexec \"$@\"",
            "t3-agent",
            "/run/user/1",
            "/usr/bin/systemd-run",
            "--user",
            "--scope",
            "--quiet",
            "--slice=s.slice",
            "--unit=t3code-x-12345678.scope",
            "--property=TimeoutStopSec=10s",
            "--",
            "/bin/agent",
            "x"
        ]
    );
    assert_eq!(
        RAISE_OOM_SCORE_LINE,
        format!("{{ echo {AGENT_OOM_SCORE_ADJ} >/proc/self/oom_score_adj; }} 2>/dev/null")
    );
}

/// T3's `AgentScope.test.ts`: the launch raises the OOM score and execs the command with its
/// arguments in the same process.
#[cfg(target_os = "linux")]
#[test]
fn the_launch_script_raises_the_oom_score_and_execs_in_place() {
    let launch = agent_scope_command(
        "/bin/sh",
        &[
            "-c".into(),
            "printf '%s\\n' \"$$\" \"$(cat /proc/self/oom_score_adj)\" \"$@\"".into(),
            "agent".into(),
            "a b".into(),
            "$HOME".into(),
        ],
        None,
        "/bin/sh",
    );
    let child = std::process::Command::new(&launch.command)
        .args(&launch.args)
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let pid = child.id();
    let out = child.wait_with_output().unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    let lines: Vec<&str> = text.trim_end().split('\n').collect();
    assert_eq!(lines[0], pid.to_string(), "exec keeps the pid");
    // A process may raise its own score without privileges.
    assert_eq!(lines[1], AGENT_OOM_SCORE_ADJ.to_string());
    assert_eq!(&lines[2..], ["a b", "$HOME"]);
}

#[tokio::test(flavor = "current_thread")]
async fn passes_commands_through_by_default() {
    let scope = AgentScope::default();
    let launch = scope
        .wrap(
            "claude",
            &["-p".to_owned()],
            ScopeTarget::thread("claude", "a"),
            None,
        )
        .await;
    assert_eq!(
        launch,
        ScopeCommand {
            command: "claude".into(),
            args: vec!["-p".into()],
            unit: None
        }
    );
    assert!(!scope.oom_killed("a").await);
    assert!(!scope.kill("a").await);
    let spec = LaunchSpec {
        program: "codex".into(),
        ..LaunchSpec::default()
    };
    assert_eq!(
        scope
            .wrap_spec(spec.clone(), ScopeTarget::shared("codex"))
            .await,
        spec.into()
    );
}

#[tokio::test(flavor = "current_thread")]
async fn without_xdg_runtime_dir_agents_start_unscoped_with_a_raised_score() {
    let fake = Arc::new(Fake::new());
    let scope = scope_on(&fake, None).await;
    let launch = agent(&scope, "a").await;
    assert_eq!(launch.command, "/bin/sh");
    assert_eq!(&launch.args[..3], ["-c", LAUNCH_SCRIPT, "t3-agent"]);
    assert_eq!(&launch.args[3..], ["/fake/bin/agent"]);
    assert_eq!(launch.unit, None);
    assert!(fake.state().calls.is_empty(), "no systemd is asked");
}

#[tokio::test(flavor = "current_thread")]
async fn without_systemd_run_or_a_user_manager_agents_start_unscoped() {
    let mut no_systemd = Fake::new();
    no_systemd.no_systemd = true;
    let (_, scope) = started(no_systemd).await;
    assert_eq!(agent(&scope, "a").await.unit, None);

    let mut no_manager = Fake::new();
    no_manager.no_manager = true;
    let (fake, scope) = started(no_manager).await;
    let launch = agent(&scope, "a").await;
    assert_eq!(launch.unit, None);
    assert_eq!(launch.args.get(1).map(String::as_str), Some(LAUNCH_SCRIPT));
    // Both probes ran, with and without OOMPolicy.
    let probes: Vec<_> = fake
        .state()
        .calls
        .iter()
        .filter(|c| c.get(1).map(String::as_str) == Some("--scope"))
        .cloned()
        .collect();
    assert_eq!(probes.len(), 2);
    assert!(probes[0].contains(&"--property=OOMPolicy=stop".to_owned()));
    assert!(
        !probes[1]
            .iter()
            .any(|a| a.starts_with("--property=OOMPolicy"))
    );
    assert!(probes.iter().all(|p| p.contains(&"--collect".to_owned())
        && p.ends_with(&["--".to_owned(), "true".to_owned()])));
}

#[tokio::test(flavor = "current_thread")]
async fn a_missing_command_is_returned_as_given() {
    let (_, scope) = started(Fake::new()).await;
    let launch = scope
        .wrap(
            "missing",
            &["x".into()],
            ScopeTarget::thread("t", "a"),
            None,
        )
        .await;
    assert_eq!(launch.command, "missing");
    assert_eq!(launch.args, ["x"]);
}

#[tokio::test(flavor = "current_thread")]
async fn a_host_without_bin_sh_uses_sh_on_path_anchored_to_the_cwd() {
    let mut fake = Fake::new();
    fake.no_bin_sh = true;
    let (_, scope) = started(fake).await;
    assert_eq!(agent(&scope, "a").await.command, "/work/bin/sh");
}

#[tokio::test(flavor = "current_thread")]
async fn scopes_an_agent_with_t3s_options() {
    let (fake, scope) = started(Fake::new()).await;
    let launch = scope
        .wrap(
            "agent",
            &["--x".into()],
            ScopeTarget::thread("claude", "a"),
            None,
        )
        .await;
    let unit = unit_of(&launch);
    assert_eq!(launch.unit.as_deref(), Some(unit.as_str()));
    assert!(unit.starts_with("t3code-claude-") && unit.ends_with(".scope"));
    assert_eq!(unit.len(), "t3code-claude-.scope".len() + 8);
    assert_eq!(
        launch.args.get(1).map(String::as_str),
        Some(SCOPED_LAUNCH_SCRIPT)
    );
    assert_eq!(flag(&launch, "--slice="), owned_agent_slice("/state"));
    let tail = launch
        .args
        .iter()
        .skip_while(|a| *a != "--user")
        .cloned()
        .collect::<Vec<_>>();
    assert_eq!(
        tail,
        [
            "--user",
            "--scope",
            "--quiet",
            &format!("--slice={}", owned_agent_slice("/state")),
            &format!("--unit={unit}"),
            "--property=TimeoutStopSec=10s",
            "--property=Delegate=yes",
            "--property=OOMPolicy=stop",
            "--expand-environment=no",
            "--",
            "/fake/bin/agent",
            "--x"
        ]
    );
    assert_eq!(&launch.args[3..5], ["/run/user/1", "/fake/bin/systemd-run"]);
    // The parent slice's weights and task cap, and the agents slice's memory limits.
    let set = fake.calls_with_verb("set-property");
    assert!(
        set.contains(
            &[
                "--user",
                "set-property",
                "--runtime",
                "app-t3code.slice",
                "CPUWeight=10",
                "IOWeight=10",
                "TasksMax=25%"
            ]
            .map(str::to_owned)
            .to_vec()
        )
    );
}

#[tokio::test(flavor = "current_thread")]
async fn labels_a_thread_from_its_newest_scope_until_its_next_session_clears_it() {
    let (fake, scope) = started(Fake::new()).await;
    let first = agent(&scope, "a").await;
    fake.set_unit(&unit_of(&first), "failed", "oom-kill");
    let second = agent(&scope, "a").await;
    fake.set_unit(&unit_of(&second), "active", "success");
    assert!(!scope.oom_killed("a").await);

    fake.set_unit(&unit_of(&second), "failed", "oom-kill");
    assert!(scope.oom_killed("a").await);
    fake.state().units.remove(&unit_of(&second));
    assert!(
        scope.oom_killed("a").await,
        "remembered after systemd forgets the unit"
    );

    scope.clear("a").await;
    assert!(!scope.oom_killed("a").await);
}

#[tokio::test(flavor = "current_thread")]
async fn keeps_shared_codex_scopes_running_without_attributing_their_oom() {
    let (fake, scope) = started(Fake::new()).await;
    let own = agent(&scope, "a").await;
    fake.set_unit(&unit_of(&own), "failed", "oom-kill");
    assert!(scope.oom_killed("a").await);

    let shared = codex(&scope).await;
    assert!(
        shared
            .args
            .contains(&"--property=OOMPolicy=continue".to_owned())
    );
    assert!(
        !shared
            .args
            .contains(&"--property=OOMPolicy=stop".to_owned())
    );
    assert!(
        shared
            .args
            .contains(&"--property=TimeoutStopSec=10s".to_owned())
    );
    assert!(shared.args.contains(&"--collect".to_owned()));
    assert!(unit_of(&shared).starts_with("t3code-codex-"));
    fake.set_unit(&unit_of(&shared), "failed", "oom-kill");
    assert!(
        !fake
            .calls_with_verb("show")
            .iter()
            .any(|c| c.get(2) == Some(&unit_of(&shared))),
        "nothing reads a shared scope's result"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn on_old_systemd_scopes_carry_no_oom_policy() {
    let mut fake = Fake::new();
    fake.oom_policy = false;
    let (_, scope) = started(fake).await;
    let own = agent(&scope, "a").await;
    assert!(own.unit.is_some());
    assert!(
        !own.args
            .iter()
            .any(|a| a.starts_with("--property=OOMPolicy"))
    );
    assert!(!own.args.contains(&"--collect".to_owned()));
    let shared = codex(&scope).await;
    assert!(
        !shared
            .args
            .iter()
            .any(|a| a.starts_with("--property=OOMPolicy"))
    );
}

#[test]
fn reads_the_systemd_version() {
    assert_eq!(systemd_version(SYSTEMD_259), Some(259));
    assert_eq!(systemd_version("systemd 254 (254.5-1.fc39)\n"), Some(254));
    assert_eq!(
        systemd_version("systemd 249 (249.11-0ubuntu3.12)"),
        Some(249)
    );
    assert_eq!(systemd_version("systemd 253"), Some(253));
    assert_eq!(systemd_version(""), None);
    assert_eq!(systemd_version("systemd v259 (x)"), None);
    assert_eq!(systemd_version("elogind 255 (x)"), None);
    assert_eq!(systemd_version("\nsystemd 259"), None);
    // `SYSTEMD_COLORS=1`, `yes`, `true`, `16` or `256` color the name and number.
    assert_eq!(systemd_version(SYSTEMD_259_COLORED), Some(259));
    assert_eq!(
        systemd_version("\u{1b}[1msystemd\u{1b}[22m \u{1b}[38;5;12m258\u{1b}[0m (258)"),
        Some(258)
    );
    assert_eq!(systemd_version("\u{1b}[0;1;39melogind 255\u{1b}[0m"), None);
    assert_eq!(systemd_version("\u{1b}[0;1;39m"), None);
    assert_eq!(systemd_version("systemd \u{1b}["), None);
}

#[test]
fn ansi_escapes_are_skipped() {
    assert_eq!(without_ansi_escapes("\u{1b}[0;1;39ma\u{1b}[0m b"), "a b");
    assert_eq!(without_ansi_escapes("\u{1b}7a\u{1b}"), "a");
    assert_eq!(without_ansi_escapes("ü \u{1b}[?25lé"), "ü é");
    assert_eq!(without_ansi_escapes("\u{1b}[12"), "");
}

/// The real host runs systemd's tools with colors off, whatever the server inherited.
#[tokio::test(flavor = "current_thread")]
async fn the_real_host_turns_systemd_colors_off() {
    let out = RealHost
        .run(
            "/bin/sh".to_owned(),
            vec!["-c".into(), "printf %s \"$SYSTEMD_COLORS\"".into()],
            RUN_TIMEOUT,
        )
        .await
        .unwrap();
    assert_eq!((out.code, out.stdout.as_str()), (Some(0), "0"));
}

/// Arguments that systemd 254 and later would expand: `${X}` anywhere, `$$`, a lone `$X`.
const EXPANDABLE: [&str; 5] = [
    "a${X}b",
    "p$$q",
    "$X",
    "${HOME}",
    "--settings={\"env\":\"$Y\"}",
];

fn after_double_dash(launch: &ScopeCommand) -> Vec<String> {
    launch
        .args
        .iter()
        .skip_while(|a| *a != "--")
        .skip(1)
        .cloned()
        .collect()
}

fn systemd_run_options(launch: &ScopeCommand) -> Vec<String> {
    launch
        .args
        .iter()
        .skip_while(|a| *a != "--user")
        .take_while(|a| *a != "--")
        .cloned()
        .collect()
}

#[tokio::test(flavor = "current_thread")]
async fn turns_off_argument_expansion_from_systemd_254() {
    for version in [SYSTEMD_259, SYSTEMD_259_COLORED, "systemd 254 (254.5-1)\n"] {
        let mut fake = Fake::new();
        fake.version = version;
        let (fake, scope) = started(fake).await;
        assert!(fake.state().calls.contains(&vec!["--version".to_owned()]));
        let args: Vec<String> = EXPANDABLE.map(str::to_owned).to_vec();
        for target in [
            ScopeTarget::thread("claude", "a"),
            ScopeTarget::shared("codex"),
        ] {
            let launch = scope.wrap("agent", &args, target, None).await;
            let options = systemd_run_options(&launch);
            assert_eq!(
                options.last().map(String::as_str),
                Some("--expand-environment=no")
            );
            assert_eq!(
                options
                    .iter()
                    .filter(|o| *o == "--expand-environment=no")
                    .count(),
                1
            );
            let mut agent = vec!["/fake/bin/agent".to_owned()];
            agent.extend(args.iter().cloned());
            assert_eq!(after_double_dash(&launch), agent, "arguments pass as given");
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn before_systemd_254_or_with_an_unknown_version_leaves_the_option_out() {
    for version in [
        "systemd 253 (253.5-1)\n",
        "systemd 249 (249.11)\n",
        "",
        "garbage",
    ] {
        let mut fake = Fake::new();
        fake.version = version;
        let (_, scope) = started(fake).await;
        let launch = agent(&scope, "a").await;
        assert!(launch.unit.is_some(), "still scoped on {version:?}");
        assert!(
            !launch
                .args
                .iter()
                .any(|a| a.starts_with("--expand-environment")),
            "{version:?}"
        );
        assert_eq!(
            systemd_run_options(&launch).last().map(String::as_str),
            Some("--property=OOMPolicy=stop")
        );
    }
}

/// The launch shell passes the arguments on untouched: a stand-in `systemd-run` that checks
/// for the option and then execs the agent, the way systemd does with expansion off, prints
/// them back byte for byte.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "current_thread")]
async fn expandable_arguments_reach_the_agent_unchanged() {
    use std::os::unix::fs::PermissionsExt;

    let dir = std::env::temp_dir().join(format!("conn-no-expand-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let systemd_run = dir.join("systemd-run");
    std::fs::write(
        &systemd_run,
        "#!/bin/sh\nno=\nwhile [ \"$1\" != -- ]; do\n  [ \"$1\" = --expand-environment=no ] && no=1\n  shift\ndone\nshift\n[ -n \"$no\" ] || exit 9\nexec \"$@\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&systemd_run, std::fs::Permissions::from_mode(0o755)).unwrap();

    let (_, scope) = started(Fake::new()).await;
    let mut args = vec![
        "-c".to_owned(),
        "printf '[%s]\\n' \"$@\"".to_owned(),
        "agent".to_owned(),
    ];
    args.extend(EXPANDABLE.map(str::to_owned));
    let mut launch = scope
        .wrap("/bin/sh", &args, ScopeTarget::thread("claude", "a"), None)
        .await;
    // The fake's `systemd-run` path, swapped for the stand-in.
    let at = launch
        .args
        .iter()
        .position(|a| a == "/fake/bin/systemd-run")
        .unwrap();
    launch.args[at] = systemd_run.to_string_lossy().into_owned();
    let out = std::process::Command::new(&launch.command)
        .args(&launch.args)
        .env("X", "x")
        .env("Y", "y")
        .output()
        .unwrap();
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let expected: String = EXPANDABLE.iter().map(|a| format!("[{a}]\n")).collect();
    assert_eq!(String::from_utf8(out.stdout).unwrap(), expected);
}

/// The same on the host's real systemd user manager. Needs `XDG_RUNTIME_DIR` and systemd 254
/// or later: `CONN_UNSEALED=1 cargo test -p conn-provider-support -- --ignored
/// expandable_arguments_reach_a_real_scoped_agent_unchanged`.
#[cfg(target_os = "linux")]
#[ignore = "needs a systemd user manager"]
#[tokio::test(flavor = "current_thread")]
async fn expandable_arguments_reach_a_real_scoped_agent_unchanged() {
    let state = std::env::temp_dir().join(format!("conn-no-expand-live-{}", std::process::id()));
    let scope = AgentScope::start_on(
        Arc::new(RealHost),
        &state.to_string_lossy(),
        std::env::var("XDG_RUNTIME_DIR").ok(),
        std::env::var_os("PATH"),
    )
    .await;
    let mut args = vec!["[%s]\\n".to_owned()];
    args.extend(EXPANDABLE.map(str::to_owned));
    let launch = scope
        .wrap("printf", &args, ScopeTarget::shared("live"), None)
        .await;
    assert!(launch.unit.is_some(), "no systemd user manager: {launch:?}");
    assert!(launch.args.contains(&"--expand-environment=no".to_owned()));
    let out = std::process::Command::new(&launch.command)
        .args(&launch.args)
        .env("X", "x")
        .env("Y", "y")
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let expected: String = EXPANDABLE.iter().map(|a| format!("[{a}]\n")).collect();
    assert_eq!(String::from_utf8(out.stdout).unwrap(), expected);
}

#[tokio::test(flavor = "current_thread")]
async fn force_stop_kills_a_threads_own_scope_but_never_a_shared_one() {
    for oom_policy in [true, false] {
        let mut fake = Fake::new();
        fake.oom_policy = oom_policy;
        let (fake, scope) = started(fake).await;
        let own = agent(&scope, "a").await;
        fake.exited_agent(&unit_of(&own), true, Some(0), "stop");
        // A shared scope launched for thread b is never b's to kill.
        let shared = scope
            .wrap(
                "agent",
                &[],
                ScopeTarget {
                    name: "codex",
                    thread_id: Some("b".into()),
                    shared: true,
                    ..ScopeTarget::default()
                },
                None,
            )
            .await;
        fake.exited_agent(&unit_of(&shared), true, Some(0), "continue");

        assert!(scope.kill("a").await);
        assert_eq!(
            fake.state()
                .files
                .get(&cgroup_file(&format!("/{}", unit_of(&own)), "cgroup.kill"))
                .map(String::as_str),
            Some("1")
        );
        assert!(!scope.kill("b").await);
        assert!(!fake.state().files.contains_key(&cgroup_file(
            &format!("/{}", unit_of(&shared)),
            "cgroup.kill"
        )));
        assert!(fake.calls_with_verb("kill").is_empty());
        assert!(!scope.kill("unknown").await);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn follows_a_live_memory_or_swap_change_at_the_next_launch() {
    const GIB: u64 = super::GIB;
    let (fake, scope) = started(Fake::new()).await;
    let memory_limits = || {
        fake.calls_with_verb("set-property")
            .into_iter()
            .filter(|c| c.get(3).map(String::as_str) == Some(AGENT_SLICE))
            .map(|c| c[4..].to_vec())
            .collect::<Vec<_>>()
    };
    let first = vec![
        format!("MemoryHigh={}", 10 * GIB),
        format!("MemoryMax={}", 12 * GIB),
    ];
    agent(&scope, "a").await;
    agent(&scope, "a").await;
    assert_eq!(memory_limits(), std::slice::from_ref(&first));

    // A VM balloon grows RAM while the server keeps running; a failed update is retried.
    fake.state().mem_total_kb = 22 * GIB_KB;
    fake.state().failing_verbs.insert("set-property".into());
    agent(&scope, "a").await;
    agent(&scope, "a").await;
    fake.state().failing_verbs.remove("set-property");
    agent(&scope, "a").await;
    agent(&scope, "a").await;
    let grown = vec![
        format!("MemoryHigh={}", 16 * GIB),
        format!("MemoryMax={}", 18 * GIB),
    ];
    // The fake records the failed attempts too.
    assert_eq!(
        memory_limits(),
        [first, grown.clone(), grown.clone(), grown]
    );

    fake.state().swap_kb = 0;
    agent(&scope, "a").await;
    assert_eq!(
        memory_limits().last().cloned().unwrap_or_default(),
        [
            "MemoryHigh=infinity".to_owned(),
            format!("MemoryMax={}", 18 * GIB)
        ]
    );
}

#[tokio::test(flavor = "current_thread")]
async fn stops_agents_a_killed_server_left_before_startup_completes() {
    let fake = Fake::new();
    let slice = owned_agent_slice("/state");
    fake.set_unit(&slice, "active", "success");
    let (fake, scope) = started(fake).await;
    assert_eq!(
        fake.calls_with_verb("stop"),
        [vec!["--user".to_owned(), "stop".into(), slice.clone()]]
    );
    let own = agent(&scope, "a").await;
    assert_eq!(flag(&own, "--slice="), slice);
    let terminal = scope
        .wrap(
            "agent",
            &[],
            ScopeTarget {
                name: "terminal",
                survives_restart: true,
                ..ScopeTarget::default()
            },
            None,
        )
        .await;
    assert_eq!(flag(&terminal, "--slice="), AGENT_SLICE);
    assert_eq!(fake.calls_with_verb("stop").len(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn an_empty_leftover_slice_is_not_stopped() {
    let fake = Fake::new();
    let slice = owned_agent_slice("/state");
    fake.exited_agent(&slice, false, None, "");
    let (fake, _) = started(fake).await;
    assert!(fake.calls_with_verb("stop").is_empty());
}

#[tokio::test(flavor = "current_thread")]
async fn stops_leftover_processes_only_in_an_active_agent_scope() {
    let (fake, scope) = started(Fake::new()).await;
    let own = agent(&scope, "a").await;
    let unit = unit_of(&own);

    scope.stop("session-2.scope").await;
    assert!(
        !fake
            .state()
            .calls
            .iter()
            .any(|c| c.contains(&"session-2.scope".to_owned()))
    );
    scope.stop(&unit).await; // not loaded
    fake.exited_agent(&unit, false, Some(0), "stop");
    scope.stop(&unit).await; // empty
    fake.exited_agent(&unit, true, Some(0), "stop");
    if let Some(u) = fake.state().units.get_mut(&unit) {
        u.active_state = "deactivating".into();
    }
    scope.stop(&unit).await;
    // The kernel counted an OOM kill: OOMPolicy must record it first.
    fake.exited_agent(&unit, true, Some(1), "stop");
    scope.stop(&unit).await;
    // An unreadable counter cannot rule that out either.
    fake.exited_agent(&unit, true, None, "stop");
    scope.stop(&unit).await;
    assert!(fake.calls_with_verb("stop").is_empty());

    fake.exited_agent(&unit, true, Some(0), "stop");
    scope.stop(&unit).await;
    assert_eq!(
        fake.calls_with_verb("stop"),
        [vec![
            "--user".to_owned(),
            "stop".into(),
            "--no-block".into(),
            unit
        ]]
    );
    assert!(!scope.oom_killed("a").await);
}

#[tokio::test(flavor = "current_thread")]
async fn a_continuing_shared_scope_is_stopped_despite_a_past_tool_oom() {
    let (fake, scope) = started(Fake::new()).await;
    let shared = codex(&scope).await;
    fake.exited_agent(&unit_of(&shared), true, Some(3), "continue");
    scope.stop(&unit_of(&shared)).await;
    assert_eq!(fake.calls_with_verb("stop").len(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn tracks_at_most_500_threads() {
    let (fake, scope) = started(Fake::new()).await;
    for n in 0..=MAX_TRACKED_THREADS + 20 {
        let launch = agent(&scope, &format!("t{n}")).await;
        // Every scope ended, so the oldest can go.
        fake.set_unit(&unit_of(&launch), "inactive", "success");
    }
    let tracked = scope.live.as_ref().map(|l| lock(&l.tracked).len());
    assert_eq!(tracked, Some(MAX_TRACKED_THREADS));
}

fn tracked_threads(scope: &AgentScope) -> Vec<String> {
    scope.live.as_ref().map_or_else(Vec::new, |l| {
        lock(&l.tracked).iter().map(|(t, _)| t.clone()).collect()
    })
}

/// T3 probes only the oldest scope and keeps the list when that one runs; the scan goes on to
/// an ended one, so running scopes at the front never let the list grow.
#[tokio::test(flavor = "current_thread")]
async fn running_scopes_at_the_front_do_not_grow_the_tracked_list() {
    let (fake, scope) = started(Fake::new()).await;
    for n in 0..10 {
        let launch = agent(&scope, &format!("running{n}")).await;
        fake.set_unit(&unit_of(&launch), "active", "success");
    }
    // Every later scope has ended (systemd no longer knows it).
    for n in 0..MAX_TRACKED_THREADS + 50 {
        agent(&scope, &format!("t{n}")).await;
    }
    let tracked = tracked_threads(&scope);
    assert_eq!(tracked.len(), MAX_TRACKED_THREADS);
    for n in 0..10 {
        assert!(tracked.contains(&format!("running{n}")), "running{n}");
    }
}

/// A failed `systemctl show` does not prove a scope runs: the list stays bounded.
#[tokio::test(flavor = "current_thread")]
async fn failed_probes_do_not_grow_the_tracked_list() {
    let (fake, scope) = started(Fake::new()).await;
    fake.state().failing_verbs.insert("show".into());
    for n in 0..MAX_TRACKED_THREADS + 50 {
        agent(&scope, &format!("t{n}")).await;
    }
    assert_eq!(tracked_threads(&scope).len(), MAX_TRACKED_THREADS);
    // Each eviction stopped after two failed probes; `forget` probes the dropped scope once
    // more, and the start probed the slice once.
    let shows = fake.calls_with_verb("show").len();
    assert!(shows <= 50 * (MAX_FAILED_PROBES + 1) + 1, "{shows} probes");
}

/// Scopes proven running are real agents: they stay tracked, and every one is checked.
#[tokio::test(flavor = "current_thread")]
async fn running_scopes_are_kept_over_the_bound() {
    let (fake, scope) = started(Fake::new()).await;
    fake.state().unknown_units_run = true;
    for n in 0..MAX_TRACKED_THREADS + 3 {
        agent(&scope, &format!("t{n}")).await;
    }
    assert_eq!(tracked_threads(&scope).len(), MAX_TRACKED_THREADS + 3);
    // Once one ends, the next launch drops it and the rest stay.
    let ended = scope
        .live
        .as_ref()
        .and_then(|l| l.tracked("t7"))
        .map(|t| t.unit)
        .unwrap();
    fake.set_unit(&ended, "inactive", "success");
    agent(&scope, "late").await;
    let tracked = tracked_threads(&scope);
    assert_eq!(tracked.len(), MAX_TRACKED_THREADS + 3);
    assert!(!tracked.contains(&"t7".to_owned()));
}

#[tokio::test(flavor = "current_thread")]
async fn wrap_spec_finds_the_command_on_the_childs_path() {
    let (_, scope) = started(Fake::new()).await;
    let spec = LaunchSpec {
        program: "codex".into(),
        args: vec!["app-server".into()],
        cwd: Some("/w".into()),
        env_remove: vec![],
        env_set: vec![("PATH".into(), "/p".into())],
    };
    let launch = scope
        .wrap_spec(spec.clone(), ScopeTarget::shared("codex"))
        .await;
    assert_eq!(launch.spec.program, PathBuf::from("/bin/sh"));
    assert_eq!(launch.spec.cwd, spec.cwd);
    assert_eq!(launch.spec.env_set, spec.env_set);
    assert_eq!(
        launch.spec.args.last().map(String::as_str),
        Some("app-server")
    );
    assert!(launch.unit.is_some());
    assert_eq!(child_path(&spec), Some(OsString::from("/p")));
}

#[test]
fn anchors_relative_paths_to_the_cwd_keeping_dot_dot() {
    assert_eq!(
        anchor(Some(Path::new("/w")), "../bin/x".into()),
        "/w/../bin/x"
    );
    assert_eq!(anchor(Some(Path::new("/w")), "/abs".into()), "/abs");
}

#[test]
fn resolves_commands_on_path() {
    let dir = std::env::temp_dir().join(format!("agent-scope-{}", conn_support::uuid_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let exe = dir.join("tool");
    std::fs::write(&exe, "").unwrap();
    let plain = dir.join("plain");
    std::fs::write(&plain, "").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let path = std::env::join_paths([Path::new("/nonexistent"), &dir]).unwrap();
    assert_eq!(
        resolve_command("tool", Some(&path)),
        Some(exe.to_string_lossy().into_owned())
    );
    #[cfg(unix)]
    assert_eq!(resolve_command("plain", Some(&path)), None);
    assert_eq!(resolve_command("tool", None), None);
    assert_eq!(resolve_command("", Some(&path)), None);
    let named = exe.to_string_lossy().into_owned();
    assert_eq!(resolve_command(&named, None), Some(named.clone()));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// The ACP spawners wrap from a blocking thread while the runtime thread waits.
#[tokio::test(flavor = "current_thread")]
async fn wraps_from_a_blocking_thread() {
    let (_, scope) = started(Fake::new()).await;
    let spec = LaunchSpec {
        program: "grok".into(),
        ..LaunchSpec::default()
    };
    let launch = super::spawn_blocking(move || {
        scope.wrap_spec_blocking(spec, ScopeTarget::thread("acp", "a"))
    })
    .await
    .unwrap();
    assert!(launch.unit.is_some_and(|u| u.starts_with("t3code-acp-")));
    assert_eq!(
        launch.spec.args.last().map(String::as_str),
        Some("/fake/bin/grok")
    );
}

/// Called from a task, or from a blocking thread that [`spawn_blocking`] did not start, the
/// wrap cannot wait on the runtime: the agent starts unscoped instead of the server panicking.
#[tokio::test(flavor = "current_thread")]
async fn wrapping_off_a_marked_blocking_thread_falls_back_to_the_plain_spec() {
    let (fake, scope) = started(Fake::new()).await;
    let calls = fake.state().calls.len();
    let spec = LaunchSpec {
        program: "grok".into(),
        args: vec!["agent".into(), "stdio".into()],
        ..LaunchSpec::default()
    };
    let inline = scope.wrap_spec_blocking(spec.clone(), ScopeTarget::thread("acp", "a"));
    assert_eq!(inline, spec.clone().into(), "inside a task");
    let in_task = tokio::spawn({
        let (scope, spec) = (scope.clone(), spec.clone());
        async move { scope.wrap_spec_blocking(spec, ScopeTarget::shared("acp")) }
    })
    .await
    .unwrap();
    assert_eq!(in_task, spec.clone().into(), "inside a spawned task");
    let unmarked = tokio::task::spawn_blocking({
        let (scope, spec) = (scope.clone(), spec.clone());
        move || scope.wrap_spec_blocking(spec, ScopeTarget::shared("acp"))
    })
    .await
    .unwrap();
    assert_eq!(unmarked, spec.into(), "an unmarked blocking thread");
    assert_eq!(fake.state().calls.len(), calls, "no systemd call was made");
}
