//! A live check of agent scopes on a Linux host with a systemd user manager. Not part of
//! `tools/check.sh`: it needs systemd and uses real memory.
//!
//! It plays the server: it starts the agent scope as `conn-server serve` does, then starts an
//! "agent" (`/bin/sh`) through `Process::spawn_scoped`, as the providers do. The agent prints
//! its cgroup and OOM score, then a pipe in it grows to `<MiB>` of memory. Run it in a system
//! unit with `OOMPolicy=stop`, as `t3.service` runs the server, and a `MemoryMax` below the
//! hog:
//!
//! ```sh
//! sudo systemd-run --uid="$(id -u)" --gid="$(id -g)" --unit=conn-scope-live --wait --pipe \
//!   -p OOMPolicy=stop -p MemoryMax=1G --setenv=XDG_RUNTIME_DIR=/run/user/$(id -u) \
//!   --setenv=AGENT_SLICE_MAX=400M target/debug/examples/agent_scope_live /tmp/state 1500
//! ```
//!
//! With scopes on, the agent runs in `app-t3code-agents-<hash>.slice`, the kernel kills it
//! there, the thread reads as OOM-killed, and the example exits 0. Without
//! `XDG_RUNTIME_DIR` the agent runs in the unit, its OOM kill stops the whole unit, and this
//! process dies with it: the bug the scopes fix. `AGENT_SLICE_MAX` lowers the agents slice's
//! `MemoryMax` for the check, so it needs no real memory pressure.

use std::{path::PathBuf, time::Duration};

use conn_provider_support::{
    agent_scope::{self, AgentScope, ScopeTarget},
    process::{LaunchSpec, ProcEvent, Process},
};

const THREAD: &str = "live-thread";

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let mut args = std::env::args().skip(1);
    let state_dir = PathBuf::from(
        args.next()
            .unwrap_or_else(|| "/tmp/agent-scope-live".into()),
    );
    let mib: u64 = args.next().and_then(|a| a.parse().ok()).unwrap_or(1500);
    println!(
        "server cgroup: {}",
        std::fs::read_to_string("/proc/self/cgroup")
            .unwrap_or_default()
            .trim()
    );

    let scope = AgentScope::start(&state_dir).await;
    agent_scope::install(scope.clone());
    if let Ok(max) = std::env::var("AGENT_SLICE_MAX") {
        let status = tokio::process::Command::new("systemctl")
            .args([
                "--user",
                "set-property",
                "--runtime",
                "app-t3code-agents.slice",
                &format!("MemoryMax={max}"),
            ])
            .status()
            .await;
        println!("agents slice MemoryMax={max}: {status:?}");
    }

    let spec = LaunchSpec {
        program: "/bin/sh".into(),
        args: vec![
            "-c".into(),
            format!(
                "echo \"agent pid $$ cgroup $(cat /proc/self/cgroup) oom_score_adj $(cat /proc/self/oom_score_adj)\"; \
                 head -c {mib}M /dev/zero | tail > /dev/null; echo \"hog ended: $?\""
            ),
        ],
        ..LaunchSpec::default()
    };
    let launch = scope
        .wrap_spec(spec, ScopeTarget::thread("live", THREAD))
        .await;
    println!("unit: {:?}", launch.unit);
    let (tx, mut events) = tokio::sync::mpsc::channel(64);
    let process = match Process::spawn_scoped(&launch, 64 * 1024, tx, None) {
        Ok(process) => process,
        Err(error) => {
            eprintln!("spawn failed: {error}");
            std::process::exit(2);
        }
    };
    println!("spawned pid {}", process.pid);
    while let Some(event) = events.recv().await {
        match event {
            ProcEvent::Line(line) => println!("agent: {line:?}"),
            ProcEvent::Exited(info) => {
                println!("agent exited: {}", info.status());
                break;
            }
        }
    }
    let oom = scope.oom_killed(THREAD).await;
    println!("oom_killed({THREAD}) = {oom}");
    // The server keeps running after the agent's OOM kill.
    tokio::time::sleep(Duration::from_secs(2)).await;
    println!("server still running after the agent's OOM kill");
    std::process::exit(if oom || launch.unit.is_none() { 0 } else { 1 });
}
