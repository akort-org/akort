mod delivery;
mod replay;

use std::sync::Arc;

use akort_daemon_mission::harness::session_store::*;
use akort_daemon_runtime::bound::harness::write;
use akort_proto::v1;
use akort_providers::pool::{SessionKey, SessionLaunch};
use rusqlite::Connection;

use crate::daemon::AkortDaemon;
use crate::daemon::test_support::*;
use crate::domain_tests::open_at as open;
use crate::storage::Tx;

async fn apply<R: Send + 'static>(
    daemon: &AkortDaemon,
    decide: impl FnOnce(&mut Tx) -> Result<R, StoreError> + Send + 'static,
) -> Result<R, StoreError> {
    write(daemon, decide).await
}

#[tokio::test]
async fn transitions_advance_gens_and_reject_stale_fences() {
    let dir = TempDir::new("store-cas");
    let daemon = open(&dir, clock());
    let k = key("a1", "claude", "acct");
    seed(&daemon, handle(&k, HandleState::Warm)).await;
    pin(&daemon, &k).await;
    let warm = get(&daemon, &k).await.fence();

    let kk = k.clone();
    let hibernating = apply(&daemon, move |tx| {
        begin_hibernate(tx, &kk, warm, turn_fence(tx, &kk.agent_id))
    })
    .await
    .unwrap();
    assert_eq!(
        (hibernating.state, hibernating.process_gen),
        (HandleState::Hibernating, 2)
    );
    let kk = k.clone();
    assert!(matches!(
        apply(&daemon, move |tx| begin_hibernate(
            tx,
            &kk,
            warm,
            turn_fence(tx, &kk.agent_id)
        ))
        .await,
        Err(StoreError::StaleFence { .. })
    ));

    let (kk, f) = (k.clone(), hibernating.fence());
    apply(&daemon, move |tx| record_checkpoint(tx, &kk, f, "ckpt-1"))
        .await
        .unwrap();
    let kk = k.clone();
    assert!(matches!(
        apply(&daemon, move |tx| {
            let turn = turn_fence(tx, &kk.agent_id);
            commit_hibernated(tx, &kk, f, "other", turn)
        })
        .await,
        Err(StoreError::StaleFence { .. })
    ));
    let kk = k.clone();
    let hibernated = apply(&daemon, move |tx| {
        let turn = turn_fence(tx, &kk.agent_id);
        commit_hibernated(tx, &kk, f, "ckpt-1", turn)
    })
    .await
    .unwrap();
    assert_eq!(
        (
            hibernated.state,
            hibernated.launch_marker,
            hibernated.checkpoint_ref.as_deref()
        ),
        (HandleState::Hibernated, LaunchMarker::Idle, Some("ckpt-1"))
    );

    let (kk, f) = (k.clone(), hibernated.fence());
    let resuming = apply(&daemon, move |tx| reserve_resume(tx, &kk, f, false))
        .await
        .unwrap();
    assert_eq!(
        (resuming.state, resuming.session_gen, resuming.launch_marker),
        (HandleState::Resuming, 2, LaunchMarker::PreSpawn)
    );
    assert!(resuming.resume_attempt_id.is_some() && !resuming.is_retry_attempt());

    let (kk, f) = (k.clone(), resuming.fence());
    assert!(matches!(
        apply(&daemon, move |tx| {
            let turn = turn_fence(tx, &kk.agent_id);
            mark_spawning(tx, &kk, f, turn, None)
        })
        .await,
        Ok(Spawn::Authorized(_))
    ));
    let kk = k.clone();
    assert!(matches!(
        apply(&daemon, move |tx| {
            let turn = turn_fence(tx, &kk.agent_id);
            mark_spawning(tx, &kk, f, turn, None)
        })
        .await,
        Err(StoreError::StaleFence { .. })
    ));
    let launch = SessionLaunch {
        pid: None,
        start_identity: None,
        external_session_id: "ext-new".into(),
        control_channel_uri: None,
        session_bind_token: "bind".into(),
        process_group_token: None,
    };
    let kk = k.clone();
    let warm = apply(&daemon, move |tx| {
        record_launch(tx, &kk, f, &launch)?;
        commit_resumed(tx, &kk, f, &launch, 42)
    })
    .await
    .unwrap();
    assert_eq!(
        (
            warm.state,
            warm.launch_marker,
            warm.last_activity_ms,
            warm.external_session_id.as_deref()
        ),
        (
            HandleState::Warm,
            LaunchMarker::Running,
            42,
            Some("ext-new")
        )
    );
}

