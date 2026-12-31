//! T54 (c), (d): a lane that changes hands while its lease is taken back. Neither owner's sessions are ended, and
//! only a person releases the lease.

use akort_daemon_containment::process::cgroup;
use akort_daemon_containment::process::session_proof::ScopeEnd;
use akort_daemon_kernel::state::LeaseScopeState;

use super::lease_rig::{Rig, session};
use super::*;

const LANE: &str = "lane-moves";
const OLD: &str = "agent-old-owner";
const NEW: &str = "agent-new-owner";

/// Ways a lane leaves its owner; the last one ends at the old owner again.
#[derive(Debug, Clone, Copy)]
enum Move {
    PlanEdit,
    Adopted,
    ThereAndBack,
}

const MOVES: [Move; 3] = [Move::PlanEdit, Move::Adopted, Move::ThereAndBack];

async fn lane_rig(name: &str, delegated: bool) -> Rig {
    let rig = Rig::open(name, delegated).await;
    rig.agent(OLD).await;
    rig.agent(NEW).await;
    add_lane(&rig.daemon, LANE, OLD).await;
    rig
}

async fn hand_over(rig: &Rig, how: Move) {
    match how {
        Move::PlanEdit => set_owner(&rig.daemon, LANE, NEW).await,
        Move::Adopted => rig.adopt(LANE, NEW).await,
        Move::ThereAndBack => {
            rig.adopt(LANE, NEW).await;
            rig.adopt(LANE, OLD).await;
        }
    }
}

#[tokio::test]
async fn both_owners_sessions_survive_however_and_whenever_the_lane_moves() {
    for how in MOVES {
        for before_the_revocation in [true, false] {
            let why = format!("{how:?}, before the revocation: {before_the_revocation}");
            let rig = lane_rig("lease-moves-rows", false).await;
            rig.running(OLD, 100, Some(101)).await;
            rig.running(NEW, 200, Some(201)).await;
            let (lease_id, fence) = rig.grant(LANE).await;
            if before_the_revocation {
                hand_over(&rig, how).await;
            }
            let fence = rig.revoke(&lease_id, fence).await;
            if !before_the_revocation {
                hand_over(&rig, how).await;
            }
            assert_eq!(rig.drain().await.retries_pending, 1, "{why}");
            assert!(rig.host.killed().is_empty(), "{why}");
            assert!(rig.scopes.nothing_ended(), "{why}");
            confirm_blocked(&rig.daemon, &lease_id, fence, &why).await;

            rig.host.exit(100);
            rig.host.exit(101);
            assert_eq!(rig.drain().await.retries_pending, 0, "{why}");
            assert!(rig.held(&lease_id), "a moved lease has no proof: {why}");
            assert!(rig.host.runs(200) && rig.host.runs(201), "{why}");
            let markers = rig.markers();
            assert_eq!(markers.len(), 1, "told once: {markers:?}, {why}");
            assert!(markers[0].contains("given to another agent"), "{markers:?}");
            rig.confirm(&lease_id, fence).await;
            shutdown(rig.daemon.clone());
        }
    }
}

#[tokio::test]
async fn sessions_without_a_process_row_are_named_and_attested_never_ended() {
    for how in MOVES {
        let rig = lane_rig("lease-moves-attested", false).await;
        rig.session(session(OLD, "opencode", HandleState::Warm))
            .await;
        rig.session(session(NEW, "codex", HandleState::Warm)).await;
        rig.scopes
            .answers
            .lock()
            .unwrap()
            .push_back(ScopeEnd::Empty);
        let (lease_id, fence) = rig.grant(LANE).await;
        let fence = rig.revoke(&lease_id, fence).await;
        hand_over(&rig, how).await;
        rig.drain().await;
        assert!(
            rig.scopes.nothing_ended(),
            "end_all is never asked: {how:?}"
        );
        assert!(rig.held(&lease_id), "{how:?}");
        let markers = rig.markers();
        assert!(
            markers[0].contains(&format!("opencode session of {OLD}")),
            "{markers:?}"
        );
        // Back at the old owner, the plan no longer says that another agent had the lane.
        if !matches!(how, Move::ThereAndBack) {
            assert!(
                markers[0].contains(&format!("codex session of {NEW}")),
                "{markers:?}"
            );
        }
        rig.confirm(&lease_id, fence).await;
        shutdown(rig.daemon.clone());
    }
}

