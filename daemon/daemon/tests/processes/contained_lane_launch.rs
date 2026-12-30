//! Real `__lane-shim` + bwrap launches; needs exclusive delegated cgroup v2 (runner as in bundle_security_containment).
#![cfg(target_os = "linux")]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use akort_daemon_containment::containment::{
    ContainmentPolicy, SpawnIo, WorkerSandboxSpec, ensure_agent_socket_dir,
};
use akort_daemon_kernel::mesh::MeshRuntime;
use akort_daemon_kernel::mesh::clock::SystemBootClock;
use akort_daemon_lanes::mesh::git::NoLedger;
use akort_daemon_lanes::mesh::lane_process::{self, CgroupRoot, LaneLauncher, RunLimits};

const LIMITS: RunLimits = RunLimits {
    memory_bytes: 256 * 1024 * 1024,
    pids: 64,
    cpu_millicores: 1000,
    fsize_bytes: Some(64 * 1024 * 1024),
    nofile: Some(256),
};

struct Dir(PathBuf);

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
#[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
async fn contained_lane_launch_passes_both_handshakes_and_runs_in_its_run_cgroup() {
    CgroupRoot::ensure().expect("delegated cgroup v2 is required; this gate never falls back");
    let id = uuid::Uuid::now_v7().simple().to_string();
    let root = Dir(PathBuf::from(format!("/tmp/akLL-{}", &id[id.len() - 8..])));
    let (state, worktree) = (root.0.join("state"), root.0.join("worktree"));
    std::fs::create_dir_all(&state).expect("state");
    std::fs::create_dir_all(&worktree).expect("worktree");
    let sock_dir = ensure_agent_socket_dir(&state, "lane-ll").expect("sock dir");

    let runtime = MeshRuntime::new(Arc::new(SystemBootClock));
    let launcher = LaneLauncher::new(&runtime)
        .expect("launcher")
        .with_shim(vec![
            env!("CARGO_BIN_EXE_akortd").into(),
            "__lane-shim".into(),
        ]);
    let spawn = lane_process::contained(
        ContainmentPolicy::new(),
        WorkerSandboxSpec::new("lane-ll", &worktree, &sock_dir),
        "/bin/sh".into(),
        vec!["-c".into(), "cat /proc/self/cgroup".into()],
        SpawnIo::piped(),
    );
    let run_id = uuid::Uuid::now_v7().simple().to_string();
    // Before the fix containment waited for bwrap readiness that the shim's gate byte could never precede.
    let launched = tokio::time::timeout(
        Duration::from_secs(5),
        launcher.launch(&NoLedger, &run_id, &LIMITS, spawn),
    )
    .await
    .expect("contained lane launch deadlocked between bwrap readiness and the shim gate")
    .expect("launch");

    let mut identity = launched.identity.clone();
    let expected = launched
        .cgroup
        .path()
        .strip_prefix("/sys/fs/cgroup")
        .expect("under the cgroup v2 mount")
        .to_owned();
    let output = launched.child.wait_with_output().await.expect("wait");
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).expect("utf8");
    let unified: Vec<&str> = stdout.lines().filter(|l| l.starts_with("0::")).collect();
    assert_eq!(
        unified,
        [format!("0::/{}", expected.display())],
        "the program must sit in exactly its run cgroup"
    );
    launcher
        .finish(&NoLedger, &mut identity)
        .await
        .expect("exit proof");
}
