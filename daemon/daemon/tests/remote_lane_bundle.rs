//! Gate B10 (`remote_lane_bundle`): Pattern A end to end between two daemons over the real mesh
//! transport (TLS + IK on loopback, `peer_router` dials, real peer RPC handlers and writer admission).
//! Both daemons boot through `dispatch::boot_mesh_lanes`, dispatches enter through the DispatchBranch
//! ledger route, and every gate drives the real `host_keys::start` tick on a `FakeBootClock`.
//!
//! Acceptance (each test alone in its own delegated scope):
//! `CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER='systemd-run --user --scope --quiet -p Delegate=yes
//! -p MemoryMax=4G -p MemorySwapMax=0 -p OOMPolicy=continue --' RUSTUP_TOOLCHAIN=1.100.1 timeout 600
//! cargo test -p akort-daemon --features mesh-test-hooks --test remote_lane_bundle -- --test-threads=1`
//! and the same runner with `-p akort-daemon-lanes -p akort-daemon-runtime -p akort-daemon-plan-engine
//! --features mesh-test-hooks --lib -- --test-threads=1 --include-ignored mesh::lane_process mesh::git
//! mesh::worktree_pool mesh::quarantine mesh::bundle mesh::dispatch mesh::promotion mesh::peer_lane
//! mesh::remote_command mesh::policy adopt_evidence_tests`
//! (scoped: other tracks' ignored tests need hardware such as a keyring).
//!
//! Lane scripts commit in the lane (`commit_script`): the lane's slot git is lane-writable and an
//! uncommitted leftover is refused as dirty.
#![cfg(all(target_os = "linux", feature = "mesh-test-hooks"))]

mod common;
#[path = "support/lane_gate.rs"]
mod lane_gate;

use std::time::Duration;

use akort_daemon::mesh::DispatchState;
use akort_daemon::mesh::dispatch;
use akort_daemon::mesh::failpoint::Point;
use akort_daemon::v1;
use lane_gate::{A, B, Gate, OriginCall, PeerCall, Side, When, commit_script, git};

/// The happy path over the real dial path: DispatchBranch → WIP → negotiate → stream → StartRemoteLane
/// on the peer, the lane commits and exits, its signed `out` return reaches the origin's
/// ReturnLaneBundle handler, which quarantines it and promotes; the dispatch completes.
#[tokio::test]
async fn out_return_promotes_end_to_end_over_the_real_mesh_transport() {
    let gate = Gate::new(&commit_script("new.txt")).await;
    let outcome = gate.dispatch_rpc("lane-1").await;
    gate.until_origin(&outcome.dispatch_id, "state = 'completed'")
        .await;
    gate.settled(&outcome.dispatch_id).await;
    let peer: (String, Option<i64>) = (
        gate.peer_state(&outcome.dispatch_id).await,
        gate.peer_col(&outcome.dispatch_id, "exit_code").await,
    );
    assert_eq!(peer.0, "returned", "peer lane: {peer:?}");
    assert_eq!(gate.origin_state(&outcome.dispatch_id).await, "completed");
}

/// A lane that changes nothing returns a signed `NoChange`; a second dispatch of a base the peer's
/// mirror already holds ships an `EmptyDeltaNotice` instead of a bundle, and still runs and returns.
#[tokio::test]
async fn no_change_and_empty_delta_dispatches_complete() {
    let gate = Gate::new("true").await;
    let first = gate.dispatch_rpc("lane-1").await;
    gate.until_origin(&first.dispatch_id, "state = 'no_change'")
        .await;
    gate.settled(&first.dispatch_id).await;
    let packs = || {
        let dir = gate.peer_mirror().join("objects/pack");
        std::fs::read_dir(dir)
            .map(|entries| entries.filter_map(Result::ok).count())
            .unwrap_or(0)
    };
    let before = packs();
    assert!(
        before > 0,
        "the first dispatch shipped a bundle into the peer's per-origin mirror"
    );
    let second = gate.dispatch_rpc("lane-2").await;
    gate.until_origin(&second.dispatch_id, "state = 'no_change'")
        .await;
    gate.settled(&second.dispatch_id).await;
    assert_eq!(
        packs(),
        before,
        "the second dispatch shipped no bundle: an empty delta"
    );
    for id in [&first.dispatch_id, &second.dispatch_id] {
        assert_eq!(gate.peer_state(id).await, "no_change");
        assert_eq!(gate.origin_state(id).await, "no_change");
    }
}