#[tokio::test]
async fn concurrent_reservations_admit_exactly_one() {
    let dir = TempDir::new("store-reserve");
    let daemon = open(&dir, clock());
    let k = key("a1", "claude", "acct");
    seed(&daemon, handle(&k, HandleState::Hibernated)).await;
    pin(&daemon, &k).await;
    let fence = get(&daemon, &k).await.fence();
    let (k1, k2) = (k.clone(), k.clone());
    let (first, second) = tokio::join!(
        apply(&daemon, move |tx| reserve_resume(tx, &k1, fence, false)),
        apply(&daemon, move |tx| reserve_resume(tx, &k2, fence, false)),
    );
    let wins = [&first, &second].iter().filter(|r| r.is_ok()).count();
    assert_eq!(wins, 1, "{first:?} {second:?}");
    assert_eq!(get(&daemon, &k).await.session_gen, 2);
}

/// A hold keeps `spawning` only while that launch may run: a retry proven unstarted resets it.
#[tokio::test]
async fn a_hold_keeps_spawning_only_for_a_launch_that_may_run() {
    let dir = TempDir::new("store-hold-marker");
    let daemon = open(&dir, clock());
    let k = key("a1", "claude", "acct");
    for (proven_unstarted, marker) in [(true, LaunchMarker::Idle), (false, LaunchMarker::Spawning)]
    {
        seed(&daemon, handle(&k, HandleState::Hibernated)).await;
        pin(&daemon, &k).await;
        let kk = k.clone();
        let held = apply(&daemon, move |tx| {
            let h = load(tx.sql, &kk)?.unwrap();
            let reserved = reserve_resume(tx, &kk, h.fence(), true)?;
            let turn = turn_fence(tx, &kk.agent_id);
            let Spawn::Authorized(spawning) = mark_spawning(tx, &kk, reserved.fence(), turn, None)?
            else {
                panic!("authorized");
            };
            match proven_unstarted {
                true => revert_unstarted(tx, &kk, spawning.fence()),
                false => hold_for_recovery(tx, &kk, spawning.fence()),
            }
        })
        .await
        .unwrap();
        assert_eq!(
            (held.state, held.launch_marker),
            (HandleState::RecoveryHold, marker)
        );
    }
}

#[tokio::test]
async fn revert_unstarted_retries_once_then_holds() {
    let dir = TempDir::new("store-revert");
    let daemon = open(&dir, clock());
    let k = key("a1", "claude", "acct");
    seed(&daemon, handle(&k, HandleState::Hibernated)).await;
    pin(&daemon, &k).await;
    for (retry, expected) in [
        (false, HandleState::Hibernated),
        (true, HandleState::RecoveryHold),
    ] {
        let kk = k.clone();
        let reverted = apply(&daemon, move |tx| {
            let h = load(tx.sql, &kk)?.unwrap();
            let reserved = reserve_resume(tx, &kk, h.fence(), retry)?;
            revert_unstarted(tx, &kk, reserved.fence())
        })
        .await
        .unwrap();
        assert_eq!(
            (reverted.state, reverted.launch_marker),
            (expected, LaunchMarker::Idle)
        );
    }
}

#[tokio::test]
async fn admission_holds_while_hibernating_and_in_recovery() {
    let dir = TempDir::new("store-admission");
    let daemon = open(&dir, clock());
    let (k, other) = (key("a1", "claude", "acct"), key("a2", "claude", "acct"));
    seed(&daemon, handle(&k, HandleState::Warm)).await;
    seed(&daemon, handle(&other, HandleState::Hibernating)).await;

    let kk = k.clone();
    let (before, during) = apply(&daemon, move |tx| {
        let before = admission(tx, "a1");
        let h = load(tx.sql, &kk)?.unwrap();
        begin_hibernate(tx, &kk, h.fence(), turn_fence(tx, &kk.agent_id))?;
        Ok((before, admission(tx, "a1")))
    })
    .await
    .unwrap();
    assert_eq!(before, Admission::Admit);
    assert_eq!(
        during,
        Admission::Hold {
            reason: HoldReason::Hibernating
        }
    );

    let kk = k.clone();
    let settled = apply(&daemon, move |tx| {
        let h = load(tx.sql, &kk)?.unwrap();
        record_checkpoint(tx, &kk, h.fence(), "c")?;
        let turn = turn_fence(tx, &kk.agent_id);
        commit_hibernated(tx, &kk, h.fence(), "c", turn)?;
        Ok(admission(tx, "a1"))
    })
    .await
    .unwrap();
    assert_eq!(settled, Admission::Admit);

    let kk = other.clone();
    let held = apply(&daemon, move |tx| {
        let h = load(tx.sql, &kk)?.unwrap();
        hold_for_recovery(tx, &kk, h.fence())?;
        Ok(admission(tx, "a2"))
    })
    .await
    .unwrap();
    assert_eq!(
        held,
        Admission::Hold {
            reason: HoldReason::RecoveryHold
        }
    );
}