#[tokio::test]
async fn a_populated_scope_is_never_killed_and_blocks_the_confirmation() {
    let rig = lane_rig("lease-moves-populated", true).await;
    let (lease_id, fence) = rig.grant(LANE).await;
    let scope_id = rig.scope(&lease_id).scope_id;
    rig.scopes.populate(&scope_id, true);
    rig.adopt(LANE, NEW).await;
    rig.write(|tx| {
        assert!(cgroup::reserve(tx, NEW, "attempt-new", true).is_none());
    })
    .await;
    let fence = rig.revoke(&lease_id, fence).await;

    assert_eq!(rig.drain().await.retries_pending, 1, "Busy is retried");
    assert!(rig.scopes.nothing_ended() && rig.scopes.present(&scope_id));
    confirm_blocked(&rig.daemon, &lease_id, fence, "the scope is populated").await;

    rig.scopes.populate(&scope_id, false);
    assert_eq!(rig.drain().await.retries_pending, 0);
    assert_eq!(rig.scope(&lease_id).state, LeaseScopeState::Removed);
    assert!(rig.scopes.nothing_ended());
    rig.confirm(&lease_id, fence).await;
    shutdown(rig.daemon.clone());
}

/// The old owner's launch was authorized but has not joined: no process row shows it.
#[tokio::test]
async fn an_empty_scope_with_a_paused_launch_goes_before_a_confirmation() {
    let rig = lane_rig("lease-moves-paused", true).await;
    let (lease_id, fence) = rig.grant(LANE).await;
    let scope_id = rig.scope(&lease_id).scope_id;
    rig.write(|tx| {
        assert!(cgroup::reserve(tx, OLD, "attempt-old", true).is_some());
    })
    .await;
    rig.adopt(LANE, NEW).await;
    let fence = rig.revoke(&lease_id, fence).await;
    confirm_blocked(&rig.daemon, &lease_id, fence, "the scope still exists").await;
    rig.drain().await;
    assert!(!rig.scopes.present(&scope_id) && rig.scopes.nothing_ended());
    rig.write(|tx| {
        assert!(!cgroup::authorized(tx.state(), "attempt-old"), "voided");
    })
    .await;
    assert!(rig.held(&lease_id));
    rig.confirm(&lease_id, fence).await;
    shutdown(rig.daemon.clone());
}

#[tokio::test]
async fn a_lead_that_adopts_its_own_lane_keeps_the_proof() {
    let rig = lane_rig("lease-moves-own", false).await;
    rig.running(OLD, 100, Some(101)).await;
    let (lease_id, fence) = rig.grant(LANE).await;
    rig.adopt(LANE, OLD).await;
    assert!(!rig.scope(&lease_id).moved);
    rig.revoke(&lease_id, fence).await;
    rig.drain().await;
    assert_eq!(rig.host.killed(), vec![100, 101]);
    rig.drain().await;
    assert!(!rig.held(&lease_id), "released by proof");
    assert_promoted(&rig.daemon);
    shutdown(rig.daemon.clone());
}

/// T54 (d). Was `each_retry_rebinds_processes_registered_to_the_current_owner`.
#[tokio::test]
async fn a_lane_that_moves_between_two_attempts_gets_no_further_signal() {
    for how in MOVES {
        let rig = lane_rig("lease-moves-between", false).await;
        rig.running(OLD, 100, Some(101)).await;
        rig.running(NEW, 200, Some(201)).await;
        let (lease_id, fence) = rig.grant(LANE).await;
        let fence = rig.revoke(&lease_id, fence).await;
        rig.host.refuse_signals(101);
        assert_eq!(rig.drain().await.retries_pending, 1);
        assert_eq!(rig.host.killed(), vec![100], "the first attempt signalled");

        hand_over(&rig, how).await;
        rig.host.killed.lock().unwrap().clear();
        rig.drain().await;
        rig.drain().await;
        assert!(rig.host.killed().is_empty(), "{how:?}");
        assert!(rig.host.runs(200) && rig.host.runs(201), "{how:?}");
        confirm_blocked(&rig.daemon, &lease_id, fence, "the old sandbox runs").await;

        rig.host.exit(101);
        rig.drain().await;
        rig.confirm(&lease_id, fence).await;
        assert!(rig.host.runs(200), "the new owner runs on");
        shutdown(rig.daemon.clone());
    }
}

