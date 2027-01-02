use chrono::TimeZone;

use super::*;
use crate::storage::run_detached;

fn in_tx(check: impl FnOnce(&mut Tx)) {
    let now = Utc.timestamp_opt(0, 0).unwrap();
    run_detached(&mut DaemonState::default(), "env", now, |tx| {
        check(tx);
        Ok(())
    })
    .expect("ledger")
    .expect("accepted");
}

fn put_agent(tx: &mut Tx, id: &str) {
    tx.put(v1::Agent {
        r#ref: Some(tx.make_ref("agents", id, 1)),
        ..Default::default()
    });
}

#[test]
fn a_holder_that_is_no_agent_has_no_known_sessions() {
    in_tx(|tx| {
        put_agent(tx, "agent-a");
        tx.put(v1::PlanNode {
            id: "lane".into(),
            ..Default::default()
        });
        let held = |tx: &Tx, ids: &[&str]| {
            let ids: Vec<String> = ids.iter().map(|id| (*id).to_owned()).collect();
            held_sessions(tx, &ids)
        };
        assert_eq!(held(tx, &["agent-a"]), Some(Vec::new()));
        assert_eq!(held(tx, &["lane", "agent-a"]), Some(Vec::new()));
        for unknown in [&["dispatch-1"][..], &["lane"], &["lane", "agent-b"], &[]] {
            assert_eq!(held(tx, unknown), None, "{unknown:?}");
        }
    });
}

#[test]
fn sandboxes_cover_only_a_roster_they_recorded() {
    let known = |inits: Vec<SandboxInit>| LeaseScope {
        scope_id: "s".into(),
        state: crate::state::LeaseScopeState::Withdrawn,
        created: true,
        covered: false,
        granted_revision: 0,
        parent: None,
        reservations: Default::default(),
        members: Default::default(),
        granted_agents: vec!["agent-a".into()],
        moved: false,
        sandboxes: HeldSandboxes::Known(inits),
    };
    let init = SandboxInit {
        session: member_key(1, "procfs:b:1"),
        pid: 2,
        start_identity: "procfs:b:2".into(),
    };
    let (outer, inner) = (init.session.clone(), member_key(2, "procfs:b:2"));
    let other = member_key(3, "procfs:b:3");
    let one = known(vec![init]);
    assert!(sandboxes_cover(&one, &[outer.clone(), inner.clone()]));
    assert!(
        !sandboxes_cover(&one, std::slice::from_ref(&outer)),
        "init unseen"
    );
    assert!(!sandboxes_cover(&one, &[outer, inner, other.clone()]));
    let none = known(Vec::new());
    assert!(sandboxes_cover(&none, &[]));
    assert!(!sandboxes_cover(&none, &[other]));
    for sandboxes in [HeldSandboxes::Pending, HeldSandboxes::Incomplete] {
        let undecided = LeaseScope {
            sandboxes,
            ..none.clone()
        };
        assert!(!sandboxes_cover(&undecided, &[]));
    }
}

#[cfg(target_os = "linux")]
mod sandbox {
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};

    use super::super::super::{Liveness, ProcfsHost, SignalOutcome, signal_verified};
    use super::super::*;

    fn wait_for<T>(what: &str, mut probe: impl FnMut() -> Option<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(found) = probe() {
                return found;
            }
            assert!(Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// A shell that detaches a background process, in its own PID namespace; `None` (logged skip) without bwrap.
    fn sandboxed() -> Option<Child> {
        let bwrap = |script: &str| {
            let mut command = Command::new("bwrap");
            command
                .args(["--unshare-user", "--unshare-pid", "--die-with-parent"])
                .args(["--ro-bind", "/", "/", "--proc", "/proc", "--dev", "/dev"])
                .args(["sh", "-c", script])
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            command
        };
        if !bwrap("true").status().is_ok_and(|status| status.success()) {
            akort_daemon_kernel::test_support::without_rig("bubblewrap unavailable");
            return None;
        }
        let script = "setsid sleep 300 & exec sleep 300";
        Some(bwrap(script).spawn().expect("spawn sandbox"))
    }

    fn children(pid: u32) -> Vec<u32> {
        let path = format!("/proc/{pid}/task/{pid}/children");
        let text = std::fs::read_to_string(path).unwrap_or_default();
        text.split_whitespace()
            .filter_map(|pid| pid.parse().ok())
            .collect()
    }

    #[test]
    fn the_init_of_a_real_sandbox_is_found_and_ending_it_ends_a_detached_process() {
        let Some(mut child) = sandboxed() else {
            return;
        };
        let outer = child.id();
        let identity = ProcfsHost::start_identity(outer).expect("identity");
        let (init, start) = wait_for("no init found", || {
            ProcfsHost.sandbox_init(outer, &identity)
        });
        assert_ne!(init, outer);
        assert_eq!(ProcfsHost.sandbox_init(outer, "procfs:other:1"), None);
        let inside = wait_for("nothing runs inside", || {
            let mut found = children(init);
            for pid in found.clone() {
                found.extend(children(pid));
            }
            (found.len() >= 2).then_some(found)
        });
        let inside: Vec<(u32, String)> = inside
            .into_iter()
            .filter_map(|pid| Some((pid, ProcfsHost::start_identity(pid)?)))
            .collect();

        let killed = signal_verified(init, &start, rustix::process::Signal::KILL);
        assert_eq!(killed, SignalOutcome::Signaled);
        child.wait().expect("reap");
        wait_for("the init never went", || {
            (ProcfsHost.inspect(init, &start) == Liveness::Exited).then_some(())
        });
        for (pid, identity) in inside {
            assert_ne!(
                ProcfsHost.inspect(pid, &identity),
                Liveness::Alive,
                "{pid} outlived its sandbox"
            );
        }
    }

    #[test]
    fn an_uncontained_process_has_no_init() {
        let mut child = Command::new("sleep").arg("300").spawn().expect("sleep");
        let identity = ProcfsHost::start_identity(child.id()).expect("identity");
        assert_eq!(ProcfsHost.sandbox_init(child.id(), &identity), None);
        child.kill().expect("kill");
        child.wait().expect("reap");
    }
}