#[tokio::test]
async fn quiescence_blocks_on_effects_leases_approvals_and_commands() {
    let dir = TempDir::new("store-quiescence");
    let daemon = open(&dir, clock());
    let busy = |daemon: &Arc<AkortDaemon>| {
        let daemon = daemon.clone();
        async move { apply(&daemon, |tx| Ok(quiescence(tx, "a1"))).await.unwrap() }
    };
    assert_eq!(busy(&daemon).await, Ok(()));

    apply(&daemon, |tx| {
        tx.sql.execute(
            "INSERT INTO effect_ledger (effect_key, mission_id, target_kind, target_id, claim_generation, state, claimed_cursor) VALUES ('e1', 'm', 'agents', 'a1', 1, 'claimed', 1)",
            [],
        )?;
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(busy(&daemon).await, Err(Busy::UnsettledEffects(1)));
    apply(&daemon, |tx| {
        tx.sql
            .execute("UPDATE effect_ledger SET state = 'settled'", [])?;
        let lease = v1::Lease {
            r#ref: Some(tx.make_ref("leases", "l1", 1)),
            holder_id: "a1".into(),
            ..Default::default()
        };
        tx.put(lease);
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(busy(&daemon).await, Err(Busy::Leases(1)));
    apply(&daemon, |tx| {
        tx.remove::<v1::Lease>("l1");
        let request = v1::OwnerRequest {
            r#ref: Some(tx.make_ref("requests", "r1", 1)),
            source_id: "a1".into(),
            ..Default::default()
        };
        tx.put(request);
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(busy(&daemon).await, Err(Busy::PendingApprovals(1)));
    apply(&daemon, |tx| {
        tx.remove::<v1::OwnerRequest>("r1");
        let process = v1::OwnedProcess {
            r#ref: Some(tx.make_ref("processes", "cargo-1", 1)),
            agent_id: "a1".into(),
            pid: 1,
            start_identity: "x".into(),
            ..Default::default()
        };
        tx.put(process);
        let session = SessionLaunch {
            pid: Some(2),
            start_identity: Some("y".into()),
            external_session_id: "s".into(),
            control_channel_uri: None,
            session_bind_token: "b".into(),
            process_group_token: None,
        };
        put_session_process(tx, &key("a1", "claude", "acct"), &session, 1);
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(busy(&daemon).await, Err(Busy::BackgroundCommands(1)));
}

#[tokio::test]
async fn failed_decision_rolls_back_every_write() {
    let dir = TempDir::new("store-rollback");
    let daemon = open(&dir, clock());
    let k = key("a1", "claude", "acct");
    seed(&daemon, handle(&k, HandleState::Warm)).await;
    pin(&daemon, &k).await;
    let kk = k.clone();
    let failed = apply(&daemon, move |tx| -> Result<(), StoreError> {
        let h = load(tx.sql, &kk)?.unwrap();
        begin_hibernate(tx, &kk, h.fence(), turn_fence(tx, &kk.agent_id))?;
        Err(StoreError::NotFound(kk))
    })
    .await;
    assert!(matches!(failed, Err(StoreError::NotFound(_))));
    assert_eq!(
        get(&daemon, &k).await.fence(),
        handle(&k, HandleState::Warm).fence()
    );
}

#[tokio::test]
async fn admission_for_reads_any_connection_and_fails_closed() {
    let dir = TempDir::new("store-admission-for");
    let daemon = open(&dir, clock());
    seed(
        &daemon,
        handle(&key("a1", "claude", "x"), HandleState::Warm),
    )
    .await;
    seed(
        &daemon,
        handle(&key("a1", "claude", "y"), HandleState::Resuming),
    )
    .await;
    seed(
        &daemon,
        handle(&key("a2", "claude", "x"), HandleState::Hibernated),
    )
    .await;
    let (a1, a2) = daemon
        .query_ledger(|sql| Ok((admission_for(sql, "a1"), admission_for(sql, "a2"))))
        .await
        .unwrap();
    assert_eq!(
        a1,
        Admission::Hold {
            reason: HoldReason::Resuming
        }
    );
    assert_eq!(a2, Admission::Admit);
    let empty = Connection::open_in_memory().unwrap();
    assert_eq!(
        admission_for(&empty, "a1"),
        Admission::Hold {
            reason: HoldReason::Unavailable
        }
    );
}

#[tokio::test]
async fn account_scoped_handles_stay_separate() {
    let dir = TempDir::new("store-accounts");
    let daemon = open(&dir, clock());
    let (a, b) = (key("a1", "claude", "acct-a"), key("a1", "claude", "acct-b"));
    let launch = |id: &str| SessionLaunch {
        pid: Some(7),
        start_identity: Some(format!("{id}@boot")),
        external_session_id: id.into(),
        control_channel_uri: None,
        session_bind_token: "b".into(),
        process_group_token: None,
    };
    let (la, lb) = (launch("sa"), launch("sb"));
    let (ka, kb) = (a.clone(), b.clone());
    apply(&daemon, move |tx| {
        create_warm(tx, &ka, &la, 1)?;
        create_warm(tx, &kb, &lb, 2)?;
        assert!(matches!(
            create_warm(tx, &ka, &la, 3),
            Err(StoreError::Exists(_))
        ));
        assert_eq!(session_process(tx, &ka).unwrap().start_identity, "sa@boot");
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(
        get(&daemon, &a).await.external_session_id.as_deref(),
        Some("sa")
    );
    assert_eq!(
        get(&daemon, &b).await.external_session_id.as_deref(),
        Some("sb")
    );
    let all = daemon
        .query_ledger(|sql| Ok(list_for_agent(sql, "a1")))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(all.len(), 2);
}

const RESTART: &str = "restart:a1";

/// A warm gen-1 session on the live pin, a claimed restart row at claim generation 3, and its launch.
async fn delivery_rig(
    daemon: &AkortDaemon,
    k: &SessionKey,
) -> (DispatchAuthorization, SessionLaunch) {
    let kk = k.clone();
    apply(daemon, move |tx| {
        tx.put(v1::Agent {
            r#ref: Some(tx.make_ref("agents", &kk.agent_id, 1)),
            thread_id: "th".into(),
            state: Some(v1::AgentState::Waiting as i32),
            ..Default::default()
        });
        tx.internal()
            .agents
            .entry(kk.agent_id.clone())
            .or_default()
            .turn_generation = 1;
        put_live_pin(tx, &kk);
        put_handle(
            tx,
            &SessionHandle {
                session_bind_token: Some("bind-1".into()),
                ..handle(&kk, HandleState::Warm)
            },
        )?;
        tx.enqueue(
            RESTART,
            akort_daemon_mission::mission::OUTBOX_KIND_RESTART_AGENT,
            ("agents", &kk.agent_id),
            br#"{"kind":"restart_agent","origin":{"turn_gen":1,"pin_gen":1}}"#.to_vec(),
        );
        Ok(())
    })
    .await
    .unwrap();
    apply(daemon, |tx| {
        tx.sql.execute(
            "UPDATE outbox SET state = 'claimed', claim_generation = 3 WHERE intent_key = ?1",
            [RESTART],
        )?;
        Ok(())
    })
    .await
    .unwrap();
    let auth = DispatchAuthorization {
        agent_id: k.agent_id.clone(),
        key: Some(k.clone()),
        turn_gen: 1,
        pin_gen: 1,
        session_gen: 1,
    };
    let launch = SessionLaunch {
        pid: None,
        start_identity: None,
        external_session_id: format!("ext-{}", k.account_key),
        control_channel_uri: None,
        session_bind_token: "bind-1".into(),
        process_group_token: None,
    };
    (auth, launch)
}
