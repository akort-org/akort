//! A key saved while a restart is about to deliver its seed, through the whole restart dispatch.

use super::*;

const MODEL: &str = "claude-sonnet";
const ROLE: &str = "test-worker";

/// The owner allowed the next dispatch of `a1` once, and its policy requires that.
async fn approve_once(world: &World) {
    let generation = current_login(&world.rig.daemon).await.generation;
    store::write(&world.rig.daemon, move |tx| {
        let refused = |error: GovernanceError| StoreError::Corrupt(error.to_string());
        let revision =
            governance::put_policy(tx.sql, ROLE, MODEL, true, None, 1).map_err(refused)?;
        let pin = tx.get::<v1::Pin>("a1").cloned().expect("a pin");
        let route = pin.route.expect("a route");
        let tuple = ApprovalTuple::new(
            &route,
            &route.harness_key,
            &pin.account_key,
            None,
            generation,
            revision,
        )
        .map_err(refused)?;
        tx.sql.execute(
            "INSERT INTO model_approval_bindings
               (approval_id, role, route_spec, selected_model, reasoning_effort, account_id,
                account_generation, policy_revision, state, requested_at_ms, requester_mission_id,
                requester_agent_id)
             VALUES ('ap-1', ?1, ?2, ?3, ?4, ?5, ?6, ?7, 'pending', 1, 'm1', 'a1')",
            params![
                ROLE,
                tuple.route_spec(),
                tuple.selected_model(),
                tuple.reasoning_effort(),
                tuple.account_id(),
                i64::try_from(generation).unwrap(),
                i64::try_from(revision).unwrap(),
            ],
        )?;
        governance::decide_approval(tx.sql, ROLE, "ap-1", &tuple, true, "owner", 2).map_err(refused)
    })
    .await
    .unwrap();
}

async fn approval(world: &World) -> String {
    store::write(&world.rig.daemon, |tx| {
        let sql = "SELECT state FROM model_approval_bindings WHERE approval_id = 'ap-1'";
        Ok(tx.sql.query_row(sql, [], |row| row.get(0))?)
    })
    .await
    .unwrap()
}

async fn progress(world: &World) -> RestartProgress {
    store::write(&world.rig.daemon, |tx| {
        let row = store::restart_row(tx, "restart-1")?.expect("the restart row");
        Ok(row.envelopes.progress.expect("stamped"))
    })
    .await
    .unwrap()
}

/// Dispatches the claimed restart as the outbox worker does.
async fn restart(world: &World) -> Result<DispatchAck, DispatchError> {
    let action = AgentDispatchAction::RestartAgent {
        context_policy: v1::ContextPolicy::Fresh,
    };
    let intent = AgentDispatch {
        intent_key: "restart-1".into(),
        ..world.rig.dispatch(action).await
    };
    store::write(&world.rig.daemon, |tx| {
        // The helper's own row: only the restart is claimed.
        tx.sql.execute(
            "UPDATE outbox SET state = 'done' WHERE intent_key = 'intent-1'",
            [],
        )?;
        Ok(())
    })
    .await
    .unwrap();
    tokio::time::timeout(BOUND, world.rig.runner.dispatch(intent))
        .await
        .expect("the restart ends")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_saved_before_a_restart_seed_returns_its_phase_and_its_once_approval() {
    let world = World::shared("outdated-seed").await;
    approve_once(&world).await;
    let (_, envelopes) = claimed_restart(&world, None).await;
    let before = envelopes.progress.expect("retired");
    let daemon = world.rig.daemon.clone();
    *world.host.sign_in_during_check.lock() = Some(daemon);

    let waits = restart(&world).await;

    assert!(
        matches!(&waits, Err(DispatchError::Transient(why)) if why.contains("older login")),
        "{waits:?}"
    );
    assert!(world.host.inner.delivered_turns().is_empty());
    assert_eq!(progress(&world).await, before, "no seed attempt is spent");
    assert_eq!(approval(&world).await, "approved", "it is given back");
    assert!(world.rig.open_attempt_cleared());

    *world.host.runs_on.lock() = Some(current_login(&world.rig.daemon).await);
    let seeded = restart(&world).await;
    assert!(seeded.is_ok(), "{seeded:?}");
    assert_eq!((world.spawns(&world.rig.key), world.stops()), (2, 1));
    assert_eq!(world.host.inner.delivered_turns().len(), 1);
    assert_eq!(approval(&world).await, "used");
    let current = current_login(&world.rig.daemon).await.credential_epoch;
    assert_eq!(stored_epoch(&world), Some(current));
}
