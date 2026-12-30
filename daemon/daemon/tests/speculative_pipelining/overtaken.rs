//! What changes between a request, its plan and its commit wins; the overtaken run writes nothing.

use std::fs::{File, OpenOptions};
use std::future::poll_fn;
use std::pin::Pin;
use std::process::Command;
use std::task::Poll;

use akort_daemon_kernel::pipelining::ReconcileReason;
use akort_daemon_supervisor::plan_engine::pipelining::worker::{self, StopAt};

use super::support::*;

/// Polls `work` until `reached` holds; it makes no progress until it is awaited again.
async fn pause_at<T>(work: &mut (impl Future<Output = T> + Unpin), reached: impl Fn() -> bool) {
    let paused = poll_fn(|cx| {
        let ended = Pin::new(&mut *work).poll(cx).is_ready();
        assert!(!ended, "the run ended before it could be paused");
        if reached() {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    });
    within(paused).await;
}

/// The run has planned a new baseline and is about to check that the lane held still.
fn planned(world: &World) -> bool {
    let refs = world.main.join(".git/refs/akort/baseline");
    std::fs::read_dir(refs).is_ok_and(|mut refs| refs.next().is_some())
}

/// Starts the next run, lets `change` happen once it has planned, then lets it finish.
async fn change_while_planning(world: &World, change: impl Future<Output = ()>) {
    let mut run = Box::pin(worker::run_one(&world.daemon, StopAt::Settled));
    pause_at(&mut run, || planned(world)).await;
    change.await;
    within(run).await.expect("run").expect("claimed");
}

fn no_open_move(world: &World) -> bool {
    world
        .daemon
        .read(|s| s.internal.pipelining.moves.is_empty())
}

fn pending(world: &World) -> i64 {
    world.reconcile_rows("state = 'pending'")
}

/// 4e
#[tokio::test]
async fn stale_explicit_request_acknowledges_nothing() {
    let (world, _) = World::stacked("pipe-4e", seam(N, &[N_FILE])).await;
    let c2 = world.commit(N, &[(N_FILE, "for v1\n")]);
    world.publish(P, 1).await;
    world.drain().await;
    assert_eq!(world.dep(N, P).bump.expect("observed").observed_tip, c2);

    let overtaken = |names: [&str; 2]| {
        let dep = world.dep(N, P);
        assert_eq!(dep.consumed_contracts[&api(P)], 1);
        let refusal = world.refusal(N, P);
        assert_eq!(refusal.reason, ReconcileReason::ContractBumped);
        for name in names {
            assert!(refusal.detail.contains(name), "{name}: {}", refusal.detail);
        }
    };
    let c3 = world.commit(N, &[(N_FILE, "for v2\n")]);
    let asked = world.ask(N).await;
    let c4 = world.commit(N, &[(N_FILE, "not seen by the call\n")]);
    assert_eq!(world.run(StopAt::Settled).await, Some(asked));
    overtaken([&c3, &c4]);

    let asked = world.ask(N).await;
    world.publish(P, 2).await;
    assert_eq!(world.run(StopAt::Settled).await, Some(asked));
    overtaken(["v1->v2", "v1->v3"]);
    world.drain().await;
    assert_eq!(world.dep(N, P).consumed_contracts[&api(P)], 1);
    assert_blocked(&world.mark_done(N).await, "lane_blockers");

    world.commit(N, &[(N_FILE, "for v3\n")]);
    world.reconcile(N).await;
    let dep = world.dep(N, P);
    assert_eq!((dep.consumed_contracts[&api(P)], dep.bump), (3, None));
}

/// 4e as extended by M2: the branch is rewound while the acknowledging run plans.
#[tokio::test]
async fn a_rewind_during_planning_acknowledges_nothing() {
    let (world, _) = World::stacked("pipe-4e2", seam(N, &[N_FILE])).await;
    let c2 = world.commit(N, &[(N_FILE, "for v1\n")]);
    world.publish(P, 1).await;
    let f1 = world.commit(P, &[(P_FILE, "final\n")]);
    world.finish(P, &f1).await;
    world.drain().await;
    let c3 = world.commit(N, &[(N_FILE, "for v2\n")]);
    let before = world.dep(N, P);
    world.ask(N).await;
    let rewind = async { drop(world.git(N, &["reset", "-q", "--hard", &c2])) };
    change_while_planning(&world, rewind).await;
    assert_eq!(world.dep(N, P), before, "nothing acknowledged or settled");
    assert_eq!(world.clean_tip(N), c2);
    assert!(no_open_move(&world));
    assert_eq!(pending(&world), 1);

    world.drain().await;
    assert_eq!(world.clean_tip(N), c2);
    let refusal = world.refusal(N, P);
    assert_eq!(refusal.reason, ReconcileReason::ContractBumped);
    for tip in [&c2, &c3] {
        assert!(refusal.detail.contains(tip.as_str()), "{}", refusal.detail);
    }
    assert_eq!(world.dep(N, P).consumed_contracts[&api(P)], 1);

    world.git(N, &["reset", "-q", "--hard", &c3]);
    world.reconcile(N).await;
    let moved = world.clean_tip(N);
    world.assert_reconciled(N, P, &f1, &moved);
    assert!(world.contains(&moved, &c3));
}

/// A second clone that has the lane's branch too.
fn clone_repo(world: &World) -> std::path::PathBuf {
    let clone = world.dir.path().join("clone");
    git(&world.main, &["clone", "-q", ".", shown(&clone)]);
    git(&clone, &["branch", N, &format!("origin/{N}")]);
    clone
}

/// 6e
#[tokio::test]
async fn edits_during_planning_move_nothing() {
    for rebind in [false, true] {
        let (world, _) = World::stacked("pipe-6e", seam(N, &[N_FILE])).await;
        let c2 = world.commit(N, &[(N_FILE, "n\n")]);
        let other = world.dir.path().join("lane other");
        let args = ["worktree", "add", "-q", "-b", "other", shown(&other), &c2];
        git(&world.main, &args);
        let clone = clone_repo(&world);
        let f1 = world.commit(P, &[(P_FILE, "final\n")]);
        world.finish(P, &f1).await;
        let before = world.dep(N, P);
        assert_eq!(pending(&world), 1);
        let edit = async {
            if rebind {
                world.bind(&clone).await;
            } else {
                world.edit(N, "worktree", shown(&other)).await;
            }
        };
        change_while_planning(&world, edit).await;
        assert_eq!(world.dep(N, P), before, "rebind: {rebind}");
        assert!(no_open_move(&world));
        assert_eq!(pending(&world), 1, "it is planned again");
        assert_eq!(world.clean_tip(N), c2);
        assert_eq!(world.tip("other"), c2);
        assert_eq!(git(&clone, &["rev-parse", N]), c2);

        world.bind(&world.main).await;
        world.edit(N, "worktree", shown(&world.tree(N))).await;
        world.drain().await;
        let moved = world.clean_tip(N);
        world.assert_reconciled(N, P, &f1, &moved);
        assert_eq!(world.tip("other"), c2);
    }
}

/// Makes every git process that reads the repository's configuration wait for the returned writer.
struct GitGate {
    config: std::path::PathBuf,
    original: String,
    opened: tokio::sync::oneshot::Receiver<File>,
}

impl GitGate {
    fn close(world: &World) -> Self {
        let git_dir = world.main.join(".git");
        let (config, fifo) = (git_dir.join("config"), git_dir.join("gate"));
        let made = Command::new("mkfifo").arg(&fifo).status().expect("mkfifo");
        assert!(made.success());
        let original = std::fs::read_to_string(&config).expect("config");
        let gated = format!("{original}[include]\n\tpath = gate\n");
        std::fs::write(&config, gated).expect("config");
        let (sender, opened) = tokio::sync::oneshot::channel();
        // Opening a FIFO blocks until a reader arrives, so the runtime must never wait for this thread.
        std::thread::spawn(move || {
            let writer = OpenOptions::new().write(true).open(fifo).expect("fifo");
            drop(sender.send(writer));
        });
        Self {
            config,
            original,
            opened,
        }
    }

    fn reopen(&self) {
        std::fs::write(&self.config, &self.original).expect("config");
    }
}

/// 6e: the project is bound to another clone between `mark_done`'s tip read and its decision.
#[tokio::test]
async fn a_rebind_during_mark_done_is_a_revision_conflict() {
    let (world, c1) = World::stacked("pipe-6e2", seam(N, &[N_FILE])).await;
    let c2 = world.commit(N, &[(N_FILE, "n\n")]);
    world.evidence(N, &c2, None).await;
    world.drain().await;
    world.finish(P, &c1).await;
    assert_eq!(world.gate(N).await, [""; 0]);
    let clone = clone_repo(&world);

    let mut gate = GitGate::close(&world);
    let mut done = Box::pin(world.mark_done(N));
    let reading = within(async {
        tokio::select! {
            biased;
            early = &mut done => panic!("decided before git was read: {early}"),
            writer = &mut gate.opened => writer.expect("a git child is waiting"),
        }
    });
    let writer = reading.await;
    gate.reopen();
    world.bind(&clone).await;
    drop(writer);
    let refused = done.await;
    assert_eq!(phase(&refused), "rejected", "{refused}");
    assert_eq!(
        refused["issue"]["code"], "ISSUE_CODE_REVISION_CONFLICT",
        "{refused}"
    );
    assert!(!world.is_done(N));

    world.bind(&world.main).await;
    assert_done(&world.mark_done(N).await);
}
