//! Launches through the containment policy and the Antigravity runtime, with the real `systemd-run`.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use akort_daemon_containment::containment::{
    ContainmentMode, ContainmentPolicy, SpawnIo, WorkerSandboxSpec, ensure_agent_socket_dir,
    probe_containment_available, spawn_contained,
};
use akort_daemon_containment::process::ProcfsHost;
use akort_daemon_containment::resources::LimitState::Applied;
use akort_daemon_containment::resources::{Launch, PermitError};
use akort_daemon_harness::adapters::{AcpConfig, AntigravityAcp};
use akort_daemon_kernel::session::{SessionBinding, SessionKey, SessionLaunch};
use akort_providers::pool::{LaunchSpec, RuntimeAdapter};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Child;

use super::rig::{LIMIT, Rig, Store, placed_in, skip};
use super::worker::{PROGRAM, PYTHON, Worker};

/// `systemd-run`, a shell or a unit specifier on the way would change these.
const ARGUMENTS: [&str; 6] = ["$$", "${X}", "$@", "%h", "two  words", ""];
/// Prints its arguments, then waits for its stdin to close.
const PRINT: &str = r#"printf '%s\n' "$@" end; read -r _"#;

fn local_trust() -> ContainmentPolicy {
    ContainmentPolicy::new()
        .with_bwrap_binary("/nonexistent/bwrap")
        .with_allow_uncontained_local_workers(true)
}

/// Starts `argv` as a session of `agent` under `policy`; it must keep the pid the daemon tracks.
async fn launch(
    rig: &Rig,
    policy: &ContainmentPolicy,
    agent: &str,
    argv: &[&str],
) -> (Child, ContainmentMode) {
    let policy = policy.clone().with_placements(rig.resources.placements());
    let sockets = ensure_agent_socket_dir(&rig.folder.state(), agent).expect("socket folder");
    let spec = WorkerSandboxSpec::new(agent, rig.folder.work(), sockets);
    let agent_id = agent.to_owned();
    let permit = rig.permit(Launch::Session { agent_id }).await;
    let io = SpawnIo {
        stdin: Stdio::piped(),
        stdout: Stdio::piped(),
        stderr: Stdio::inherit(),
    };
    let pending = spawn_contained(&policy, &spec, argv[0], &argv[1..], io).expect("spawn");
    let pid = pending.child().id();
    let launched = pending.ready_async().await.expect("ready");
    permit.started();
    assert!(pid.is_some() && launched.child.id() == pid);
    (launched.child, launched.mode)
}

/// T1, and T2's first half: both launch paths, with the program's own arguments.
#[tokio::test(flavor = "multi_thread")]
async fn t1_arguments_pid_and_place_on_both_launch_paths() {
    let Some(rig) = Rig::start(&[]).await else {
        return;
    };
    let mut policies = vec![("p-1", local_trust(), ContainmentMode::UncontainedOverride)];
    match probe_containment_available(&ContainmentPolicy::new()) {
        Ok(_) => policies.push(("q-1", ContainmentPolicy::new(), ContainmentMode::Contained)),
        Err(error) => skip(&error),
    }
    for (agent, policy, mode) in policies {
        let mut argv = vec!["/bin/sh", "-c", PRINT, "sh"];
        argv.extend(ARGUMENTS);
        let (mut child, launched) = launch(&rig, &policy, agent, &argv).await;
        assert_eq!(launched, mode);
        let mut lines = BufReader::new(child.stdout.take().expect("stdout")).lines();
        for expected in ARGUMENTS.into_iter().chain(["end"]) {
            let line = tokio::time::timeout(LIMIT, lines.next_line()).await;
            let line = line.expect("in time").expect("stdout");
            assert_eq!(line.as_deref(), Some(expected), "{agent}");
        }
        let (slice, unit) = placed_in(child.id().expect("running"));
        assert_eq!(slice, rig.child(agent.trim_end_matches("-1")));
        assert!(rig.store.open_units().contains(&unit), "{unit}");
        drop(child.stdin.take());
        let status = tokio::time::timeout(LIMIT, child.wait()).await;
        status.expect("in time").expect("exit status");
    }
}