/// The public DispatchBranch route stages the row and the origin dispatcher drives it to the peer:
/// the receipt names the dispatch and its first fence, and the peer admits that exact dispatch.
#[tokio::test]
async fn dispatch_branch_rpc_reaches_the_peer() {
    let gate = Gate::new("true").await;
    let d = gate.dispatch_rpc("lane-1").await;
    assert_eq!(d.fence, 1);
    gate.until_peer(
        &d.dispatch_id,
        "origin_env_id = 'env-gate-a' AND dispatch_fence = 1",
    )
    .await;
    let lane: String = gate.peer_col(&d.dispatch_id, "lane_id").await;
    assert_eq!(lane, "lane-1");
    gate.until_origin(&d.dispatch_id, "state = 'no_change'")
        .await;
    gate.settled(&d.dispatch_id).await;
}

/// A promotion parked after `Reserved` keeps the dispatch's ownership uncertain: a mission handoff
/// (the S8 check it runs) and a same-lane re-dispatch (a fence advance) are refused OWNERSHIP_UNCERTAIN.
#[tokio::test]
async fn reserved_promotion_blocks_handoff_and_fence_advance() {
    let gate = Gate::new(&commit_script("new.txt")).await;
    let barrier = gate
        .a
        .daemon
        .mesh()
        .failpoints()
        .barrier(Point::PromotionAfterReserve);
    let first = gate.dispatch_rpc("lane-1").await;
    barrier.reached().await;
    let (state, promotion): (String, String) = (
        gate.origin_state(&first.dispatch_id).await,
        gate.origin_col(&first.dispatch_id, "promotion_state").await,
    );
    assert_eq!(
        (state.as_str(), promotion.as_str()),
        ("completing", "reserved")
    );
    assert_eq!(
        gate.handoff_check().await,
        Err(Some(v1::IssueCode::OwnershipUncertain))
    );
    let again = gate
        .submit_dispatch(gate.branch_request("lane-1", false))
        .await
        .expect("receipt");
    common::assert_rejected(&again, v1::IssueCode::OwnershipUncertain);
    barrier.release();
    gate.until_origin(&first.dispatch_id, "state = 'completed'")
        .await;
    gate.settled(&first.dispatch_id).await;
}

/// A reserved promotion survives a crash: the origin's boot reconcile settles it (promotion committed,
/// dispatch completed) before the dispatcher serves anything, and Handoff's S8 check then passes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn reopen_settles_reserved_promotions_before_serving_returns() {
    let mut gate = Gate::new(&commit_script("new.txt")).await;
    gate.a
        .daemon
        .mesh()
        .failpoints()
        .crash(Point::PromotionAfterReserve);
    let first = gate.dispatch_rpc("lane-1").await;
    gate.until_origin(&first.dispatch_id, "promotion_state = 'reserved'")
        .await;
    assert_eq!(
        gate.handoff_check().await,
        Err(Some(v1::IssueCode::OwnershipUncertain))
    );
    gate.restart_origin().await;
    gate.until_origin(
        &first.dispatch_id,
        "state = 'completed' AND promotion_state = 'committed'",
    )
    .await;
    assert_eq!(gate.handoff_check().await, Ok(()));
    gate.tick(Side::Peer, Duration::from_secs(61));
    gate.settled(&first.dispatch_id).await;
}

