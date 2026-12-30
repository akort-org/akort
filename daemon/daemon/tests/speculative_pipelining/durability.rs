//! Acceptance group 5: every obligation, refusal and open move survives the daemon, and a crash converges.

use akort_daemon_kernel::pipelining::{Move, PipeliningState, ReconcileReason, ReconcileState};
use akort_daemon_supervisor::plan_engine::pipelining::worker::{self, StopAt};
use akort_proto::v1::IssueCode;

use super::roles::Reviewer;
use super::support::*;
use crate::common::{assert_accepted, assert_rejected};

fn pipelining_state(world: &World) -> PipeliningState {
    let state = world.daemon.read(|s| s.internal.pipelining.clone());
    PipeliningState::clone(&state)
}

fn restart(world: &mut World) -> PipeliningState {
    let before = pipelining_state(world);
    world.restart();
    assert_eq!(pipelining_state(world), before);
    before
}

/// 6a
#[tokio::test]
async fn state_survives_restart() {
    let (mut world, c1) = World::stacked("pipe-6a", seam(N, &[N_FILE])).await;
    let c2 = world.commit(N, &[(N_FILE, "n\n")]);
    let launched = restart(&mut world);
    assert_eq!(launched.edge_policies.len(), 1);
    assert_eq!(launched.mark(P).expect("mark").sha, c1);
    assert_blocked(&world.mark_done(N).await, "lane_blockers");

    world.mark(N, &c2).await;
    let f1 = world.commit(P, &[(P_FILE, "final\n")]);
    world.finish(P, &f1).await;
    let waiting = world.reconcile_rows("state = 'pending'");
    assert!(waiting > 0);
    restart(&mut world);
    assert_eq!(world.reconcile_rows("state = 'pending'"), waiting);
    let gate = world.gate(N).await;
    let reason = "speculative_reconcile_pending".to_owned();
    assert!(gate.contains(&reason), "{gate:?}");
    world.drain().await;
    let moved = world.clean_tip(N);
    world.assert_reconciled(N, P, &f1, &moved);

    world.publish(P, 1).await;
    world.drain().await;
    let settled = restart(&mut world);
    assert_eq!(settled.baselines[N].sha, f1);
    let refusal = world.refusal(N, P);
    assert_eq!(refusal.reason, ReconcileReason::ContractBumped);
    assert_eq!(refusal.bumped_contracts.len(), 1);
    assert_eq!(world.dep(N, P).bump.expect("observed").observed_tip, moved);
    let gate = world.gate(N).await;
    assert!(
        gate.contains(&"speculative_contract_bumped".to_owned()),
        "{gate:?}"
    );
}

struct Crash {
    world: World,
    reviewer: Reviewer,
    c2: String,
    f1: String,
    open: Move,
}

/// The daemon dies at `stop` while it moves an attested lane whose reviewer is still at work.
async fn crashed(name: &str, stop: StopAt, approved: bool) -> Crash {
    let (mut world, _) = World::stacked(name, lane(N, &[N_FILE])).await;
    let c2 = world.commit(N, &[(N_FILE, "n\n")]);
    world.link_pr(N, 2).await;
    world.push(2, &c2).await;
    assert!(world.verify(N, &c2, None).await.passed);
    if approved {
        world.approve(N, &c2).await;
    }
    world.drain().await;
    let reviewer = world.reviewer(N, "in-flight", &c2).await;
    let f1 = world.commit(P, &[(P_FILE, "final\n")]);
    world.finish(P, &f1).await;
    assert!(world.run(stop).await.is_some());
    let mut state = restart(&mut world);
    let open = state.moves.remove(N).expect("the move is journaled");
    assert_eq!(open.old_tip, c2);
    Crash {
        world,
        reviewer,
        c2,
        f1,
        open,
    }
}