/// Was `confirm_quiesced_rechecks_current_local_registrations`.
#[tokio::test]
async fn a_confirmation_needs_a_fresh_look_after_a_move_but_not_the_new_owners_end() {
    let rig = lane_rig("lease-moves-recheck", false).await;
    rig.running(NEW, 200, Some(201)).await;
    rig.session(session(OLD, "opencode", HandleState::Hibernated))
        .await;
    let (lease_id, fence) = rig.grant(LANE).await;
    let fence = rig.revoke(&lease_id, fence).await;
    rig.drain().await;
    assert!(rig.held(&lease_id), "parked for the Owner");

    set_owner(&rig.daemon, LANE, NEW).await;
    confirm_blocked(&rig.daemon, &lease_id, fence, "seen under the old owner").await;
    assert_accepted(&force(&rig.daemon, &lease_id, fence, false).await);
    rig.drain().await;
    rig.confirm(&lease_id, fence).await;
    assert!(rig.host.killed().is_empty() && rig.host.runs(200));
    shutdown(rig.daemon.clone());
}

/// Was in `leases.rs` under the same name: a rearm of a moved lease looks again, and signals nobody.
#[tokio::test]
async fn a_rearm_wakes_the_worker_without_a_timer() {
    const OLD_PID: u32 = 918_001;
    const NEW_PID: u32 = 918_000;
    const IDLE_PID: u32 = 918_100;
    let dir = TestDir::new("lease-rearm-wake");
    let daemon = open_seeded(&dir, clock());
    add_lane(&daemon, "lane-wake", "agent-rev-owner-a").await;
    for (id, agent, pid) in [
        ("proc-a", "agent-rev-owner-a", OLD_PID),
        ("proc-b", "agent-rev-owner-b", NEW_PID),
        ("proc-idle", "agent-rev-z", IDLE_PID),
    ] {
        register(&daemon, id, agent, pid, 8, ids::ENV_LOCAL).await;
    }
    let table = Arc::new(Table::default());
    table.spawn(NEW_PID, 8);
    let (lease_id, fence) = forced_rig(&daemon, "lane-wake").await;
    drain(&daemon, &table, true).await;
    assert!(revoking(&lease(&daemon, &lease_id).expect("parked")));
    set_owner(&daemon, "lane-wake", "agent-rev-owner-b").await;

    let (seen_tx, mut seen_rx) = tokio::sync::mpsc::unbounded_channel();
    let (idle_tx, mut idle_rx) = tokio::sync::mpsc::unbounded_channel();
    let mut passed = false;
    table.script(move |event, _| match event {
        Event::Inspect(pid) => {
            passed |= pid == IDLE_PID;
            let _ = seen_tx.send(pid);
        }
        Event::Idle if passed => {
            let _ = idle_tx.send(());
        }
        _ => {}
    });
    // A pass that settles at once leaves the worker idle with no timer, so only the rearm's own notify runs the next.
    let worker = spawn_process_effects_worker(daemon.clone(), table.clone(), table.clone());
    assert_accepted(&kill_request(&daemon, "proc-idle", 8).await);
    let limit = Duration::from_secs(10);
    let first = tokio::time::timeout(limit, seen_rx.recv()).await;
    assert_eq!(first.expect("the worker ran a pass"), Some(IDLE_PID));
    let idle = tokio::time::timeout(limit, idle_rx.recv()).await;
    idle.expect("the worker went idle").expect("idle");

    assert_accepted(&force(&daemon, &lease_id, fence, false).await);
    let next = tokio::time::timeout(limit, seen_rx.recv()).await;
    assert_eq!(
        next.expect("the rearm commit woke the worker"),
        Some(OLD_PID),
        "it looks at the old owner's process only"
    );
    daemon.shutdown();
    let exited = tokio::time::timeout(limit, worker).await;
    exited.expect("worker exits on shutdown").expect("join");
    assert!(
        table.killed().is_empty(),
        "the new owner is never signalled"
    );
}

/// Moved from `leases.rs`: the grant proved the old owner cold; the new owner's session never was in the scope.
#[tokio::test]
async fn coverage_is_void_after_lane_reassignment() {
    let rig = lane_rig("lease-scope-reassigned", true).await;
    rig.session(session(NEW, "codex", HandleState::Warm)).await;
    let (lease_id, fence) = rig.grant(LANE).await;
    assert!(rig.scope(&lease_id).covered);

    set_owner(&rig.daemon, LANE, NEW).await;
    rig.write(|tx| {
        let joined = cgroup::reserve(tx, NEW, "attempt-new", true);
        assert!(joined.is_none(), "no join on a void proof");
    })
    .await;
    let fence = rig.revoke(&lease_id, fence).await;
    rig.drain().await;
    assert_eq!(rig.scope(&lease_id).state, LeaseScopeState::Removed);
    assert!(
        rig.scopes.nothing_ended(),
        "a plain rmdir, never cgroup.kill"
    );
    assert!(rig.held(&lease_id));
    rig.confirm(&lease_id, fence).await;
    shutdown(rig.daemon.clone());
}