/// A suspend of the origin while the lane holds a live credential: ForceFence parks the dispatch in
/// `PendingCredentialExpiry` (never straight to orphaned), confirmation alone does not clear it, expiry plus
/// confirmation does, and the lane's signed return afterwards is refused as late.
#[tokio::test]
async fn suspend_with_a_live_credential_parks_then_orphans_and_rejects_the_late_bundle() {
    let gate = Gate::new(&format!("sleep 5; {}", commit_script("new.txt"))).await;
    let credential_ttl_ms = 3_600_000;
    let now = gate.a.daemon.mesh().clock().now_ms();
    gate.issue_credential(now + credential_ttl_ms).await;
    let outcome = gate.dispatch("lane-1").await;
    let id = outcome.dispatch_id.clone();
    assert!(["dispatched", "running"].contains(&gate.origin_state(&id).await.as_str()));

    let fence_step = |confirmed: bool, fence: u64| {
        let (id, clock) = (id.clone(), gate.a.daemon.mesh().clock());
        let fence_now = clock.now_ms();
        let host = gate.a.daemon.clone();
        async move {
            host.host(move |tx| dispatch::force_fence_in_tx(tx, &id, fence, confirmed, fence_now))
                .await
                .expect("host")
                .map(|(state, _)| state)
        }
    };

    gate.tick(Side::Origin, Duration::from_millis(700_000));
    let parked = fence_step(false, outcome.fence).await.expect("fence");
    assert_eq!(parked, DispatchState::PendingCredentialExpiry);
    assert_eq!(gate.origin_state(&id).await, "pending_credential_expiry");

    let confirmed_live = fence_step(true, outcome.fence + 1).await.expect("confirm");
    assert_eq!(
        confirmed_live,
        DispatchState::PendingCredentialExpiry,
        "confirmation with a live credential does not clear the park"
    );

    gate.tick(
        Side::Origin,
        Duration::from_millis(credential_ttl_ms as u64),
    );
    let unconfirmed = fence_step(false, outcome.fence + 1).await.expect("expired");
    assert_eq!(
        unconfirmed,
        DispatchState::PendingCredentialExpiry,
        "expiry alone does not clear the park"
    );
    let orphaned = fence_step(true, outcome.fence + 1).await.expect("orphan");
    assert_eq!(orphaned, DispatchState::DispatchOrphanedOnOfflinePeer);
    assert_eq!(
        gate.origin_state(&id).await,
        "dispatch_orphaned_on_offline_peer"
    );

    gate.until_peer(&id, "state = 'returning'").await;
    gate.tick(Side::Peer, Duration::from_secs(61));
    gate.until("the lane's late return reached the origin", || async {
        gate.peer_link.return_calls() >= 1
    })
    .await;
    assert_eq!(
        gate.origin_state(&id).await,
        "dispatch_orphaned_on_offline_peer",
        "the late bundle does not move the origin"
    );
    gate.until_peer(&id, "state = 'failed' AND slot_released_at_ms IS NOT NULL")
        .await;
    assert_eq!(
        gate.origin_state(&id).await,
        "dispatch_orphaned_on_offline_peer",
        "the peer settling on the refusal does not move the origin either"
    );
}

/// A lane agent commits in its own slot git; the commit promotes end to end as an `Out` return: the
/// origin's target ref moves to a head that descends from the dispatched sha and carries the file.
#[tokio::test]
async fn an_in_lane_commit_promotes_end_to_end_as_an_out_return() {
    let gate =
        Gate::new("echo x > f && git add -A && git -c user.name=t -c user.email=t@t commit -qm x")
            .await;
    let d = gate.dispatch_rpc("lane-1").await;
    gate.until_origin(
        &d.dispatch_id,
        "state = 'completed' AND promotion_state = 'committed'",
    )
    .await;
    gate.settled(&d.dispatch_id).await;
    let head: String = gate.origin_col(&d.dispatch_id, "result_head_sha").await;
    let dispatched: String = gate.origin_col(&d.dispatch_id, "dispatched_sha").await;
    let target: String = gate.origin_col(&d.dispatch_id, "target_ref").await;
    assert_ne!(head, dispatched);
    assert_eq!(git(&gate.repo, &["rev-parse", &target]), head);
    assert_eq!(git(&gate.repo, &["show", &format!("{head}:f")]), "x");
    git(
        &gate.repo,
        &["merge-base", "--is-ancestor", &dispatched, &head],
    );
    assert_eq!(gate.peer_state(&d.dispatch_id).await, "returned");
}