impl Crash {
    async fn assert_blocked_by_the_move(&self) {
        let gate = self.world.gate(N).await;
        let reason = "speculative_move_in_progress".to_owned();
        assert!(gate.contains(&reason), "{gate:?}");
        let landing = self.world.land(N, &self.c2).await;
        assert_blocked(&landing, "lane_blockers");
    }

    async fn recover(&self) {
        let recovered = within(worker::recover(&self.world.daemon)).await;
        recovered.expect("recover");
        let gate = self.world.gate(N).await;
        let reason = "speculative_move_in_progress".to_owned();
        assert!(!gate.contains(&reason), "{gate:?}");
    }

    /// One merge commit, no trace of the older evidence, and the lane lands on fresh evidence only.
    async fn assert_converged(&self) {
        let world = &self.world;
        let moved = world.clean_tip(N);
        world.assert_reconciled(N, P, &self.f1, &moved);
        let parents = world.git(N, &["show", "-s", "--format=%P", &moved]);
        assert_eq!(parents, format!("{} {}", self.c2, self.f1));
        let merges = world.git(N, &["rev-list", "--merges", N]);
        assert_eq!(merges, moved, "one merge commit");
        assert_eq!(world.attestation(N), None);
        assert_eq!(world.node(N).verdict, None);
        let late = world.submit_review(&self.reviewer).await;
        assert_rejected(&late, IssueCode::RevisionConflict);
        assert_eq!(world.node(N).verdict, None, "a stale approval is refused");

        assert_blocked(&world.land(N, &self.c2).await, "lane_blockers");
        world.push(2, &moved).await;
        assert!(world.verify(N, &moved, None).await.passed);
        world.drain().await;
        let next = world.reviewer(N, "next", &moved).await;
        assert_accepted(&world.submit_review(&next).await);
        world.land_now(N, 2, &moved).await;
    }
}

/// 6b
#[tokio::test]
async fn crash_after_journal() {
    for approved in [false, true] {
        let crash = crashed("pipe-6b", StopAt::Journaled, approved).await;
        assert_eq!(crash.world.clean_tip(N), crash.c2, "git never ran");
        crash.assert_blocked_by_the_move().await;
        crash.recover().await;
        assert_eq!(crash.world.clean_tip(N), crash.c2);
        assert_eq!(crash.world.dep(N, P).state, ReconcileState::None);
        crash.world.drain().await;
        crash.assert_converged().await;
    }
}

/// 6c
#[tokio::test]
async fn crash_after_ref_move() {
    for approved in [false, true] {
        let crash = crashed("pipe-6c", StopAt::RefMoved, approved).await;
        assert_eq!(crash.world.clean_tip(N), crash.open.new_tip);
        crash.assert_blocked_by_the_move().await;
        crash.recover().await;
        crash.world.drain().await;
        assert_eq!(crash.world.clean_tip(N), crash.open.new_tip);
        crash.assert_converged().await;
    }
}

/// 6d
#[tokio::test]
async fn commit_on_top_of_an_interrupted_move() {
    let crash = crashed("pipe-6d", StopAt::RefMoved, true).await;
    let world = &crash.world;
    let on_top = world.commit(N, &[(N_FILE, "n\nlater\n")]);
    crash.recover().await;
    let refusal = world.refusal(N, P);
    assert_eq!(refusal.reason, ReconcileReason::MoveInterrupted);
    for sha in [&crash.open.old_tip, &crash.open.new_tip, &on_top] {
        assert!(refusal.detail.contains(sha.as_str()), "{}", refusal.detail);
    }
    assert_eq!(world.attestation(N), None);
    assert_eq!(world.node(N).verdict, None);
    assert_blocked(&world.land(N, &on_top).await, "lane_blockers");

    world.drain().await;
    assert_eq!(world.clean_tip(N), on_top);
    world.assert_reconciled(N, P, &crash.f1, &on_top);
    world.push(2, &on_top).await;
    world.evidence(N, &on_top, None).await;
    world.drain().await;
    world.land_now(N, 2, &on_top).await;
}
