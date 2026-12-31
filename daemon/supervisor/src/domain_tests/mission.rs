use std::sync::Arc;

use akort_daemon_mission::mission::test_support::{
    ENVELOPE_ORIGIN, envelope, try_pin_migrated_route,
};
use akort_proto::v1::{self, AgentState};
use rusqlite::params;

use crate::outbox::OUTBOX_KIND_SEND;
use crate::session::TurnFence;
use crate::state::AgentMeta;
use crate::storage::Tx;

#[tokio::test]
async fn try_pin_migrated_route_prefers_matching_harness_then_policy_then_first_ready() {
    use crate::clock::ManualClock;
    use crate::daemon::DaemonConfig;
    use crate::fixture::at;

    let dir = akort_daemon_mission::harness::session_store::test_support::TempDir::new(
        "mission-mig-route",
    );
    let daemon = crate::domain_tests::open(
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
    akort_daemon_runtime::bound::harness::write(&daemon, move |tx| {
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
    akort_daemon_runtime::bound::harness::write(&daemon, move |tx| {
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
    akort_daemon_runtime::bound::harness::write(&daemon, move |tx| {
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
    akort_daemon_runtime::bound::harness::write(&daemon, move |tx| {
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
    use crate::daemon::{Actor, DaemonConfig};
    use crate::fixture::at;

    let dir = akort_daemon_mission::harness::session_store::test_support::TempDir::new(
        "mission-mig-send",
    );
    let daemon = crate::domain_tests::open(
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

    akort_daemon_runtime::bound::harness::write(&daemon, {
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
            akort_daemon_mission::harness::session_store::write_migrated_thread_meta(
                tx.sql(),
                agent_id,
                &akort_daemon_mission::harness::session_store::MigratedThreadMeta {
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
                digest: akort_daemon_kernel::staging::digest(body),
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

mod queue_and_fences {
    use std::sync::Arc;

    use akort_daemon_mission::harness::session_store::test_support::TempDir;
    use akort_proto::v1::{self, AgentState, IssueCode, SendDeliveryMode};

    use crate::clock::ManualClock;
    use crate::daemon::{Actor, AkortDaemon, DaemonConfig};
    use crate::fixture::{at, ids};
    use crate::mcp::auth::{McpTokenAuthority, MintTokenSpec};
    use crate::routing::governance;
    use crate::state::{AgentMeta, MissionCheckpoint, TransferAck, ref_id};

    const AGENT: &str = "fence-agent";
    const THREAD: &str = "thread-fence-agent";
    const SCARCE_MODEL: &str = "gpt-6.3-astra";

    fn open(label: &str) -> (Arc<AkortDaemon>, TempDir) {
        let dir = TempDir::new(label);
        let config = DaemonConfig::new(dir.0.join("state"))
            .with_clock(Arc::new(ManualClock::new(at(10, 50))))
            .with_atlas_seed();
        (crate::domain_tests::open(config).expect("open daemon"), dir)
    }

    fn target() -> v1::Target {
        v1::Target {
            environment_id: ids::ENV_LOCAL.into(),
            thread_id: Some(THREAD.into()),
            entity_id: Some(AGENT.into()),
            ..Default::default()
        }
    }

    fn meta(actor: &Actor, target: v1::Target, expected_revision: u64) -> Option<v1::CommandMeta> {
        Some(v1::CommandMeta {
            client_request_id: akort_proto::new_request_id(),
            device_id: actor.device.clone(),
            target: Some(target),
            expected_revision,
        })
    }

    /// A busy agent, so a queued message stays queued.
    async fn seed_busy_agent(daemon: &AkortDaemon, mission_id: &'static str) {
        daemon
            .host(move |tx| {
                tx.put(v1::Agent {
                    r#ref: Some(tx.make_ref("agents", AGENT, 1)),
                    thread_id: THREAD.into(),
                    title: "Fenced".into(),
                    role_key: "coordinator".into(),
                    state: Some(AgentState::Running as i32),
                    execution_environment_id: tx.env.to_owned(),
                    ..Default::default()
                });
                let meta = AgentMeta {
                    mission_id: mission_id.into(),
                    turn_id: "turn-fence-1".into(),
                    turn_settled: false,
                    ..Default::default()
                };
                tx.internal().agents.insert(AGENT.into(), meta);
                Ok(())
            })
            .await
            .expect("host")
            .expect("seed agent");
    }

    async fn stage(daemon: &AkortDaemon, actor: &Actor, text: &str) -> v1::Ref {
        let request = v1::StageBatchRequest {
            meta: meta(actor, target(), 0),
            batch_id: format!("batch-{}", akort_proto::new_request_id()),
            purpose: Some(v1::StagePurpose::MessageBody as i32),
            ordinal: 0,
            digest: akort_daemon_kernel::staging::digest(text.as_bytes()),
            chunk: text.as_bytes().to_vec(),
            final_chunk: true,
        };
        let receipt = daemon.submit(actor, request).await.expect("stage");
        receipt.result.expect("staged body")
    }

    async fn send(
        daemon: &AkortDaemon,
        message: &v1::Ref,
        mode: Option<SendDeliveryMode>,
        owner_epoch: u64,
        expected_revision: u64,
    ) -> v1::Receipt {
        let owner = Actor::owner();
        let fenced = v1::Target {
            owner_epoch,
            ..target()
        };
        let request = v1::SendRequest {
            meta: meta(&owner, fenced, expected_revision),
            message_ref: Some(message.clone()),
            delivery_mode: mode.map(|mode| mode as i32),
            ..Default::default()
        };
        daemon.submit(&owner, request).await.expect("submit send")
    }

    fn refusal(receipt: &v1::Receipt) -> Option<(i32, Option<u64>)> {
        (receipt.phase == Some(v1::ReceiptPhase::Rejected as i32)).then(|| {
            let issue = receipt.issue.as_ref().expect("issue");
            (issue.code.expect("code"), issue.current_revision)
        })
    }

    fn revision_conflict(current: u64) -> Option<(i32, Option<u64>)> {
        Some((IssueCode::RevisionConflict as i32, Some(current)))
    }

    fn agent_revision(daemon: &AkortDaemon) -> u64 {
        daemon.read(|s| {
            let agent = s.get::<v1::Agent>(AGENT).expect("agent");
            akort_daemon_mission::mission::revision(&agent.r#ref)
        })
    }

    /// Everything a Send may write: the agent, its pin, its queue with send options, and its outbox rows.
    async fn footprint(daemon: &AkortDaemon) -> (String, i64) {
        let rows = daemon.read(|s| {
            let queue = s.rows::<v1::QueueItem>();
            let agent = s.get::<v1::Agent>(AGENT);
            let pin = s.get::<v1::Pin>(AGENT);
            let metas = &s.internal.queued_send_meta;
            format!("{agent:?} {pin:?} {queue:?} {metas:?}")
        });
        (rows, sends(daemon, AGENT).await)
    }

    /// Sends ever enqueued for `agent`, whatever became of them.
    async fn sends(daemon: &AkortDaemon, agent: &str) -> i64 {
        let agent = agent.to_owned();
        daemon
            .query_ledger(move |conn| {
                conn.query_row(
                    "SELECT COUNT(*) FROM outbox WHERE kind = 'send_agent' AND target_id = ?1",
                    [agent],
                    |row| row.get(0),
                )
                .map_err(Into::into)
            })
            .await
            .expect("outbox count")
    }

    #[tokio::test]
    async fn a_stale_fence_refuses_every_send_mode_and_writes_nothing() {
        let (daemon, _dir) = open("send-stale-fence");
        seed_busy_agent(&daemon, ids::MISSION_LIVE).await;
        let body = stage(&daemon, &Actor::owner(), "stale draft").await;
        let current = agent_revision(&daemon);
        let before = footprint(&daemon).await;
        for mode in [
            None,
            Some(SendDeliveryMode::Auto),
            Some(SendDeliveryMode::Queue),
            Some(SendDeliveryMode::Steer),
            Some(SendDeliveryMode::Restart),
        ] {
            let stale_owner = send(&daemon, &body, mode, 7, 0).await;
            assert_eq!(refusal(&stale_owner), revision_conflict(1), "{mode:?}");
            let stale_agent = send(&daemon, &body, mode, 1, current + 5).await;
            assert_eq!(
                refusal(&stale_agent),
                revision_conflict(current),
                "{mode:?}"
            );
            assert_eq!(footprint(&daemon).await, before, "{mode:?}");
        }
        daemon.shutdown();
    }

    #[tokio::test]
    async fn a_queued_draft_survives_agent_changes_but_not_a_missing_owner_record() {
        let (daemon, _dir) = open("send-draft");
        seed_busy_agent(&daemon, ids::MISSION_LIVE).await;
        let body = stage(&daemon, &Actor::owner(), "offline draft").await;
        let drafted_at = agent_revision(&daemon);
        daemon
            .host(|tx| {
                let mut agent = tx.get::<v1::Agent>(AGENT).cloned().expect("agent");
                akort_daemon_mission::mission::bump(&mut agent.r#ref);
                tx.put(agent);
                Ok(())
            })
            .await
            .expect("host")
            .expect("bump");
        assert!(agent_revision(&daemon) > drafted_at);
        let queued = send(&daemon, &body, Some(SendDeliveryMode::Queue), 1, 0).await;
        assert_eq!(refusal(&queued), None, "{queued:?}");
        let item = queued.result.expect("queue item").id;
        assert!(daemon.read(|s| {
            s.get::<v1::QueueItem>(&item).is_some()
                && s.internal.queued_send_meta.contains_key(&item)
        }));

        seed_busy_agent(&daemon, "mission-without-owner-record").await;
        let before = footprint(&daemon).await;
        let ownerless = send(&daemon, &body, Some(SendDeliveryMode::Queue), 1, 0).await;
        let code = refusal(&ownerless).map(|(code, _)| code);
        assert_eq!(code, Some(IssueCode::OwnershipUncertain as i32));
        assert_eq!(footprint(&daemon).await, before);
        daemon.shutdown();
    }

    #[tokio::test]
    async fn a_body_another_principal_staged_cannot_be_queued_or_swapped_in() {
        let (daemon, _dir) = open("send-foreign-body");
        seed_busy_agent(&daemon, ids::MISSION_LIVE).await;
        let owner = Actor::owner();
        let stranger = Actor::owner_with("someone-else", "desktop-local");
        let foreign = stage(&daemon, &stranger, "not yours").await;
        let before = footprint(&daemon).await;
        let denied = Some((IssueCode::PermissionDenied as i32, None));
        for mode in [SendDeliveryMode::Queue, SendDeliveryMode::Auto] {
            let refused = send(&daemon, &foreign, Some(mode), 0, 0).await;
            assert_eq!(refusal(&refused), denied, "{mode:?}");
            assert_eq!(footprint(&daemon).await, before, "{mode:?}");
        }

        let own = stage(&daemon, &owner, "mine").await;
        let queued = send(&daemon, &own, Some(SendDeliveryMode::Queue), 0, 0).await;
        let item = queued.result.expect("queue item");
        let before = footprint(&daemon).await;
        let swap = v1::EditQueueRequest {
            meta: meta(&owner, target_of_item(&item.id), item.revision),
            item_id: item.id.clone(),
            edit: Some(v1::edit_queue_request::Edit::ReplaceMessageRef(foreign)),
            ..Default::default()
        };
        let refused = daemon.submit(&owner, swap).await.expect("submit edit");
        assert_eq!(refusal(&refused), denied);
        assert_eq!(footprint(&daemon).await, before);
        daemon.shutdown();
    }

    fn target_of_item(item_id: &str) -> v1::Target {
        v1::Target {
            entity_id: Some(item_id.to_owned()),
            ..target()
        }
    }

    #[tokio::test]
    async fn the_mission_row_follows_an_ownership_move() {
        let (daemon, _dir) = open("owner-epoch-move");
        let mission_id = ids::MISSION_IMPORT;
        let row = |daemon: &AkortDaemon| {
            daemon.read(|s| {
                let mission = s.get::<v1::Mission>(mission_id).cloned().expect("mission");
                let meta = s.internal.missions[mission_id].owner_epoch;
                (mission.owner_epoch, meta, mission.r#ref.unwrap().revision)
            })
        };
        let (epoch, meta_epoch, revision) = row(&daemon);
        assert_eq!((epoch, meta_epoch), (1, 1));
        daemon
            .host(move |tx| {
                let checkpoint = v1::Ref {
                    kind: akort_daemon_mission::remote::CHECKPOINT_KIND.into(),
                    id: "ckpt-move".into(),
                    revision: 1,
                    environment_id: tx.env.to_owned(),
                };
                let mut mission = tx.get::<v1::Mission>(mission_id).cloned().expect("mission");
                mission.pause_phase = Some(v1::PausePhase::Paused as i32);
                tx.put(mission);
                let owner = tx.internal().missions.get_mut(mission_id).expect("meta");
                owner.checkpoint = Some(MissionCheckpoint {
                    checkpoint_id: checkpoint.id.clone(),
                    mission_revision: checkpoint.revision,
                    owner_epoch: 1,
                });
                let handoff_id = format!("handoff-{mission_id}-2");
                tx.put(v1::Handoff {
                    r#ref: Some(tx.make_ref("handoffs", &handoff_id, 1)),
                    mission_id: mission_id.into(),
                    source_environment_id: tx.env.to_owned(),
                    destination_environment_id: ids::ENV_STUDIO.into(),
                    handoff_fence: 2,
                    state: Some(v1::HandoffState::Preparing as i32),
                    checkpoint_ref: Some(checkpoint.clone()),
                    ..Default::default()
                });
                let ack = TransferAck {
                    destination_environment_id: ids::ENV_STUDIO.into(),
                    preparation_revision: 1,
                    checkpoint_id: checkpoint.id.clone(),
                    handoff_fence: 2,
                };
                tx.internal()
                    .transfer_acknowledgments
                    .insert(handoff_id, ack);
                let request = v1::HandoffMissionRequest {
                    meta: Some(v1::CommandMeta {
                        target: Some(v1::Target {
                            environment_id: tx.env.to_owned(),
                            mission_id: Some(mission_id.into()),
                            owner_epoch: 1,
                            ..Default::default()
                        }),
                        ..Default::default()
                    }),
                    destination_id: ids::ENV_STUDIO.into(),
                    checkpoint_ref: Some(checkpoint),
                    handoff_fence: 2,
                };
                akort_daemon_mission::remote::handoff_mission(tx, &request).map(drop)
            })
            .await
            .expect("host")
            .expect("handoff");
        let (epoch, meta_epoch, moved) = row(&daemon);
        assert_eq!((epoch, meta_epoch), (2, 2));
        assert!(moved > revision, "subscribers need a new row revision");
        daemon.shutdown();
    }

    async fn submit_spawn(
        daemon: &AkortDaemon,
        actor: &Actor,
        role_key: &str,
        action: v1::SpawnAction,
        edit: impl FnOnce(&mut v1::SpawnRequest),
    ) -> String {
        let mission = v1::Target {
            environment_id: ids::ENV_LOCAL.into(),
            mission_id: Some(ids::MISSION_LIVE.into()),
            ..Default::default()
        };
        let mut request = v1::SpawnRequest {
            meta: meta(actor, mission, 0),
            parent_id: ids::AGENT_COORDINATOR.into(),
            role_key: role_key.into(),
            action: Some(action as i32),
            task_text: Some("parked task".into()),
            ..Default::default()
        };
        edit(&mut request);
        let receipt = daemon.submit(actor, request).await.expect("submit spawn");
        assert_eq!(refusal(&receipt), None, "{receipt:?}");
        receipt.result.expect("child").id
    }

    async fn approve_model(daemon: &AkortDaemon, agent: &str) {
        let (request_id, binding) = daemon.read(|s| {
            s.rows::<v1::OwnerRequest>()
                .values()
                .filter(|request| request.source_id == agent && request.resolution.is_none())
                .find_map(|request| match request.body.as_ref() {
                    Some(v1::owner_request::Body::ModelApproval(body)) => {
                        Some((ref_id(&request.r#ref), body.binding.clone()))
                    }
                    _ => None,
                })
                .expect("open model card")
        });
        let owner = Actor::owner();
        let host = v1::Target {
            environment_id: ids::ENV_LOCAL.into(),
            ..Default::default()
        };
        let request = v1::ApproveModelRequest {
            meta: meta(&owner, host, 0),
            request_id,
            binding,
        };
        let receipt = daemon.submit(&owner, request).await.expect("approve");
        assert_eq!(refusal(&receipt), None, "{receipt:?}");
    }

    fn state_of(daemon: &AkortDaemon, agent: &str) -> Option<i32> {
        daemon.read(|s| s.get::<v1::Agent>(agent).and_then(|agent| agent.state))
    }

    async fn run_turn_end_hook(daemon: &AkortDaemon, agent: &str) {
        let agent = agent.to_owned();
        daemon
            .host(move |tx| akort_daemon_mission::mission::waves::on_turn_settled(tx, &agent))
            .await
            .expect("host")
            .expect("turn end hook");
    }

    #[tokio::test]
    async fn a_task_an_agent_parked_starts_once_after_the_owner_approves() {
        let (daemon, _dir) = open("parked-once");
        daemon
            .host(|tx| {
                tx.put(v1::FallbackPolicy {
                    r#ref: Some(tx.make_ref("policies", "policy-researcher", 1)),
                    scope: Some(v1::fallback_policy::Scope::RoleKey("researcher".into())),
                    primary: Some(v1::RouteTarget {
                        environment_id: tx.env.to_owned(),
                        harness_key: ids::HARNESS_CLAUDE.into(),
                        model_key: SCARCE_MODEL.into(),
                        pool_key: ids::POOL_CLAUDE.into(),
                        effort_key: None,
                        execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
                    }),
                    ..Default::default()
                });
                Ok(())
            })
            .await
            .expect("host")
            .expect("policy");
        let pin_generation = daemon.read(|s| {
            let pin = s.get::<v1::Pin>(ids::AGENT_COORDINATOR);
            pin.expect("seeded pin").generation
        });
        let spec = MintTokenSpec {
            agent_id: ids::AGENT_COORDINATOR.into(),
            role_key: "coordinator".into(),
            mission_id: ids::MISSION_LIVE.into(),
            owner_epoch: 1,
            pin_generation,
        };
        let authority = McpTokenAuthority::new().expect("authority");
        let minted = authority.mint_agent_token(&daemon, spec).await;
        let parent = Actor::agent(
            minted.expect("mint").token_id,
            ids::AGENT_COORDINATOR,
            "coordinator",
            ids::MISSION_LIVE,
            1,
            pin_generation,
        );
        let research = v1::SpawnAction::Research;
        let child = submit_spawn(&daemon, &parent, "researcher", research, |_| {}).await;
        assert_eq!(state_of(&daemon, &child), Some(AgentState::NeedsYou as i32));
        run_turn_end_hook(&daemon, &child).await;
        assert_eq!(sends(&daemon, &child).await, 0, "started before approval");

        approve_model(&daemon, &child).await;
        assert_eq!(state_of(&daemon, &child), Some(AgentState::Running as i32));
        run_turn_end_hook(&daemon, &child).await;
        assert_eq!(sends(&daemon, &child).await, 1);
        let items = daemon.read(|s| {
            let thread = &s.get::<v1::Agent>(&child).expect("child").thread_id;
            s.rows::<v1::QueueItem>()
                .values()
                .filter(|item| &item.thread_id == thread)
                .map(|item| (item.held, item.claim_id.is_some()))
                .collect::<Vec<_>>()
        });
        assert_eq!(items, [(false, true)], "the task is claimed, not held");
        daemon.shutdown();
    }

    #[tokio::test]
    async fn a_reused_reviewer_waiting_for_approval_starts_nothing_at_its_turn_end() {
        let (daemon, _dir) = open("reviewer-parked");
        let owner = Actor::owner();
        let review = v1::SpawnAction::RequestReview;
        let round = |head: &'static str| {
            move |request: &mut v1::SpawnRequest| {
                request.lane_id = ids::NODE_MAP_VIEW.into();
                request.head_sha = head.into();
                request.review_slot_id = "slot-parked".into();
            }
        };
        let reviewer = submit_spawn(&daemon, &owner, "reviewer", review, round("sha-1")).await;
        assert_eq!(sends(&daemon, &reviewer).await, 1, "round one starts");
        let id = reviewer.clone();
        let delivered = daemon.host(move |tx| {
            crate::domain_tests::forget_delivered_task(tx, &id);
            Ok(())
        });
        delivered.await.expect("host").expect("round one delivered");
        let model = daemon.read(|s| {
            let pin = s.get::<v1::Pin>(&reviewer).expect("reviewer pin");
            pin.route.as_ref().expect("route").model_key.clone()
        });
        daemon
            .host(move |tx| {
                let now = tx.now.timestamp_millis();
                governance::put_policy(tx.sql, "reviewer", &model, true, None, now)
                    .map(drop)
                    .map_err(|_| crate::error::issue(IssueCode::Unsupported))
            })
            .await
            .expect("host")
            .expect("gate the reviewer's model");
        let reused = submit_spawn(&daemon, &owner, "reviewer", review, round("sha-2")).await;
        assert_eq!(reused, reviewer);
        assert_eq!(
            state_of(&daemon, &reviewer),
            Some(AgentState::NeedsYou as i32)
        );

        let (turn, pin_generation) = daemon.active_turn(&reviewer).expect("turn");
        let generation = daemon.active_turn_generation(&reviewer).expect("gen");
        let ended = daemon.host(move |tx| {
            let agent = tx.internal().agents.get_mut(&reviewer).expect("meta");
            agent.turn_generation = generation.max(1);
            let generation = agent.turn_generation;
            akort_daemon_mission::scheduler::turn_boundary(
                tx,
                &reviewer,
                &turn,
                generation,
                pin_generation,
            )
            .map(|_| reviewer)
        });
        let reviewer = ended.await.expect("host").expect("turn end");
        assert_eq!(sends(&daemon, &reviewer).await, 0, "ran before approval");

        approve_model(&daemon, &reviewer).await;
        assert_eq!(sends(&daemon, &reviewer).await, 1);
        daemon.shutdown();
    }
}