/// Uncommitted user changes ride as the WIP base commit, the lane's commit lands on top, and both
/// promote; the user's working tree is untouched.
#[tokio::test]
async fn uncommitted_changes_return_and_promote_wip_plus_peer_commit() {
    let gate = Gate::new(&commit_script("new.txt")).await;
    std::fs::write(gate.repo.join("a.txt"), "wip\n").expect("edit");
    std::fs::write(gate.repo.join("u.txt"), "untracked\n").expect("untracked");
    let d = gate.dispatch_rpc_with("lane-1", true).await;
    gate.until_origin(
        &d.dispatch_id,
        "state = 'completed' AND promotion_state = 'committed'",
    )
    .await;
    gate.settled(&d.dispatch_id).await;
    let head: String = gate.origin_col(&d.dispatch_id, "result_head_sha").await;
    assert_eq!(git(&gate.repo, &["show", &format!("{head}:a.txt")]), "wip");
    assert_eq!(
        git(&gate.repo, &["show", &format!("{head}:u.txt")]),
        "untracked"
    );
    assert_eq!(
        git(&gate.repo, &["show", &format!("{head}:new.txt")]),
        "changed"
    );
    assert_eq!(
        std::fs::read_to_string(gate.repo.join("a.txt")).expect("a"),
        "wip\n"
    );
}

/// A `staging` row committed before a crash is driven by the reopened dispatcher's boot scan.
#[tokio::test]
async fn a_staging_row_committed_before_a_crash_is_driven_after_reopen() {
    let mut gate = Gate::new("true").await;
    let hold = gate.hold_origin_link(OriginCall::Negotiate, When::Before);
    let d = gate.dispatch_rpc("lane-1").await;
    hold.reached().await;
    assert_eq!(gate.origin_state(&d.dispatch_id).await, "staging");
    gate.restart_origin().await;
    gate.until_origin(&d.dispatch_id, "state = 'no_change'")
        .await;
    gate.settled(&d.dispatch_id).await;
    assert_eq!(hold.released(), 0);
}

/// A committed Start that never left the origin is replayed byte for byte after a restart: the snapshot
/// (dispatched sha, attempt, Start bytes) is the one committed before the crash, whatever the user did since.
#[tokio::test]
async fn a_start_committed_but_unsent_is_replayed_with_the_same_snapshot_after_restart() {
    let mut gate = Gate::new("true").await;
    let hold = gate.hold_origin_link(OriginCall::Start, When::Before);
    let d = gate.dispatch_rpc("lane-1").await;
    hold.reached().await;
    let id = d.dispatch_id.clone();
    let start: Vec<u8> = gate.origin_col(&id, "start_request").await;
    let sha: String = gate.origin_col(&id, "dispatched_sha").await;
    let attempt: String = gate.origin_col(&id, "attempt_id").await;
    assert_eq!(gate.origin_state(&id).await, "dispatched");
    std::fs::write(gate.repo.join("later.txt"), "later\n").expect("edit");
    git(&gate.repo, &["add", "-A"]);
    git(&gate.repo, &["commit", "-q", "-m", "later"]);
    gate.restart_origin().await;
    gate.until_origin(&id, "start_acked_at_ms IS NOT NULL OR state = 'no_change'")
        .await;
    assert_eq!(
        gate.origin_col::<Vec<u8>>(&id, "start_request").await,
        start
    );
    assert_eq!(gate.origin_col::<String>(&id, "dispatched_sha").await, sha);
    assert_eq!(gate.peer_col::<String>(&id, "tip_sha").await, sha);
    assert_eq!(gate.peer_col::<String>(&id, "attempt_id").await, attempt);
    gate.until_origin(&id, "state = 'no_change'").await;
    gate.settled(&id).await;
}

