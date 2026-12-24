use std::sync::Arc;

use akort_proto::v1::{self, AgentState};
use rusqlite::params;

use crate::mission::test_support::{ENVELOPE_ORIGIN, envelope, try_pin_migrated_route};
use crate::outbox::OUTBOX_KIND_SEND;
use crate::session::TurnFence;
use crate::state::AgentMeta;
use crate::storage::Tx;

#[tokio::test]
async fn try_pin_migrated_route_prefers_matching_harness_then_policy_then_first_ready() {
    use crate::clock::ManualClock;
    use crate::daemon::{AkortDaemon, DaemonConfig};
    use crate::fixture::at;

    let dir = crate::harness::session_store::test_support::TempDir::new("mission-mig-route");
    let daemon = AkortDaemon::open(
        DaemonConfig::new(dir.0.join("state"))
            .with_clock(Arc::new(ManualClock::new(at(10, 50))))
            .with_atlas_seed(),
    )
    .unwrap();

    let seed_unpinned_agent = |tx: &mut Tx<'_>, id: &str| {
        let mission_id = tx
            .rows::<v1::Mission>()
            .keys()
            .next()
            .cloned()
            .expect("atlas seed mission");
        tx.put(v1::Agent {
            r#ref: Some(tx.make_ref("agents", id, 1)),
            thread_id: format!("thread-{id}"),
            title: "Migrated".into(),
            role_key: "coordinator".into(),
            state: Some(AgentState::Waiting as i32),
            execution_environment_id: tx.env.to_owned(),
            ..Default::default()
        });
        tx.internal().agents.insert(
            id.to_owned(),
            AgentMeta {
                mission_id,
                turn_id: format!("turn-{id}-0"),
                turn_settled: true,
                ..Default::default()
            },
        );
    };

    // Tier 1: preferred provider alias + preferred model matches connected Claude harness.
    crate::harness::session_store::write(&daemon, move |tx| {
        seed_unpinned_agent(tx, "mig-1");
        assert!(try_pin_migrated_route(
            tx,
            "mig-1",
            Some("claudeAgent"),
            Some("claude-sonnet"),
        ));
        let pin = tx.get::<v1::Pin>("mig-1").expect("pinned tier 1");
        let route = pin.route.as_ref().unwrap();
        assert_eq!(route.harness_key, "claude");
        assert_eq!(route.model_key, "claude-sonnet");
        assert_eq!(route.effort_key, None);
        Ok(())
    })
    .await
    .unwrap();

    // Tier 2: preferred provider unavailable -> falls back to coordinator FallbackPolicy primary.
    crate::harness::session_store::write(&daemon, move |tx| {
        seed_unpinned_agent(tx, "mig-2");
        tx.put(v1::FallbackPolicy {
            r#ref: Some(tx.make_ref("policies", "policy-coord", 1)),
            scope: Some(v1::fallback_policy::Scope::RoleKey("coordinator".into())),
            primary: Some(v1::RouteTarget {
                environment_id: tx.env.to_owned(),
                harness_key: "codex".into(),
                model_key: crate::fixture::ids::MODEL_GPT5.into(),
                pool_key: crate::fixture::ids::POOL_CODEX_ATLAS.into(),
                effort_key: None,
                execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
            }),
            ..Default::default()
        });
        assert!(try_pin_migrated_route(
            tx,
            "mig-2",
            Some("cursor"),
            Some("cursor-fast"),
        ));
        let pin = tx.get::<v1::Pin>("mig-2").expect("pinned tier 2");
        let route = pin.route.as_ref().unwrap();
        assert_eq!(route.harness_key, "codex");
        assert_eq!(route.model_key, crate::fixture::ids::MODEL_GPT5);
        Ok(())
    })
    .await
    .unwrap();

    // Tier 3: no matching provider and no policy -> falls back to first ready connected harness.
    crate::harness::session_store::write(&daemon, move |tx| {
        tx.remove::<v1::FallbackPolicy>("policy-coord");
        seed_unpinned_agent(tx, "mig-3");
        assert!(try_pin_migrated_route(tx, "mig-3", Some("cursor"), None));
        let pin = tx.get::<v1::Pin>("mig-3").expect("pinned tier 3");
        assert!(!pin.account_key.is_empty());
        assert!(!pin.route.as_ref().unwrap().model_key.is_empty());
        Ok(())
    })
    .await
    .unwrap();

    // No connected harnesses -> returns false cleanly without error or pin.
    crate::harness::session_store::write(&daemon, move |tx| {
        let keys: Vec<String> = tx.rows::<v1::Harness>().keys().cloned().collect();
        for key in keys {
            let mut h = tx.get::<v1::Harness>(&key).cloned().unwrap();
            h.connection = Some(v1::HarnessConnection::Available as i32);
            tx.put(h);
        }
        seed_unpinned_agent(tx, "mig-4");
        assert!(!try_pin_migrated_route(tx, "mig-4", Some("claude"), None));
        assert!(tx.get::<v1::Pin>("mig-4").is_none());
        Ok(())
    })
    .await
    .unwrap();

    daemon.shutdown();
}

