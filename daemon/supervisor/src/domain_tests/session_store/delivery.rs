use std::sync::Arc;

use akort_daemon_mission::harness::session_store::*;
use akort_daemon_mission::mission::{RestartPhase, RestartProgress};
use akort_proto::v1;
use akort_providers::pool::{SessionKey, SessionLaunch};

use super::{RESTART, apply, delivery_rig};
use crate::daemon::AkortDaemon;
use crate::daemon::test_support::*;
use crate::domain_tests::open_at as open;
use crate::session::require;
use crate::state::{ActiveAttempt, AttemptPhase};

fn seed_attempt(k: &SessionKey) -> ActiveAttempt {
    ActiveAttempt {
        intent_key: RESTART.into(),
        turn_id: "t1".into(),
        turn_generation: 1,
        kind: crate::state::AttemptKind::Seed,
        key: crate::state::AttemptKey {
            harness_key: k.harness_key.clone(),
            provider_key: k.provider_key.clone(),
            account_key: k.account_key.clone(),
        },
        session_gen: 1,
        session_bind_token: "bind-1".into(),
        pin_generation: 1,
        phase: AttemptPhase::Reserved,
    }
}

fn seeding(k: &SessionKey) -> RestartProgress {
    RestartProgress {
        phase: RestartPhase::Seeding(akort_daemon_mission::mission::SeedDelivery {
            attempt: seed_attempt(k),
            delivered_through: 4,
        }),
        seed_attempts: 1,
    }
}

async fn reserve(
    daemon: &AkortDaemon,
    k: &SessionKey,
    auth: &DispatchAuthorization,
    launch: &SessionLaunch,
    claim_generation: u64,
) -> Result<(), StoreError> {
    reserve_with(daemon, k, auth, launch, claim_generation, true).await
}

async fn reserve_with(
    daemon: &AkortDaemon,
    k: &SessionKey,
    auth: &DispatchAuthorization,
    launch: &SessionLaunch,
    claim_generation: u64,
    stamp: bool,
) -> Result<(), StoreError> {
    let (k, auth, launch) = (k.clone(), auth.clone(), launch.clone());
    apply(daemon, move |tx| {
        let claim = OutboxClaim {
            intent_key: RESTART.into(),
            claim_generation,
        };
        let progress = seeding(&k);
        reserve_delivery(
            tx,
            &auth,
            &k,
            1,
            &launch,
            &claim,
            seed_attempt(&k),
            stamp.then_some(&progress),
        )?
        .map_err(StoreError::Blocked)
    })
    .await
}