/// The Start reply is held open past the origin lease: the origin aborts the start (`start_expired`)
/// and keeps the S8 guards until the peer's exit proof (E3), never on the lease alone; the late Start
/// reply then changes nothing.
#[tokio::test]
async fn a_start_rpc_held_open_past_expiry_keeps_s8_until_proof() {
    let gate = Gate::new("sleep 120").await;
    gate.peer_link.heartbeats_unavailable(true);
    let start_reply = gate.hold_origin_link(OriginCall::Start, When::Reply);
    let d = gate.dispatch_rpc("lane-1").await;
    let id = d.dispatch_id.clone();
    start_reply.reached().await;
    gate.until_peer(&id, "state = 'running'").await;
    assert_eq!(gate.origin_state(&id).await, "dispatched");
    assert!(
        gate.origin_col::<Option<i64>>(&id, "start_acked_at_ms")
            .await
            .is_none()
    );
    let exit_barrier = gate.lanes.hold_before_settle_terminal(&id);
    gate.tick(Side::Origin, lane_gate::LEASE + Duration::from_secs(1));
    exit_barrier.reached().await;
    assert_eq!(start_reply.released(), 0, "the Start reply is still parked");
    assert_eq!(gate.origin_state(&id).await, "cancel_requested");
    assert_eq!(
        gate.origin_col::<String>(&id, "cancel_origin").await,
        "start_expired"
    );
    assert!(
        gate.origin_col::<Option<i64>>(&id, "peer_exit_proven_at_ms")
            .await
            .is_none()
    );
    assert_eq!(
        gate.handoff_check().await,
        Err(Some(v1::IssueCode::OwnershipUncertain))
    );
    exit_barrier.release();
    gate.until_origin(
        &id,
        "peer_exit_proven_at_ms IS NOT NULL AND state = 'failed'",
    )
    .await;
    assert_eq!(gate.handoff_check().await, Ok(()));
    assert_eq!(start_reply.released(), 0, "the Start reply is still parked");
    start_reply.release();
    gate.until("start reply released", || async {
        start_reply.released() == 1
    })
    .await;
    assert_eq!(gate.origin_state(&id).await, "failed");
    assert!(
        gate.origin_col::<Option<i64>>(&id, "start_acked_at_ms")
            .await
            .is_none()
    );
    gate.settled(&id).await;
}

/// B7: the origin is re-paired on the peer under a new key between the peer's admit (the Start is
/// acknowledged) and its launch reservation. The reservation is refused, nothing launches, and the
/// peer durably settles the lane with a NeverLaunched exit notice that lets the origin settle (E3).
#[tokio::test]
async fn a_re_pair_between_peer_admit_and_launch_settles_the_acknowledged_start() {
    let gate = Gate::new("true").await;
    let start = gate.hold_origin_link(OriginCall::Start, When::Before);
    let d = gate.dispatch_rpc("lane-1").await;
    let id = d.dispatch_id.clone();
    start.reached().await;
    let parked = gate.lanes.hold_before_reserve_launch(&id);
    start.release();
    parked.reached().await;
    gate.until_origin(&id, "start_acked_at_ms IS NOT NULL")
        .await;
    assert_eq!(gate.peer_state(&id).await, "starting");
    let mut pin = gate.a.pin();
    pin.ed25519_pub = ed25519_dalek::SigningKey::from_bytes(&[7; 32])
        .verifying_key()
        .to_bytes();
    gate.b
        .daemon
        .host(move |tx| {
            akort_daemon::mesh::revoke_peer_pin(tx, A)?;
            akort_daemon::mesh::pin_peer(tx, &pin, 0)
        })
        .await
        .expect("host")
        .expect("re-pair the origin under a new key");
    parked.release();
    gate.until_peer(&id, "state = 'failed' AND slot_released_at_ms IS NOT NULL")
        .await;
    assert!(
        gate.peer_col::<Option<String>>(&id, "sandbox_cgroup_path")
            .await
            .is_none(),
        "nothing launched"
    );
    gate.until_origin(
        &id,
        "state = 'failed' AND peer_exit_proven_at_ms IS NOT NULL",
    )
    .await;
    gate.settled(&id).await;
}

