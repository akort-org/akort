//! Boot reaps exactly the git run cgroups no ledger row names; needs exclusive delegated cgroup v2.
#![cfg(all(target_os = "linux", feature = "mesh-test-hooks"))]

mod common;
#[path = "support/lane_gate.rs"]
mod lane_gate;

use std::collections::HashSet;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;

use akort_daemon_containment::containment::{ContainedChild, ContainmentMode};
use akort_daemon_kernel::mesh::MeshRuntime;
use akort_daemon_kernel::mesh::clock::SystemBootClock;
use akort_daemon_kernel::mesh::failpoint::Point;
use akort_daemon_lanes::mesh::git::NoLedger;
use akort_daemon_lanes::mesh::lane_process::{
    self, CgroupRoot, LaneLauncher, RunCgroup, RunLimits, ShimSpawn,
};
use akort_proto::v1;
use lane_gate::{Gate, commit_script};

/// A process parked in a run cgroup; killed on drop so a failed assertion never strands it in the test scope.
struct Occupant(Child);

impl Drop for Occupant {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn occupied(path: &Path) -> Occupant {
    std::fs::create_dir(path).expect("cgroup");
    let child = Command::new("/bin/sleep")
        .arg("600")
        .spawn()
        .expect("sleep");
    std::fs::write(path.join("cgroup.procs"), child.id().to_string()).expect("join");
    Occupant(child)
}

/// Boots refuse a populated run without a row, so under plain `cargo test` these tests must not overlap.
static RUNS_ROOT: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn run(name: &str) -> PathBuf {
    let id = uuid::Uuid::now_v7().simple();
    CgroupRoot::ensure()
        .expect("delegated cgroup v2")
        .runs
        .join(format!("run-{name}{id}"))
}

#[tokio::test]
#[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
async fn a_boot_reaps_unledgered_git_runs_and_nothing_else() {
    let _serial = RUNS_ROOT.lock().await;
    let mut gate = Gate::new("true").await;
    let live_git = run("git-");
    let mut live_child = occupied(&live_git);
    let empty_git = run("git-claim-");
    std::fs::create_dir(&empty_git).expect("cgroup");
    let control = run("ctl-");
    std::fs::create_dir(&control).expect("cgroup");

    gate.restart_peer().await;

    assert!(!live_git.exists(), "an orphan git run survived boot");
    assert!(!empty_git.exists(), "an emptied git run survived boot");
    let status = live_child.0.try_wait().expect("try_wait");
    assert_eq!(status.and_then(|s| s.signal()), Some(9), "{status:?}");
    assert!(control.exists(), "boot reaped a run that is not git");
    std::fs::remove_dir(&control).expect("rmdir control");
}

#[tokio::test]
#[ignore = "needs exclusive delegated cgroup; run via the systemd-run runner in tests/bundle_security_containment.rs"]
async fn a_ledgered_promotion_cgroup_survives_a_boot_whose_recovery_failed() {
    let _serial = RUNS_ROOT.lock().await;
    let mut gate = Gate::new(&commit_script("new.txt")).await;
    gate.a
        .daemon
        .mesh()
        .failpoints()
        .crash(Point::PromotionAfterReserve);
    let first = gate.dispatch_rpc("lane-1").await;
    gate.until_origin(&first.dispatch_id, "promotion_state = 'reserved'")
        .await;

    let ledgered = run("git-");
    let ledgered_child = occupied(&ledgered);
    let orphan = run("git-");
    let _orphan_child = occupied(&orphan);
    let pid = i32::try_from(ledgered_child.0.id()).expect("pid");
    let start = lane_process::start_identity(pid).expect("start identity");
    let boot = gate.a.daemon.mesh().clock().boot_id();
    let (id, path) = (
        first.dispatch_id.clone(),
        ledgered.to_string_lossy().into_owned(),
    );
    gate.a
        .daemon
        .host(move |tx| {
            tx.sql()
                .execute(
                    "UPDATE remote_dispatches SET promotion_cgroup_path = ?1, promotion_shim_pid = ?2,
                       promotion_start_identity = ?3, promotion_boot_id = ?4, promotion_proc_state = 'running',
                       promotion_exited_at_ms = NULL
                     WHERE dispatch_id = ?5",
                    rusqlite::params![path, pid, start, boot, id],
                )
                .map_err(|_| akort_daemon_kernel::error::issue(v1::IssueCode::InvalidArgument))?;
            Ok(())
        })
        .await
        .expect("host")
        .expect("a promotion git run the ledger owns");

    let away = gate.repo.with_extension("away");
    std::fs::rename(&gate.repo, &away).expect("repo away");
    gate.restart_origin().await;
    assert!(!orphan.exists(), "an orphan git run survived boot");
    assert!(
        ledgered.exists(),
        "boot reaped a cgroup its promotion row still owns"
    );

    drop(ledgered_child);
    std::fs::rename(&away, &gate.repo).expect("repo back");
    gate.restart_origin().await;
    gate.until_origin(
        &first.dispatch_id,
        "state = 'completed' AND promotion_state = 'committed'",
    )
    .await;
    assert!(
        !ledgered.exists(),
        "recovery removes the cgroup it proved empty"
    );
}

/// F162: a same-process boot sweep reaps a cancelled unledgered git cgroup; skips (asserted) without delegated cgroup v2.
#[tokio::test]
async fn a_same_process_boot_reaps_a_cancelled_unledgered_git_cgroup_it_created() {
    let _serial = RUNS_ROOT.lock().await;
    let root = match CgroupRoot::ensure() {
        Ok(root) => root,
        Err(error) => {
            let message = error.to_string();
            assert!(
                message.contains("cgroup v2 delegation unavailable"),
                "unexpected cgroup setup failure: {message}"
            );
            akort_daemon_kernel::test_support::without_rig(message);
            return;
        }
    };
    let runtime = MeshRuntime::new(Arc::new(SystemBootClock));
    let launcher = LaneLauncher::new(&runtime)
        .expect("launcher")
        .with_shim(vec![
            env!("CARGO_BIN_EXE_akortd").into(),
            "__lane-shim".into(),
        ]);
    let run_id = format!("git-{}", uuid::Uuid::now_v7().simple());
    let cgroup = root.runs.join(format!("run-{run_id}"));
    let control = run("ctl-");
    let _control_child = occupied(&control);

    let barrier = runtime
        .failpoints()
        .barrier(Point::LaneProcessAfterSpawnBeforeGate);
    let spawn: ShimSpawn = Box::new(|prefix| {
        let (shim, rest) = prefix.split_first().expect("shim prefix");
        let child = tokio::process::Command::new(shim)
            .args(rest)
            .args(["/bin/sh", "-c", "exec sleep 600"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        Ok(ContainedChild {
            child,
            mode: ContainmentMode::Contained,
        }
        .into())
    });
    let limits = RunLimits {
        memory_bytes: 256 * 1024 * 1024,
        pids: 64,
        cpu_millicores: 1000,
        fsize_bytes: None,
        nofile: Some(256),
    };
    // Cancelled after the shim joined its cgroup and before the gate: unledgered, yet once unreapable in-process.
    {
        let launch = launcher.launch(&NoLedger, &run_id, &limits, spawn);
        tokio::pin!(launch);
        tokio::select! {
            result = &mut launch => panic!("launch settled past the barrier: {result:?}"),
            () = barrier.reached() => {}
        }
        assert!(
            cgroup.is_dir(),
            "the cancelled launch never made its cgroup"
        );
    }
    let run_cgroup = RunCgroup::at(&cgroup).expect("run cgroup");

    let reaped = LaneLauncher::reap_orphan_git_runs(&HashSet::new())
        .await
        .expect("same-process boot sweep");
    assert!(
        reaped >= 1,
        "the same-process boot sweep did not reap the cancelled git cgroup"
    );
    assert!(
        !run_cgroup.exists(),
        "the cancelled unledgered git cgroup survived a same-process boot"
    );
    assert!(
        control.exists(),
        "the sweep touched a foreign non-git cgroup"
    );
    drop(_control_child);
    std::fs::remove_dir(&control).expect("rmdir control");
}