async fn reserved_state(daemon: &AkortDaemon) -> (Option<ActiveAttempt>, Option<RestartProgress>) {
    apply(daemon, |tx| {
        Ok((
            tx.internal_ref().agents["a1"].active_attempt.clone(),
            restart_row(tx, RESTART)?.and_then(|row| row.envelopes.progress),
        ))
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn reserve_delivery_rejects_revoked_lease_and_stale_claim() {
    let dir = TempDir::new("store-reserve-delivery");
    let daemon = open(&dir, clock());
    let k = key("a1", "codex", "acct");
    let (auth, launch) = delivery_rig(&daemon, &k).await;

    assert_eq!(
        reserve(&daemon, &k, &auth, &launch, 2).await,
        Err(StoreError::Blocked(DispatchBlock::FenceMoved))
    );
    assert_eq!(
        reserve_with(&daemon, &k, &auth, &launch, 2, false).await,
        Err(StoreError::Blocked(DispatchBlock::FenceMoved)),
        "without a progress stamp the claim check alone fences a stale claim"
    );
    assert_eq!(reserved_state(&daemon).await, (None, None));

    apply(&daemon, |tx| {
        tx.put(v1::Lease {
            r#ref: Some(tx.make_ref("leases", "lease-1", 1)),
            holder_id: "a1".into(),
            state: Some(v1::LeaseState::Revoking as i32),
            ..Default::default()
        });
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(
        reserve(&daemon, &k, &auth, &launch, 3).await,
        Err(StoreError::Blocked(DispatchBlock::AdmissionFenced))
    );
    assert_eq!(reserved_state(&daemon).await, (None, None));

    apply(&daemon, |tx| {
        tx.remove::<v1::Lease>("lease-1");
        Ok(())
    })
    .await
    .unwrap();
    reserve(&daemon, &k, &auth, &launch, 3).await.unwrap();
    assert_eq!(
        reserved_state(&daemon).await,
        (Some(seed_attempt(&k)), Some(seeding(&k)))
    );
}

#[tokio::test]
async fn retire_carries_the_fresh_watermark_to_the_retired_row() {
    let dir = TempDir::new("store-retire-fresh");
    let daemon = open(&dir, clock());
    let k = key("a1", "codex", "acct");
    delivery_rig(&daemon, &k).await;
    apply(&daemon, |tx| {
        tx.sql
            .execute("UPDATE session_handles SET checkpoint_ref = 'fresh:7'", [])?;
        Ok(())
    })
    .await
    .unwrap();
    let claim = OutboxClaim {
        intent_key: RESTART.into(),
        claim_generation: 3,
    };

    let retiring = apply(&daemon, {
        let (k, claim) = (k.clone(), claim.clone());
        move |tx| {
            let source = require(tx.sql, &k)?.fence();
            begin_retire(tx, &k, source, turn_fence(tx, &k.agent_id), &claim)
        }
    })
    .await
    .unwrap();
    assert_eq!(retiring_intent(&retiring).as_deref(), Some(RESTART));
    assert_eq!(retiring.checkpoint().fresh, Some(7));

    let retired = apply(&daemon, {
        let k = k.clone();
        move |tx| {
            commit_retired(
                tx,
                &k,
                retiring.fence(),
                turn_fence(tx, &k.agent_id),
                &claim,
            )
        }
    })
    .await
    .unwrap();
    assert_eq!(retired.state, HandleState::Hibernated);
    assert_eq!(retired.external_session_id, None);
    assert_eq!(retired.checkpoint_ref.as_deref(), Some("fresh:7"));
}

#[tokio::test]
async fn hibernation_and_an_abandoned_retire_keep_the_fresh_watermark() {
    let dir = TempDir::new("store-hibernate-fresh");
    let daemon = open(&dir, clock());
    let k = key("a1", "codex", "acct");
    delivery_rig(&daemon, &k).await;
    apply(&daemon, |tx| {
        tx.sql
            .execute("UPDATE session_handles SET checkpoint_ref = 'fresh:7'", [])?;
        Ok(())
    })
    .await
    .unwrap();
    apply(&daemon, |tx| {
        tx.sql.execute(
            "UPDATE outbox SET state = 'done' WHERE intent_key = ?1",
            [RESTART],
        )?;
        Ok(())
    })
    .await
    .unwrap();

    let hibernated = apply(&daemon, {
        let k = k.clone();
        move |tx| {
            let turn = turn_fence(tx, &k.agent_id);
            let source = require(tx.sql, &k)?.fence();
            let hibernating = begin_hibernate(tx, &k, source, turn)?;
            assert_eq!(hibernating.checkpoint_ref.as_deref(), Some("fresh:7"));
            let recorded = record_checkpoint(tx, &k, hibernating.fence(), "state/c.json#abc")?;
            assert_eq!(
                recorded.checkpoint_ref.as_deref(),
                Some("fresh:7|state/c.json#abc")
            );
            commit_hibernated(tx, &k, recorded.fence(), "state/c.json#abc", turn)
        }
    })
    .await
    .unwrap();
    assert_eq!(hibernated.state, HandleState::Hibernated);
    assert_eq!(hibernated.checkpoint().fresh, Some(7));
    assert_eq!(
        hibernated.checkpoint().native.as_deref(),
        Some("state/c.json#abc")
    );
}

#[tokio::test]
async fn abandoned_retire_keeps_the_fresh_watermark_and_native_session() {
    let dir = TempDir::new("store-abandon-fresh");
    let daemon = open(&dir, clock());
    let k = key("a1", "codex", "acct");
    delivery_rig(&daemon, &k).await;
    apply(&daemon, |tx| {
        tx.sql
            .execute("UPDATE session_handles SET checkpoint_ref = 'fresh:7'", [])?;
        Ok(())
    })
    .await
    .unwrap();
    let claim = OutboxClaim {
        intent_key: RESTART.into(),
        claim_generation: 3,
    };
    let kept = apply(&daemon, {
        let k = k.clone();
        move |tx| {
            let source = require(tx.sql, &k)?.fence();
            let retiring = begin_retire(tx, &k, source, turn_fence(tx, &k.agent_id), &claim)?;
            abandon_retire(tx, &k, retiring.fence())
        }
    })
    .await
    .unwrap();
    assert_eq!(kept.state, HandleState::Hibernated);
    assert!(kept.external_session_id.is_some());
    assert_eq!(kept.checkpoint_ref.as_deref(), Some("fresh:7"));
}

#[tokio::test]
async fn every_handoff_fallback_writer_keeps_the_fresh_floor() {
    let dir = TempDir::new("store-handoff-fallback-fresh");
    let daemon = open(&dir, clock());
    let k = key("a1", "codex", "acct");
    delivery_rig(&daemon, &k).await;
    let floor = |daemon: &Arc<AkortDaemon>, state: &'static str, launch: &'static str| {
        let daemon = daemon.clone();
        async move {
            apply(&daemon, move |tx| {
                tx.sql.execute(
                    "UPDATE session_handles SET checkpoint_ref = 'fresh:7', state = ?1, launch_marker_state = ?2, resume_attempt_id = 'a-1', session_bind_token = 'bind-1'",
                    [state, launch],
                )?;
                Ok(())
            })
            .await
            .unwrap();
        }
    };

    floor(&daemon, "warm", "running").await;
    let released = apply(&daemon, {
        let k = k.clone();
        move |tx| {
            let warm = require(tx.sql, &k)?.fence();
            release_warm(tx, &k, warm, true)
        }
    })
    .await
    .unwrap();
    assert_eq!(released.checkpoint().fresh, Some(7));
    assert!(released.checkpoint().handoff.is_some());
    assert_eq!(released.external_session_id, None);

    floor(&daemon, "resuming", "spawning").await;
    let resumed = apply(&daemon, {
        let k = k.clone();
        move |tx| {
            let resuming = require(tx.sql, &k)?.fence();
            let turn = turn_fence(tx, &k.agent_id);
            match resume_via_handoff(tx, &k, resuming, turn, true)? {
                Spawn::Authorized(handle) => Ok(handle),
                Spawn::Cancelled(_, block) => panic!("cancelled: {block:?}"),
            }
        }
    })
    .await
    .unwrap();
    assert_eq!(resumed.checkpoint().fresh, Some(7));
    assert!(resumed.checkpoint().handoff.is_some());
}