/// A NoChange return persisted on the peer before its first send is replayed after a peer restart; the
/// origin reaches `no_change`, proves the exit (S8 released) and accepts a new dispatch of the lane.
#[tokio::test]
async fn a_no_change_return_persisted_before_first_send_is_replayed_after_restart() {
    let mut gate = Gate::new("true").await;
    let held = gate.hold_peer_link(PeerCall::ReturnLane, When::Before);
    let d = gate.dispatch_rpc("lane-1").await;
    let id = d.dispatch_id.clone();
    held.reached().await;
    assert_eq!(gate.peer_state(&id).await, "returning");
    assert!(
        gate.peer_col::<Option<Vec<u8>>>(&id, "return_upload")
            .await
            .is_some()
    );
    assert_eq!(gate.origin_state(&id).await, "running");
    gate.restart_peer().await;
    gate.until_origin(&id, "state = 'no_change'").await;
    gate.until_peer(&id, "state = 'no_change'").await;
    let again = gate.dispatch_rpc("lane-1").await;
    gate.until_origin(&again.dispatch_id, "state = 'no_change'")
        .await;
}

/// An incremental bundle whose prerequisite the peer lost (its mirror vanished after negotiation) falls
/// back exactly once to a full bundle and the dispatch still completes.
#[tokio::test]
async fn missing_prerequisite_falls_back_once_to_a_full_bundle() {
    let gate = Gate::new("true").await;
    let first = gate.dispatch_rpc("lane-1").await;
    gate.until_origin(&first.dispatch_id, "state = 'no_change'")
        .await;
    gate.settled(&first.dispatch_id).await;
    std::fs::write(gate.repo.join("a.txt"), "wip\n").expect("uncommitted edit");
    let negotiated = gate.hold_origin_link(OriginCall::Negotiate, When::Reply);
    let before = gate.origin_link.calls(OriginCall::StreamBundle);
    let second = gate.dispatch_rpc("lane-2").await;
    negotiated.reached().await;
    std::fs::remove_dir_all(gate.peer_mirror()).expect("the peer loses its mirror");
    negotiated.release();
    gate.until_origin(&second.dispatch_id, "state = 'no_change'")
        .await;
    gate.settled(&second.dispatch_id).await;
    assert_eq!(
        gate.origin_link.calls(OriginCall::StreamBundle) - before,
        2,
        "one incremental attempt, one full fallback"
    );
}

/// An unchanged dispatch negotiates an empty delta; when the peer loses that tip before the stream, the
/// typed missing answer falls back exactly once to a full bundle and the dispatch still completes.
#[tokio::test]
async fn a_vanished_empty_delta_tip_falls_back_once_to_a_full_bundle() {
    let gate = Gate::new("true").await;
    let first = gate.dispatch_rpc("lane-1").await;
    gate.until_origin(&first.dispatch_id, "state = 'no_change'")
        .await;
    gate.settled(&first.dispatch_id).await;
    let negotiated = gate.hold_origin_link(OriginCall::Negotiate, When::Reply);
    let before = gate.origin_link.calls(OriginCall::StreamBundle);
    let second = gate.dispatch_rpc("lane-2").await;
    negotiated.reached().await;
    std::fs::remove_dir_all(gate.peer_mirror()).expect("the peer loses its mirror");
    negotiated.release();
    gate.until_origin(&second.dispatch_id, "state = 'no_change'")
        .await;
    gate.settled(&second.dispatch_id).await;
    assert_eq!(
        gate.origin_link.calls(OriginCall::StreamBundle) - before,
        2,
        "one empty-delta notice, one full fallback"
    );
}