/// T2: the limit also holds without a sandbox, and a failed probe refuses the launch.
#[tokio::test(flavor = "multi_thread")]
async fn t2_local_trust_keeps_to_the_limit() {
    let Some(rig) = Rig::start(&[("p", 400, None)]).await else {
        return;
    };
    let own = rig.own("p");
    rig.settles(("p", &own), Applied, Some(400), None).await;
    let program = [PYTHON, "-c", PROGRAM];
    let (child, mode) = launch(&rig, &local_trust(), "p-1", &program).await;
    assert_eq!(mode, ContainmentMode::UncontainedOverride);
    let mut worker = Worker::over(child).await;
    assert_eq!(placed_in(worker.pid()).0, own);
    assert_eq!(worker.grow(200).await, Some(200));
    assert_eq!(worker.grow(400).await, None, "it outgrew the limit");
    assert!(rig.read(&own).oom_kill > 0);
    worker.ended().await;

    let store = Store::new();
    store.wish(&[("p", 400, None)]);
    let resources = Rig::unsupported();
    resources.start(store).await.expect("a first pass");
    let session = |agent: &str| Launch::Session {
        agent_id: agent.to_owned(),
    };
    let refused = resources.permit(session("p-1")).await.expect_err("refused");
    assert!(
        matches!(&refused, PermitError::Refused(reason) if reason.contains("a probe that failed")),
        "{refused}"
    );
    let outside = resources.permit(session("q-1")).await.expect("no limit");
    assert!(outside.prefix().is_none());
}

fn antigravity(rig: &Rig) -> AntigravityAcp {
    let fixture = "tests/provider_adapters_e2e/fixtures/acp/mock-acp.py";
    let mock = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(fixture);
    let file = |name: &str| rig.folder.path().join(name).display().to_string();
    std::fs::create_dir_all(rig.folder.path().join("store")).expect("store");
    let config = AcpConfig {
        binary: PathBuf::from(PYTHON),
        args: vec![mock.display().to_string(), "--multiplex".to_owned()],
        env: [
            ("MOCK_ACP_LOG".to_owned(), file("mock.log")),
            ("MOCK_ACP_STORE".to_owned(), file("store")),
        ]
        .into(),
        state_dir: Some(rig.folder.state()),
        request_timeout: Duration::from_secs(20),
        ..AcpConfig::default()
    };
    let policy = ContainmentPolicy::new().with_placements(rig.resources.placements());
    AntigravityAcp::new(Arc::new(ProcfsHost), config).placed_by(&policy)
}

async fn antigravity_session(rig: &Rig, runtime: &AntigravityAcp, agent: &str) -> SessionLaunch {
    let agent_id = agent.to_owned();
    let permit = rig.permit(Launch::Session { agent_id }).await;
    let key = SessionKey {
        agent_id: agent.to_owned(),
        harness_key: "antigravity".to_owned(),
        provider_key: "google".to_owned(),
        account_key: "one-account".to_owned(),
    };
    let spec = LaunchSpec {
        cwd: rig.folder.work(),
        ..LaunchSpec::default()
    };
    let prepared = runtime.prepare(&key, &spec).await.expect("prepare");
    let binding = SessionBinding::fresh(prepared);
    let launch = runtime.spawn(&key, &spec, &binding).await.expect("spawn");
    permit.started();
    launch
}

/// The pid of the mock that opened each session, in order; the launches of a multiplexed runtime name none.
fn session_hosts(rig: &Rig) -> Vec<u32> {
    let log = std::fs::read_to_string(rig.folder.path().join("mock.log")).expect("mock log");
    log.lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("a JSON line"))
        .filter(|entry| entry["recv"]["method"] == "session/new")
        .filter_map(|entry| u32::try_from(entry["pid"].as_u64()?).ok())
        .collect()
}

/// T17: one account, two projects, and an agent that could serve both from one process.
#[tokio::test(flavor = "multi_thread")]
async fn t17_two_antigravity_agents_run_in_the_slices_of_their_projects() {
    let Some(rig) = Rig::start(&[]).await else {
        return;
    };
    let runtime = antigravity(&rig);
    let first = antigravity_session(&rig, &runtime, "p-1").await;
    let second = antigravity_session(&rig, &runtime, "q-1").await;
    let hosts = session_hosts(&rig);
    let [of_first, of_second] = hosts[..] else {
        panic!("one session each: {hosts:?}");
    };
    assert_ne!(of_first, of_second);
    assert_eq!(placed_in(of_first).0, rig.child("p"));
    assert_eq!(placed_in(of_second).0, rig.child("q"));
    for launch in [&first, &second] {
        runtime.terminate(launch).await.expect("terminate");
    }
}