#[tokio::test]
async fn send_auto_pins_unpinned_migrated_agent_and_stamps_origin_pin_gen() {
    use crate::clock::ManualClock;
    use crate::daemon::{Actor, AkortDaemon, DaemonConfig};
    use crate::fixture::at;

    let dir = crate::harness::session_store::test_support::TempDir::new("mission-mig-send");
    let daemon = AkortDaemon::open(
        DaemonConfig::new(dir.0.join("state"))
            .with_clock(Arc::new(ManualClock::new(at(10, 50))))
            .with_atlas_seed(),
    )
    .unwrap();

    let env_id = daemon.environment_id().to_owned();
    let mission_id = daemon.read(|state| {
        state
            .rows::<v1::Mission>()
            .keys()
            .next()
            .cloned()
            .expect("atlas seed mission")
    });
    let agent_id = "mig-send-agent";
    let thread_id = format!("thread-{agent_id}");

    crate::harness::session_store::write(&daemon, {
        let mission_id = mission_id.clone();
        let thread_id = thread_id.clone();
        move |tx| {
            tx.put(v1::Agent {
                r#ref: Some(tx.make_ref("agents", agent_id, 1)),
                thread_id,
                title: "Migrated Chat".into(),
                role_key: "coordinator".into(),
                state: Some(AgentState::Waiting as i32),
                execution_environment_id: tx.env.to_owned(),
                ..Default::default()
            });
            tx.internal().agents.insert(
                agent_id.to_owned(),
                AgentMeta {
                    mission_id,
                    turn_id: format!("turn-{agent_id}-0"),
                    turn_settled: true,
                    ..Default::default()
                },
            );
            crate::harness::session_store::write_migrated_thread_meta(
                tx.sql(),
                agent_id,
                &crate::harness::session_store::MigratedThreadMeta {
                    source_flavor: "t3code".into(),
                    source_thread_id: "src-send-1".into(),
                    source_provider: Some("codex_2".into()),
                    source_model: Some(crate::fixture::ids::MODEL_GPT5.into()),
                    native_session_id: None,
                    imported_through_ordinal: 1,
                },
            )?;
            Ok(())
        }
    })
    .await
    .unwrap();

    let target = v1::Target {
        environment_id: env_id,
        mission_id: Some(mission_id),
        thread_id: Some(thread_id),
        entity_id: Some(agent_id.into()),
        ..Default::default()
    };
    let owner = Actor::owner();
    let body = b"Continue migrated thread";
    let stage = daemon
        .submit(
            &owner,
            v1::StageBatchRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: akort_proto::new_request_id(),
                    device_id: owner.device.clone(),
                    target: Some(target.clone()),
                    ..Default::default()
                }),
                batch_id: "batch-mig-send".into(),
                purpose: Some(v1::StagePurpose::MessageBody as i32),
                ordinal: 0,
                digest: crate::staging::digest(body),
                chunk: body.to_vec(),
                final_chunk: true,
            },
        )
        .await
        .expect("stage message");

    let receipt = daemon
        .submit(
            &owner,
            v1::SendRequest {
                meta: Some(v1::CommandMeta {
                    client_request_id: akort_proto::new_request_id(),
                    device_id: owner.device.clone(),
                    target: Some(target),
                    ..Default::default()
                }),
                message_ref: stage.result,
                ..Default::default()
            },
        )
        .await
        .expect("send accepted");
    assert_eq!(receipt.phase, Some(v1::ReceiptPhase::Accepted as i32));

    let (pin, agent_pin_ref) = daemon.read(|state| {
        (
            state.get::<v1::Pin>(agent_id).cloned(),
            state
                .get::<v1::Agent>(agent_id)
                .and_then(|a| a.pin_ref.clone()),
        )
    });
    let pin = pin.expect("auto-pinned on Send");
    assert_eq!(pin.generation, 1);
    assert_eq!(pin.route.as_ref().unwrap().harness_key, "codex");
    assert_eq!(agent_pin_ref, pin.r#ref);

    let origin_pin_gen = daemon
        .query_ledger(move |sql| {
            let payload: Vec<u8> = sql.query_row(
                "SELECT payload FROM outbox WHERE kind = ?1 AND target_id = ?2",
                params![OUTBOX_KIND_SEND, agent_id],
                |row| row.get(0),
            )?;
            Ok(envelope::<TurnFence>(&payload, ENVELOPE_ORIGIN).map(|f| f.pin_gen))
        })
        .await
        .unwrap();
    assert_eq!(origin_pin_gen, Some(1));

    daemon.shutdown();
}