/// The origin renews well before expiry, so a lane runs past more than one lease period alive.
#[tokio::test]
async fn a_lane_running_past_one_lease_period_stays_alive() {
    let gate = Gate::new("sleep 120").await;
    let d = gate.dispatch("lane-1").await;
    let id = d.dispatch_id.clone();
    gate.until_peer(&id, "state = 'running'").await;
    let step = Duration::from_secs(150);
    let floor = 200_000;
    let mut elapsed = Duration::ZERO;
    while elapsed < lane_gate::LEASE * 2 + step {
        gate.tick(Side::Origin, step);
        gate.tick(Side::Peer, step);
        elapsed += step;
        let (daemon, id) = (gate.a.daemon.clone(), id.clone());
        gate.until("origin lease renewed ahead of its margin", || {
            let (daemon, id) = (daemon.clone(), id.clone());
            async move {
                let now = daemon.mesh().clock().now_ms();
                let lease: i64 = daemon
                    .query_ledger(move |sql| {
                        Ok(sql.query_row(
                            "SELECT lease_expires_at FROM remote_dispatches WHERE dispatch_id = ?1",
                            [id],
                            |r| r.get(0),
                        )?)
                    })
                    .await
                    .expect("lease");
                lease - now > floor
            }
        })
        .await;
    }
    assert!(elapsed > lane_gate::LEASE);
    assert_eq!(gate.peer_state(&id).await, "running");
    assert!(
        gate.peer_col::<Option<i64>>(&id, "sandbox_exited_at_ms")
            .await
            .is_none()
    );
    assert!(
        gate.peer_col::<i64>(&id, "lease_expires_at").await > gate.b.daemon.mesh().clock().now_ms()
    );
    gate.finish(&d).await;
}

/// A renewal at a fence the peer is not at is refused PERMISSION_DENIED and never persisted, on the
/// peer or in the origin's row.
#[tokio::test]
async fn a_renew_at_a_stale_fence_is_refused_and_not_persisted() {
    use akort_daemon::mesh::{PEER_DEVICE_PREFIX, peer_router};
    use akort_mesh::canon;
    let gate = Gate::new("sleep 120").await;
    let d = gate.dispatch("lane-1").await;
    let id = d.dispatch_id.clone();
    let peer_before: i64 = gate.peer_col(&id, "lease_expires_at").await;
    let origin_before: i64 = gate.origin_col(&id, "lease_expires_at").await;
    let requested = peer_before + 3_600_000;
    let request = |fence: u64| v1::RenewDispatchLeaseRequest {
        meta: Some(v1::CommandMeta {
            client_request_id: common::rid(),
            device_id: format!("{PEER_DEVICE_PREFIX}{A}"),
            target: Some(common::target(B)),
            expected_revision: 0,
        }),
        dispatch_id: id.clone(),
        dispatch_fence: fence,
        lease_expires_at: Some(canon::timestamp_from_ms(requested as u64).expect("timestamp")),
    };
    let mut client = peer_router::peer_client(&gate.a.daemon, B)
        .await
        .expect("client");
    let stale = client
        .renew_dispatch_lease(request(d.fence + 1))
        .await
        .expect_err("a stale fence is refused");
    assert_eq!(stale.code(), tonic::Code::PermissionDenied, "{stale}");
    assert_eq!(
        gate.peer_col::<i64>(&id, "lease_expires_at").await,
        peer_before
    );
    let (key, wnow) = (id.clone(), gate.a.daemon.mesh().clock().now_ms());
    let fence = d.fence + 1;
    let persisted = gate
        .a
        .daemon
        .host(move |tx| dispatch::persist_renewal(tx, &key, fence, requested, wnow))
        .await
        .expect("host")
        .expect("persist");
    assert!(!persisted);
    assert_eq!(
        gate.origin_col::<i64>(&id, "lease_expires_at").await,
        origin_before
    );
    client
        .renew_dispatch_lease(request(d.fence))
        .await
        .expect("the current fence renews");
    assert_eq!(
        gate.peer_col::<i64>(&id, "lease_expires_at").await,
        requested
    );
    gate.finish(&d).await;
}

/// Renewals reach the peer while outbox delivery (heartbeats, returns) and the tick's GC wake are
/// stuck: the renew RPC never queues behind them.
#[tokio::test]
async fn renewals_proceed_while_gc_and_return_delivery_are_blocked() {
    let gate = Gate::new("sleep 120").await;
    let d = gate.dispatch("lane-1").await;
    let id = d.dispatch_id.clone();
    gate.until_peer(&id, "state = 'running'").await;
    gate.peer_link.block_delivery(true);
    let step = Duration::from_secs(450);
    for round in 1..=2u64 {
        let before: i64 = gate.peer_col(&id, "lease_expires_at").await;
        gate.tick(Side::Peer, Duration::from_secs(60));
        gate.tick(Side::Origin, step);
        gate.until_peer(&id, &format!("lease_expires_at > {before}"))
            .await;
        gate.until("renewal outcome recorded", || async {
            matches!(
                gate.dispatcher.renew_outcome(&id),
                Some(akort_daemon::mesh::dispatch::RenewOutcome::Renewed { .. })
            )
        })
        .await;
        gate.tick(Side::Peer, step - Duration::from_secs(60));
        assert_eq!(gate.peer_state(&id).await, "running", "round {round}");
    }
    gate.peer_link.block_delivery(false);
    gate.finish(&d).await;
}

/// The real akortd binary refuses `--mesh-lanes` on a state dir holding pre-0011 active mesh rows: a
/// non-zero exit naming the row and the operator action, with the rows untouched.
#[tokio::test]
async fn akortd_mesh_lanes_refuses_a_legacy_state_dir() {
    use akort_daemon::{AkortDaemon, DaemonConfig};
    let dir = common::TestDir::new("legacy-akortd");
    let (state, work) = (dir.path().join("state"), dir.path().join("work"));
    let env = "env-legacy";
    let daemon = AkortDaemon::open(
        DaemonConfig::new(&state)
            .with_environment(env, env)
            .with_mesh_work_root(&work),
    )
    .expect("open");
    daemon
        .host(|tx| {
            for sql in [
                "INSERT INTO mesh_roots_seen (kind, path, boot_id, first_seen_ms, last_seen_ms)
                 VALUES ('cgroup_runs', '/sys/fs/cgroup/akd-retired-by-reboot', 'another-boot', 0, 0)",
                "INSERT INTO dispatch_worktrees (dispatch_id, repo_id, trust_profile, slot_id, origin_env_id,
                   lease_expires_at, state, last_contact_ms)
                 VALUES ('lane-d', 'repo', 'default', 'slot-0', 'env-o', 0, 'running', 0)",
            ] {
                tx.sql()
                    .execute(sql, [])
                    .map_err(|_| akort_daemon::error::issue(v1::IssueCode::InvalidArgument))?;
            }
            Ok(())
        })
        .await
        .expect("host")
        .expect("legacy rows");
    let dump = |daemon: std::sync::Arc<AkortDaemon>| async move {
        daemon
            .query_ledger(|sql| {
                let mut stmt = sql.prepare(
                    "SELECT dispatch_id, state, lease_expires_at FROM dispatch_worktrees",
                )?;
                let rows = stmt.query_map([], |r| {
                    Ok(format!(
                        "{:?}|{:?}|{:?}",
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?
                    ))
                })?;
                let cutover: Option<String> = sql
                    .query_row(
                        "SELECT value FROM meta WHERE key = ?1",
                        [dispatch::META_CUTOVER],
                        |r| r.get(0),
                    )
                    .ok();
                Ok((rows.collect::<Result<Vec<_>, _>>()?, cutover))
            })
            .await
            .expect("dump")
    };
    let before = dump(daemon.clone()).await;
    daemon.shutdown();
    drop(daemon);
    let output = tokio::time::timeout(
        lane_gate::WAIT,
        tokio::process::Command::new("systemd-run")
            .args(["--user", "--scope", "--quiet", "-p", "Delegate=yes", "--"])
            .arg(env!("CARGO_BIN_EXE_akortd"))
            .arg("--state-dir")
            .arg(&state)
            .args(["--environment-id", env, "--mesh-lanes", "--mesh-work-root"])
            .arg(&work)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .expect("akortd exits instead of serving")
    .expect("spawn akortd");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(
        stderr.contains("dispatch_worktrees lane-d (running)"),
        "{stderr}"
    );
    assert!(
        stderr.contains("finish or clear them on the previous build"),
        "{stderr}"
    );
    let reopened = AkortDaemon::open(
        DaemonConfig::new(&state)
            .with_environment(env, env)
            .with_mesh_work_root(&work),
    )
    .expect("reopen");
    let after = dump(reopened.clone()).await;
    reopened.shutdown();
    assert_eq!(
        after, before,
        "the legacy rows and the cutover stamp are untouched"
    );
    assert!(after.1.is_none());
}
