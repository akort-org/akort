use std::sync::Arc;

use crate::common;
use akort_daemon_authz::mcp_config::{ExternalMcpServerSpec, ExternalMcpTransport};
use akort_daemon_kernel::identity::{Actor, PeerTransport};
use akort_daemon_kernel::state::WaveMeta;
use akort_daemon_mcp::mcp::tools::dispatch_builtin_tool;
use akort_daemon_mission::mission::control;
use akort_daemon_runtime::daemon::AkortDaemon;
use akort_daemon_runtime::fixture::ids;
use akort_daemon_supervisor::watchers::run_due;
use akort_proto::v1;
use common::*;
use serde_json::json;

const LANE: &str = ids::NODE_MAP_VIEW;
const ATTEMPT: &str = "attempt-map-view-01";

fn seeded(name: &str) -> (TestDir, Arc<AkortDaemon>) {
    let dir = TestDir::new(name);
    let daemon = open_seeded(&dir, clock());
    (dir, daemon)
}

fn as_actor(actor: &Actor) -> Option<v1::CommandMeta> {
    let mut command = meta(mission(ids::MISSION_LIVE), 0);
    if let Some(m) = command.as_mut() {
        m.device_id = actor.device.clone();
    }
    command
}

async fn agent_actor(daemon: &AkortDaemon, token: &str, agent: &str, role: &str) -> Actor {
    let pin_agent = agent.to_owned();
    let pin_generation = daemon
        .host(move |tx| {
            if let Some(pin) = tx.get::<v1::Pin>(&pin_agent) {
                return Ok(pin.generation);
            }
            let generation =
                akort_daemon_authz::agent_tokens::next_pin_generation(tx, &pin_agent, 1)?;
            let pin_ref = tx.make_ref("pins", &pin_agent, generation);
            tx.put(v1::Pin {
                r#ref: Some(pin_ref.clone()),
                agent_id: pin_agent.clone(),
                generation,
                ..Default::default()
            });
            if let Some(mut row) = tx.get::<v1::Agent>(&pin_agent).cloned() {
                row.pin_ref = Some(pin_ref);
                tx.put(row);
            }
            Ok(generation)
        })
        .await
        .expect("host")
        .expect("pin");
    let owner_epoch = daemon.read(|s| {
        s.internal
            .missions
            .get(ids::MISSION_LIVE)
            .map_or(1, |m| m.owner_epoch)
    });
    let bearer = format!("akort-agent:{token}:a1b2c3d4e5f60718293a4b5c6d7e8f90");
    let digest = akort_daemon_kernel::identity::token_digest_hex(&bearer);
    let (token, agent, role) = (token.to_owned(), agent.to_owned(), role.to_owned());
    daemon
        .host(move |tx| {
            tx.sql
                .execute(
                    "INSERT INTO agent_tokens (token_id, agent_id, role_key, mission_id, owner_epoch, pin_generation, secret_digest, revoked)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0)",
                    rusqlite::params![
                        token,
                        agent,
                        role,
                        ids::MISSION_LIVE,
                        owner_epoch as i64,
                        pin_generation as i64,
                        digest
                    ],
                )
                .map_err(|_| akort_daemon_kernel::error::issue(v1::IssueCode::Unsupported))?;
            Ok(())
        })
        .await
        .expect("host")
        .expect("token");
    daemon
        .authenticate_request(None, None, Some(&bearer), PeerTransport::UnixSocket)
        .await
        .expect("authenticate agent")
}

/// Seeds one stage with `(check_id, expected_kind)` required checks.
async fn seed_stage(
    daemon: &AkortDaemon,
    stage_id: &'static str,
    owner: (&'static str, &'static str),
    checks: &'static [(&'static str, &'static str)],
) {
    daemon
        .host(move |tx| {
            tx.put(v1::Stage {
                r#ref: Some(tx.make_ref("stages", stage_id, 1)),
                owner: Some(tx.make_ref(owner.0, owner.1, 1)),
                ordinal: 1,
                name: stage_id.into(),
                ..Default::default()
            });
            for (index, (check_id, kind)) in checks.iter().enumerate() {
                tx.put(v1::StageCheck {
                    r#ref: Some(tx.make_ref("stage_checks", check_id, 1)),
                    stage_id: stage_id.into(),
                    ordinal: index as u64 + 1,
                    name: (*check_id).into(),
                    expected_kind: (*kind).into(),
                    required: true,
                    ..Default::default()
                });
            }
            Ok(())
        })
        .await
        .expect("host")
        .expect("seed stage");
}

fn attestation_ref(id: &str) -> v1::Ref {
    v1::Ref {
        kind: "attestations".into(),
        id: id.into(),
        revision: 1,
        ..Default::default()
    }
}

async fn update_stage(
    daemon: &AkortDaemon,
    actor: &Actor,
    check_id: &str,
    evidence: Option<v1::Ref>,
    waive: Option<&str>,
) -> v1::Receipt {
    daemon
        .submit(
            actor,
            v1::UpdateStageRequest {
                meta: as_actor(actor),
                check_id: check_id.into(),
                evidence_ref: evidence,
                waive_reason: waive.map(str::to_owned),
            },
        )
        .await
        .expect("submit")
}

fn check(daemon: &AkortDaemon, id: &str) -> v1::StageCheck {
    daemon.read(|s| s.get::<v1::StageCheck>(id).cloned().expect("check"))
}

#[tokio::test]
async fn stage_evidence_binds_to_the_current_attempt_revision_and_kind() {
    let (_dir, daemon) = seeded("stage-binding");
    seed_stage(
        &daemon,
        "stage-bind",
        ("plan_nodes", LANE),
        &[("check-verify", "verification"), ("check-art", "artifact")],
    )
    .await;
    let owner = owner();
    let good = attestation_ref(ATTEMPT);

    let wrong_kind = v1::Ref {
        kind: "artifacts".into(),
        ..good.clone()
    };
    assert_rejected(
        &update_stage(&daemon, &owner, "check-verify", Some(wrong_kind), None).await,
        v1::IssueCode::InvalidArgument,
    );
    assert_rejected(
        &update_stage(
            &daemon,
            &owner,
            "check-verify",
            Some(attestation_ref("attempt-from-an-older-head")),
            None,
        )
        .await,
        v1::IssueCode::StaleTurn,
    );
    assert_rejected(
        &update_stage(&daemon, &owner, "check-verify", None, None).await,
        v1::IssueCode::InvalidArgument,
    );

    daemon
        .host(|tx| {
            tx.internal()
                .nodes
                .get_mut(LANE)
                .expect("lane")
                .attestation
                .as_mut()
                .expect("attestation")
                .passed = None;
            Ok(())
        })
        .await
        .expect("host")
        .expect("unsettle");
    assert_rejected(
        &update_stage(&daemon, &owner, "check-verify", Some(good.clone()), None).await,
        v1::IssueCode::GateBlocked,
    );

    daemon
        .host(|tx| {
            tx.internal()
                .nodes
                .get_mut(LANE)
                .expect("lane")
                .attestation
                .as_mut()
                .expect("attestation")
                .passed = Some(true);
            let mut node = tx.get::<v1::PlanNode>(LANE).cloned().expect("node");
            node.evidence_revision += 1;
            tx.put(node);
            Ok(())
        })
        .await
        .expect("host")
        .expect("evidence moved on");
    assert_rejected(
        &update_stage(&daemon, &owner, "check-verify", Some(good.clone()), None).await,
        v1::IssueCode::StaleTurn,
    );

    daemon
        .host(|tx| {
            let mut node = tx.get::<v1::PlanNode>(LANE).cloned().expect("node");
            node.evidence_revision -= 1;
            tx.put(node);
            Ok(())
        })
        .await
        .expect("host")
        .expect("evidence restored");
    let move_head = |head: &'static str| {
        daemon.host(move |tx| {
            let mut pr = tx.get::<v1::PullRequest>(ids::PR_248).cloned().expect("pr");
            pr.head_sha = head.into();
            tx.put(pr);
            Ok(())
        })
    };
    move_head("a-newer-head")
        .await
        .expect("host")
        .expect("push");
    assert_rejected(
        &update_stage(&daemon, &owner, "check-verify", Some(good.clone()), None).await,
        v1::IssueCode::StaleTurn,
    );
    move_head(ids::HEAD_248)
        .await
        .expect("host")
        .expect("revert");
    assert_accepted(&update_stage(&daemon, &owner, "check-verify", Some(good), None).await);
    let satisfied = check(&daemon, "check-verify");
    assert!(satisfied.satisfied && satisfied.verified_by.is_some());
    assert_eq!(
        daemon.read(|s| s
            .get::<v1::Stage>("stage-bind")
            .map(|s| (s.satisfied, s.required))),
        Some((1, 2))
    );

    assert_rejected(
        &update_stage(
            &daemon,
            &owner,
            "check-art",
            Some(attestation_ref("not-an-artifact")),
            None,
        )
        .await,
        v1::IssueCode::InvalidArgument,
    );
    let artifact = |id: &str| v1::Ref {
        kind: "artifacts".into(),
        id: id.into(),
        revision: 1,
        ..Default::default()
    };
    assert_rejected(
        &update_stage(
            &daemon,
            &owner,
            "check-art",
            Some(artifact("art-missing")),
            None,
        )
        .await,
        v1::IssueCode::InvalidArgument,
    );
    daemon
        .host(|tx| {
            for (id, author) in [
                ("art-same-author-elsewhere", ids::AGENT_MAP_VIEW),
                ("art-authored-only", ids::AGENT_MAP_VIEW),
                ("art-linked", "host"),
            ] {
                tx.put(v1::Artifact {
                    r#ref: Some(tx.make_ref("artifacts", id, 1)),
                    author_id: author.into(),
                    ..Default::default()
                });
            }
            tx.internal()
                .nodes
                .get_mut(LANE)
                .expect("lane")
                .attestation
                .as_mut()
                .expect("attestation")
                .artifact_ref = Some("art-linked".into());
            tx.internal()
                .nodes
                .get_mut(ids::NODE_LOCATION_STREAM)
                .expect("other lane")
                .attestation = Some(akort_daemon_kernel::state::Attestation {
                artifact_ref: Some("art-same-author-elsewhere".into()),
                ..Default::default()
            });
            Ok(())
        })
        .await
        .expect("host")
        .expect("artifacts");
    for unbound in ["art-authored-only", "art-same-author-elsewhere"] {
        assert_rejected(
            &update_stage(&daemon, &owner, "check-art", Some(artifact(unbound)), None).await,
            v1::IssueCode::InvalidArgument,
        );
    }
    assert_accepted(
        &update_stage(
            &daemon,
            &owner,
            "check-art",
            Some(artifact("art-linked")),
            None,
        )
        .await,
    );

    daemon
        .host(|tx| control::reopen_checks_for(tx, LANE))
        .await
        .expect("host")
        .expect("reopen");
    let reopened = check(&daemon, "check-verify");
    assert!(
        !reopened.satisfied && reopened.verified_by.is_none() && reopened.evidence_ref.is_none()
    );
    assert!(
        check(&daemon, "check-art").satisfied,
        "only verification checks reopen"
    );
    assert_eq!(
        daemon.read(|s| s.get::<v1::Stage>("stage-bind").map(|s| s.satisfied)),
        Some(1)
    );
    shutdown(daemon);
}

#[tokio::test]
async fn a_lane_without_a_pr_verifies_against_its_own_attestation_tuple() {
    let (_dir, daemon) = seeded("stage-no-pr");
    let lane = ids::NODE_MOBILE_BUNDLE;
    assert_eq!(
        daemon.read(|s| s
            .rows::<v1::PullRequest>()
            .values()
            .filter(|pr| pr.lane_id == lane)
            .count()),
        0,
        "the lane has no PR"
    );
    seed_stage(
        &daemon,
        "stage-no-pr",
        ("plan_nodes", lane),
        &[("check-no-pr", "verification")],
    )
    .await;
    daemon
        .host(move |tx| {
            let evidence_revision = tx
                .get::<v1::PlanNode>(lane)
                .map(|node| node.evidence_revision)
                .expect("node");
            tx.internal().nodes.get_mut(lane).expect("meta").attestation =
                Some(akort_daemon_kernel::state::Attestation {
                    head_sha: "deadbeef".into(),
                    attempt_id: "attempt-no-pr".into(),
                    passed: Some(true),
                    evidence_revision,
                    ..Default::default()
                });
            Ok(())
        })
        .await
        .expect("host")
        .expect("attest");
    let owner = owner();
    assert_rejected(
        &update_stage(
            &daemon,
            &owner,
            "check-no-pr",
            Some(attestation_ref("attempt-old")),
            None,
        )
        .await,
        v1::IssueCode::StaleTurn,
    );
    assert_accepted(
        &update_stage(
            &daemon,
            &owner,
            "check-no-pr",
            Some(attestation_ref("attempt-no-pr")),
            None,
        )
        .await,
    );
    shutdown(daemon);
}

#[tokio::test]
async fn waivers_need_a_reason_and_a_coordinator_and_ownership_is_enforced() {
    let (_dir, daemon) = seeded("stage-waiver");
    seed_stage(
        &daemon,
        "stage-waive",
        ("agents", ids::AGENT_ROUTE_REPLAY),
        &[("check-waive", "artifact")],
    )
    .await;
    let as_agent = |agent: &'static str, reason: Option<&'static str>| {
        daemon.host(move |tx| {
            tx.actor = agent;
            control::update_stage(
                tx,
                &v1::UpdateStageRequest {
                    meta: meta(mission(ids::MISSION_LIVE), 0),
                    check_id: "check-waive".into(),
                    evidence_ref: None,
                    waive_reason: reason.map(str::to_owned),
                },
            )
        })
    };
    let reject = |result: Result<_, akort_daemon_kernel::error::Rejection>| {
        result.expect_err("rejected").code()
    };

    // The reviewer owns the stage but may not waive; a lead outside its lineage may not touch it.
    assert_eq!(
        reject(
            as_agent(ids::AGENT_ROUTE_REPLAY, Some("skip"))
                .await
                .expect("host")
        ),
        Some(v1::IssueCode::PermissionDenied)
    );
    assert_eq!(
        reject(
            as_agent(ids::AGENT_QUALITY, Some("skip"))
                .await
                .expect("host")
        ),
        Some(v1::IssueCode::PermissionDenied)
    );
    assert_eq!(
        reject(
            as_agent(ids::AGENT_MAP_VIEW, Some("   "))
                .await
                .expect("host")
        ),
        Some(v1::IssueCode::InvalidArgument)
    );
    assert!(!check(&daemon, "check-waive").satisfied);

    as_agent(ids::AGENT_MAP_VIEW, Some("covered elsewhere"))
        .await
        .expect("host")
        .expect("ancestor lead waives");
    let waived = check(&daemon, "check-waive");
    assert!(waived.satisfied);
    assert_eq!(waived.verified_by.as_deref(), Some(ids::AGENT_MAP_VIEW));
    let waiver = waived.waiver.expect("waiver");
    assert_eq!(
        (waiver.actor_id.as_str(), waiver.reason.as_str()),
        (ids::AGENT_MAP_VIEW, "covered elsewhere")
    );

    let receipt = update_stage(&daemon, &owner(), "check-waive", None, Some("")).await;
    assert_rejected(&receipt, v1::IssueCode::InvalidArgument);
    assert_accepted(
        &update_stage(
            &daemon,
            &owner(),
            "check-waive",
            None,
            Some("owner override"),
        )
        .await,
    );
    shutdown(daemon);
}

async fn nudge(daemon: &AkortDaemon, agent: &'static str) -> bool {
    daemon
        .host(move |tx| control::nudge_unmet(tx, agent))
        .await
        .expect("host")
        .expect("nudge")
}

fn b_blocked(blockers: &[v1::Blocker]) -> Vec<String> {
    let mut seen: Vec<String> = blockers
        .iter()
        .map(|b| {
            let blocked = b.blocked.as_ref().expect("blocked");
            format!("{}/{}", blocked.kind, blocked.id)
        })
        .collect();
    seen.dedup();
    seen
}

#[tokio::test]
async fn first_incomplete_attempt_commits_the_nudge_and_later_attempts_find_it_spent() {
    let (_dir, daemon) = seeded("stage-nudge");
    let agent = ids::AGENT_MAP_VIEW;
    seed_stage(
        &daemon,
        "stage-nudge",
        ("agents", agent),
        &[("check-n1", "artifact")],
    )
    .await;
    let nudges = |daemon: &AkortDaemon| count(daemon, "SELECT COUNT(*) FROM stage_nudges");
    let wakes = |daemon: &AkortDaemon| inbox_entries(daemon, "stage_nudge:") as i64;

    assert!(
        nudge(&daemon, agent).await,
        "first attempt commits the nudge"
    );
    assert_eq!((nudges(&daemon), wakes(&daemon)), (1, 1));
    assert!(
        !nudge(&daemon, agent).await,
        "same turn: nothing new to write"
    );
    daemon
        .host(move |tx| control::on_turn_end(tx, agent))
        .await
        .expect("host")
        .expect("turn end");
    assert_eq!((nudges(&daemon), wakes(&daemon)), (1, 1));
    assert_eq!(
        daemon.read(|s| control::unmet_required_stages(s, agent)),
        ["stage-nudge"],
        "still unmet, so a completion gate rejects after the committed nudge"
    );

    daemon
        .host(move |tx| {
            tx.internal().agents.get_mut(agent).expect("meta").turn_id = "turn-next".into();
            control::on_turn_end(tx, agent)
        })
        .await
        .expect("host")
        .expect("next turn");
    assert_eq!(
        (nudges(&daemon), wakes(&daemon)),
        (1, 1),
        "an unchanged blocker state never re-nudges on a later turn"
    );

    daemon
        .host(move |tx| {
            let mut changed = tx
                .get::<v1::StageCheck>("check-n1")
                .cloned()
                .expect("check");
            if let Some(r) = changed.r#ref.as_mut() {
                r.revision += 1;
            }
            tx.put(changed);
            tx.internal().agents.get_mut(agent).expect("meta").turn_id = "turn-changed".into();
            control::on_turn_end(tx, agent)
        })
        .await
        .expect("host")
        .expect("changed state");
    assert_eq!(
        (nudges(&daemon), wakes(&daemon)),
        (2, 2),
        "a changed blocker state nudges once more"
    );

    update_stage(&daemon, &owner(), "check-n1", None, Some("not needed")).await;
    daemon
        .host(move |tx| {
            tx.internal().agents.get_mut(agent).expect("meta").turn_id = "turn-after".into();
            Ok(())
        })
        .await
        .expect("host")
        .expect("turn");
    assert!(
        !nudge(&daemon, agent).await,
        "a waived check no longer nudges"
    );
    assert!(
        daemon
            .read(|s| control::unmet_required_stages(s, agent))
            .is_empty()
    );
    shutdown(daemon);
}

fn request(daemon: &AkortDaemon, id: &str) -> v1::OwnerRequest {
    daemon.read(|s| s.get::<v1::OwnerRequest>(id).cloned().expect("request"))
}

fn addressee(request: &v1::OwnerRequest) -> (String, String) {
    let route = request.route_ref.as_ref().expect("route");
    (route.kind.clone(), route.id.clone())
}

fn agent_state(daemon: &AkortDaemon, id: &str) -> Option<v1::AgentState> {
    daemon.read(|s| {
        s.get::<v1::Agent>(id)
            .and_then(|a| a.state)
            .and_then(|raw| v1::AgentState::try_from(raw).ok())
    })
}

async fn as_agent(
    daemon: &AkortDaemon,
    agent: &'static str,
    run: impl FnOnce(&mut akort_daemon_kernel::storage::Tx) -> akort_daemon_kernel::storage::Decision
    + Send
    + 'static,
) -> akort_daemon_kernel::storage::Decision {
    daemon
        .host(move |tx| {
            tx.actor = agent;
            run(tx)
        })
        .await
        .expect("host")
}

#[tokio::test]
async fn ask_parent_routes_to_the_parent_and_escalate_walks_up_to_the_owner() {
    let (_dir, daemon) = seeded("ask-escalate");
    let asker = ids::AGENT_MAP_VIEW;
    daemon
        .host(|tx| {
            tx.internal().wave_meta.insert(
                "wave-pending".into(),
                WaveMeta {
                    retired: true,
                    wake_pending: Some(Default::default()),
                    ..Default::default()
                },
            );
            Ok(())
        })
        .await
        .expect("host")
        .expect("pending wake");
    let wave_meta_before = daemon.read(|s| s.internal.wave_meta.clone());

    let asked = as_agent(&daemon, asker, |tx| {
        control::ask_parent(
            tx,
            &v1::AskParentRequest {
                meta: None,
                question: "Which branch should I use?".into(),
                ..Default::default()
            },
        )
    })
    .await
    .expect("ask");
    let id = asked.result.expect("request ref").id;
    let open = request(&daemon, &id);
    assert_eq!(
        addressee(&open),
        ("agents".into(), ids::AGENT_CLIENT.into())
    );
    assert!(open.blocking && open.resolution.is_none() && open.source_id == asker);
    assert!(matches!(
        open.body,
        Some(v1::owner_request::Body::Escalation(_))
    ));
    assert_eq!(agent_state(&daemon, asker), Some(v1::AgentState::Waiting));
    assert_eq!(
        daemon.read(|s| s.internal.wave_meta.clone()),
        wave_meta_before,
        "ask_parent never touches a pending wave wake"
    );
    let duplicate = as_agent(&daemon, asker, |tx| {
        control::ask_parent(
            tx,
            &v1::AskParentRequest {
                meta: None,
                question: "May I ask twice?".into(),
                ..Default::default()
            },
        )
    })
    .await
    .expect_err("one open ask per agent");
    assert_eq!(duplicate.code(), Some(v1::IssueCode::RevisionConflict));

    let escalate = |id: String| v1::EscalateRequest {
        meta: None,
        request_id: id,
    };
    let stranger = as_agent(&daemon, ids::AGENT_QUALITY, {
        let id = id.clone();
        move |tx| control::escalate(tx, &escalate(id))
    })
    .await
    .expect_err("unrelated lead");
    assert_eq!(stranger.code(), Some(v1::IssueCode::PermissionDenied));

    as_agent(&daemon, asker, {
        let id = id.clone();
        move |tx| control::escalate(tx, &escalate(id))
    })
    .await
    .expect("to grandparent");
    assert_eq!(
        addressee(&request(&daemon, &id)),
        ("agents".into(), ids::AGENT_COORDINATOR.into())
    );
    assert_eq!(agent_state(&daemon, asker), Some(v1::AgentState::Waiting));

    as_agent(&daemon, ids::AGENT_COORDINATOR, {
        let id = id.clone();
        move |tx| control::escalate(tx, &escalate(id))
    })
    .await
    .expect("to the owner");
    assert_eq!(addressee(&request(&daemon, &id)).0, "environments");
    assert_eq!(agent_state(&daemon, asker), Some(v1::AgentState::NeedsYou));
    let top = as_agent(&daemon, ids::AGENT_COORDINATOR, {
        let id = id.clone();
        move |tx| control::escalate(tx, &escalate(id))
    })
    .await
    .expect_err("nothing above the owner");
    assert_eq!(top.code(), Some(v1::IssueCode::GateBlocked));

    let root_asks = as_agent(&daemon, ids::AGENT_COORDINATOR, |tx| {
        control::ask_parent(
            tx,
            &v1::AskParentRequest {
                meta: None,
                question: "Should the mission go on?".into(),
                ..Default::default()
            },
        )
    })
    .await
    .expect("root asks the owner");
    let root_request = request(&daemon, &root_asks.result.expect("ref").id);
    assert_eq!(addressee(&root_request).0, "environments");
    assert_eq!(
        agent_state(&daemon, ids::AGENT_COORDINATOR),
        Some(v1::AgentState::NeedsYou)
    );
    shutdown(daemon);
}

#[tokio::test]
async fn answering_an_ask_parent_resumes_the_waiting_asker() {
    let (_dir, daemon) = seeded("ask-answer");
    let asker = ids::AGENT_MAP_VIEW;
    let asked = as_agent(&daemon, asker, |tx| {
        control::ask_parent(
            tx,
            &v1::AskParentRequest {
                meta: None,
                question: "Which file do you mean?".into(),
                ..Default::default()
            },
        )
    })
    .await
    .expect("ask");
    let id = asked.result.expect("request ref").id;
    assert_eq!(agent_state(&daemon, asker), Some(v1::AgentState::Waiting));

    let answered = daemon
        .submit(
            &owner(),
            v1::AnswerRequestRequest {
                meta: meta(mission(ids::MISSION_LIVE), 1),
                request_id: id,
                answer: Some(v1::RequestAnswer {
                    answer: Some(v1::request_answer::Answer::OptionKey("go".into())),
                }),
            },
        )
        .await
        .expect("submit");
    assert_accepted(&answered);
    assert_eq!(agent_state(&daemon, asker), Some(v1::AgentState::Running));
    assert_eq!(
        answer_turns(&daemon),
        1,
        "the asker's next turn is scheduled"
    );
    shutdown(daemon);
}

#[tokio::test]
async fn wave_open_retry_with_the_same_request_id_returns_the_same_wave() {
    let (_dir, daemon) = seeded("wave-open-replay");
    let args = json!({
        "action": "open",
        "parent_id": ids::AGENT_COORDINATOR,
        "expected_count": 2,
        "client_request_id": akort_proto::new_request_id(),
    });
    let waves = |daemon: &AkortDaemon| daemon.read(|s| s.tables.waves.len());
    let before = waves(&daemon);
    let owner = owner();
    let call = || dispatch_builtin_tool(&daemon, &owner, "akort.wave_manage", args.clone());
    let first = call().await.expect("open");
    assert!(!first.is_error, "{}", first.payload);
    let replay = call().await.expect("replayed open");
    assert!(!replay.is_error, "{}", replay.payload);
    assert_eq!(replay.payload["result"], first.payload["result"]);
    assert_eq!(waves(&daemon), before + 1);
    let wave_id = first.payload["result"]["id"].as_str().expect("wave id");
    assert!(
        uuid::Uuid::parse_str(wave_id).is_ok_and(|id| id.get_version_num() == 7),
        "{wave_id}"
    );
    shutdown(daemon);
}

async fn answer_over_mcp(
    daemon: &AkortDaemon,
    actor: &Actor,
    tool: &str,
    args: serde_json::Value,
) -> Result<akort_daemon_mcp::mcp::tools::ToolCallResult, akort_daemon_authz::mcp_error::McpError> {
    dispatch_builtin_tool(daemon, actor, tool, args).await
}

fn answer_args(id: &str) -> serde_json::Value {
    json!({ "action": "answer", "request_id": id, "option_key": "go", "expected_revision": 1 })
}

fn answer_turns(daemon: &AkortDaemon) -> i64 {
    inbox_entries(daemon, "request_answer:") as i64
}

/// System wakes queued for the agents' next turns whose key starts with `prefix`.
fn inbox_entries(daemon: &AkortDaemon, prefix: &str) -> usize {
    daemon.read(|s| {
        s.internal
            .agents
            .values()
            .flat_map(|meta| meta.system_inbox.iter())
            .filter(|wake| wake.key.starts_with(prefix))
            .count()
    })
}

#[tokio::test]
async fn a_parent_answers_a_routed_question_over_mcp_and_the_child_gets_a_turn() {
    let (_dir, daemon) = seeded("parent-answers");
    let asker = agent_actor(&daemon, "tok-asker", ids::AGENT_MAP_VIEW, "lead").await;
    let parent = agent_actor(&daemon, "tok-parent", ids::AGENT_CLIENT, "lead").await;
    let stranger = agent_actor(&daemon, "tok-stranger", ids::AGENT_QUALITY, "lead").await;
    let asked = daemon
        .submit(
            &asker,
            v1::AskParentRequest {
                meta: as_actor(&asker),
                question: "Which region comes first?".into(),
                ..Default::default()
            },
        )
        .await
        .expect("ask");
    assert_accepted(&asked);
    let id = asked.result.expect("request ref").id;
    assert!(
        answer_over_mcp(&daemon, &stranger, "akort.escalate", answer_args(&id))
            .await
            .is_err(),
        "only the addressee answers"
    );
    assert_eq!(
        agent_state(&daemon, ids::AGENT_MAP_VIEW),
        Some(v1::AgentState::Waiting)
    );
    assert_eq!(answer_turns(&daemon), 0);

    let answered = answer_over_mcp(&daemon, &parent, "akort.escalate", answer_args(&id))
        .await
        .expect("parent answers");
    assert!(!answered.is_error, "{}", answered.payload);
    assert!(request(&daemon, &id).resolution.is_some());
    assert_eq!(
        agent_state(&daemon, ids::AGENT_MAP_VIEW),
        Some(v1::AgentState::Running)
    );
    assert_eq!(
        answer_turns(&daemon),
        1,
        "the child's continuation turn is scheduled"
    );
    shutdown(daemon);
}

#[tokio::test]
async fn an_implementer_parent_answers_through_ask_parent_and_a_retry_replays() {
    let (_dir, daemon) = seeded("ask-parent-answer");
    daemon
        .host(|tx| {
            for (id, parent, role) in [
                ("agent-impl-parent", ids::AGENT_COORDINATOR, "implementer"),
                ("agent-impl-child", "agent-impl-parent", "researcher"),
            ] {
                tx.internal()
                    .agents
                    .entry(id.into())
                    .or_default()
                    .mission_id = ids::MISSION_LIVE.into();
                tx.put(v1::Agent {
                    r#ref: Some(tx.make_ref("agents", id, 1)),
                    parent_id: Some(parent.into()),
                    thread_id: format!("thread-{id}"),
                    role_key: role.into(),
                    state: Some(v1::AgentState::Running as i32),
                    ..Default::default()
                });
            }
            Ok(())
        })
        .await
        .expect("host")
        .expect("seed agents");
    let child = agent_actor(&daemon, "tok-ichild", "agent-impl-child", "researcher").await;
    let parent = agent_actor(&daemon, "tok-iparent", "agent-impl-parent", "implementer").await;
    let asked = daemon
        .submit(
            &child,
            v1::AskParentRequest {
                meta: as_actor(&child),
                question: "Can I drop the old index?".into(),
                ..Default::default()
            },
        )
        .await
        .expect("ask");
    assert_accepted(&asked);
    let id = asked.result.expect("request ref").id;

    let denied = answer_over_mcp(&daemon, &parent, "akort.escalate", answer_args(&id)).await;
    assert!(denied.is_err(), "an implementer holds no escalate tool");
    let mut args = answer_args(&id);
    args["client_request_id"] = json!(akort_proto::new_request_id());
    let first = answer_over_mcp(&daemon, &parent, "akort.ask_parent", args.clone())
        .await
        .expect("answer through ask_parent");
    assert!(!first.is_error, "{}", first.payload);
    let retry = answer_over_mcp(&daemon, &parent, "akort.ask_parent", args)
        .await
        .expect("a retry with the same client_request_id replays");
    assert_eq!(retry.payload, first.payload);
    assert_eq!(
        answer_turns(&daemon),
        1,
        "answered, and the child resumed, once"
    );
    assert_eq!(
        agent_state(&daemon, "agent-impl-child"),
        Some(v1::AgentState::Running)
    );
    shutdown(daemon);
}

#[tokio::test]
async fn coordinators_may_waive_and_devices_may_not() {
    let (_dir, daemon) = seeded("waiver-roles");
    seed_stage(
        &daemon,
        "stage-roles",
        ("agents", ids::AGENT_ROUTE_REPLAY),
        &[("check-lead", "artifact"), ("check-device", "artifact")],
    )
    .await;
    let lead = agent_actor(&daemon, "tok-waiver", ids::AGENT_CLIENT, "lead").await;
    assert_accepted(&update_stage(&daemon, &lead, "check-lead", None, Some("covered")).await);
    assert!(check(&daemon, "check-lead").waiver.is_some());

    let device = Actor::device("principal-owner", ids::DEVICE_PHONE);
    let denied = daemon
        .submit(
            &device,
            v1::UpdateStageRequest {
                meta: as_actor(&device),
                check_id: "check-device".into(),
                evidence_ref: None,
                waive_reason: Some("phone says so".into()),
            },
        )
        .await
        .expect_err("devices cannot waive");
    assert_eq!(denied.code(), tonic::Code::PermissionDenied);
    assert!(!check(&daemon, "check-device").satisfied);
    shutdown(daemon);
}

#[tokio::test]
async fn stage_ref_selects_the_stage_tree_and_the_completion_gate_commits_one_nudge_then_rejects() {
    let (_dir, daemon) = seeded("stage-ref");
    let agent = ids::AGENT_MAP_VIEW;
    seed_stage(
        &daemon,
        "s-root",
        ("missions", ids::MISSION_LIVE),
        &[("c-root", "artifact")],
    )
    .await;
    seed_stage(
        &daemon,
        "s-child",
        ("missions", ids::MISSION_LIVE),
        &[("c-child", "artifact")],
    )
    .await;
    seed_stage(
        &daemon,
        "s-owned",
        ("agents", agent),
        &[("c-owned", "artifact")],
    )
    .await;
    daemon
        .host(move |tx| {
            let mut child = tx.get::<v1::Stage>("s-child").cloned().expect("child");
            child.parent_stage = Some(tx.make_ref("stages", "s-root", 1));
            tx.put(child);
            let mut row = tx.get::<v1::Agent>(agent).cloned().expect("agent");
            row.stage_ref = Some(tx.make_ref("stages", "s-root", 1));
            tx.put(row);
            Ok(())
        })
        .await
        .expect("host")
        .expect("bind stage_ref");
    assert_eq!(
        daemon.read(|s| control::unmet_required_stages(s, agent)),
        ["s-child", "s-root"],
        "stage_ref wins over ownership"
    );

    let gate = || daemon.host(move |tx| control::completion_gate(tx, agent));
    assert!(
        gate()
            .await
            .expect("host")
            .expect("first attempt is an Ok non-completion")
    );
    let spent = gate()
        .await
        .expect("host")
        .expect_err("later attempts reject");
    assert_eq!(spent.code(), Some(v1::IssueCode::GateBlocked));
    assert_eq!(count(&daemon, "SELECT COUNT(*) FROM stage_nudges"), 2);

    let blockers = || daemon.read(|s| control::stage_blockers(s, "env-local", agent));
    let listed = blockers();
    assert_eq!(
        listed
            .iter()
            .map(|b| b.blocking.as_ref().expect("blocking").id.as_str())
            .collect::<Vec<_>>(),
        ["c-child", "c-root"],
        "one blocker per unmet check of the stage_ref tree, never the owned stage"
    );
    assert!(
        listed
            .iter()
            .all(|b| b.reason_code == control::STAGE_CHECK_UNMET)
    );
    assert_eq!(b_blocked(&listed), [format!("agents/{agent}")]);

    for check_id in ["c-root", "c-child"] {
        update_stage(&daemon, &owner(), check_id, None, Some("done elsewhere")).await;
    }
    assert!(
        blockers().is_empty(),
        "the read gate agrees the checks are met"
    );
    assert!(!gate().await.expect("host").expect("all met"));
    shutdown(daemon);
}

#[tokio::test]
async fn ask_parent_through_the_gateway_authz_reaches_the_decide() {
    let (_dir, daemon) = seeded("ask-e2e");
    let lead = agent_actor(&daemon, "tok-mv", ids::AGENT_MAP_VIEW, "lead").await;
    let receipt = daemon
        .submit(
            &lead,
            v1::AskParentRequest {
                meta: as_actor(&lead),
                question: "Do we keep the old API?".into(),
                ..Default::default()
            },
        )
        .await
        .expect("submit");
    assert_accepted(&receipt);
    shutdown(daemon);
}

async fn set_permissions(
    daemon: &AkortDaemon,
    scope: v1::PermissionScope,
    mode: v1::RuntimeMode,
    target: v1::Target,
) -> v1::Receipt {
    daemon
        .submit(
            &owner(),
            v1::SetPermissionsRequest {
                meta: meta(target, 0),
                scope: Some(scope as i32),
                mode: Some(mode as i32),
            },
        )
        .await
        .expect("submit")
}

fn mode(daemon: &AkortDaemon, agent: &str) -> Option<v1::RuntimeMode> {
    daemon.read(|s| control::effective_runtime_mode(s, agent))
}

#[tokio::test]
async fn set_permissions_subtree_applies_to_descendants_only() {
    use v1::PermissionScope::{Agent, Mission, Subtree};
    use v1::RuntimeMode::{ApprovalRequired, FullAccess};
    let (_dir, daemon) = seeded("permissions");
    let (client, map_view, route_replay, quality) = (
        ids::AGENT_CLIENT,
        ids::AGENT_MAP_VIEW,
        ids::AGENT_ROUTE_REPLAY,
        ids::AGENT_QUALITY,
    );
    for agent in [client, map_view, route_replay, quality] {
        assert_eq!(mode(&daemon, agent), None, "{agent} is unset by default");
    }

    assert_accepted(&set_permissions(&daemon, Subtree, FullAccess, entity(client)).await);
    for agent in [client, map_view, route_replay] {
        assert_eq!(
            mode(&daemon, agent),
            Some(FullAccess),
            "{agent} inherits the subtree"
        );
    }
    assert_eq!(
        mode(&daemon, quality),
        None,
        "siblings are outside the subtree"
    );

    assert_accepted(&set_permissions(&daemon, Agent, ApprovalRequired, entity(map_view)).await);
    assert_eq!(
        mode(&daemon, map_view),
        Some(ApprovalRequired),
        "own AGENT override wins"
    );
    assert_eq!(
        mode(&daemon, route_replay),
        Some(FullAccess),
        "an AGENT override does not propagate to descendants"
    );

    assert_accepted(
        &set_permissions(&daemon, Mission, FullAccess, mission(ids::MISSION_LIVE)).await,
    );
    assert_eq!(mode(&daemon, quality), Some(FullAccess), "mission default");
    assert_eq!(
        mode(&daemon, map_view),
        Some(ApprovalRequired),
        "agent override beats mission"
    );
    assert_rejected(
        &set_permissions(&daemon, Agent, FullAccess, entity("agent-missing")).await,
        v1::IssueCode::NotFound,
    );

    let lead = agent_actor(&daemon, "tok-lead-perm", client, "lead").await;
    let denied = daemon
        .submit(
            &lead,
            v1::SetPermissionsRequest {
                meta: as_actor(&lead),
                scope: Some(Agent as i32),
                mode: Some(FullAccess as i32),
            },
        )
        .await
        .expect_err("agents cannot raise their own mode");
    assert_eq!(denied.code(), tonic::Code::PermissionDenied);
    shutdown(daemon);
}

/// True when the external-tool call by `agent` stops at the runtime approval gate.
async fn gated_by_runtime_mode(daemon: &Arc<AkortDaemon>, token: &str, agent: &str) -> bool {
    let pool = akort_daemon_mcp::mcp::ExternalMcpPool::new();
    let spec = ExternalMcpServerSpec::new(
        "srv",
        ExternalMcpTransport::StreamableHttp {
            url: "http://127.0.0.1:1/srv".into(),
            headers: Default::default(),
        },
        "cred",
        "ws",
    )
    .with_allowed_roles(["lead"]);
    let actor = agent_actor(daemon, token, agent, "lead").await;
    let error = pool
        .call_tool_with_spec(daemon, &actor, &spec, "ext__srv__echo", json!({}))
        .await
        .expect_err("no live server behind the spec");
    matches!(error, akort_daemon_authz::mcp_error::McpError::GateBlocked(ref m) if m.contains("APPROVAL_KIND_TOOL"))
}

#[tokio::test]
async fn unset_runtime_mode_keeps_external_tools_open() {
    let (_dir, daemon) = seeded("gate-unset");
    assert!(!gated_by_runtime_mode(&daemon, "tok-unset", ids::AGENT_QUALITY).await);
    shutdown(daemon);
}

#[tokio::test]
async fn explicit_approval_required_blocks_external_tools_at_mission_and_subtree_scope() {
    use v1::PermissionScope::{Mission, Subtree};
    use v1::RuntimeMode::ApprovalRequired;
    let (_dir, daemon) = seeded("gate-explicit");
    assert_accepted(
        &set_permissions(
            &daemon,
            Subtree,
            ApprovalRequired,
            entity(ids::AGENT_CLIENT),
        )
        .await,
    );
    assert!(gated_by_runtime_mode(&daemon, "tok-sub", ids::AGENT_MAP_VIEW).await);
    assert!(!gated_by_runtime_mode(&daemon, "tok-out", ids::AGENT_QUALITY).await);
    assert_accepted(
        &set_permissions(
            &daemon,
            Mission,
            ApprovalRequired,
            mission(ids::MISSION_LIVE),
        )
        .await,
    );
    assert!(gated_by_runtime_mode(&daemon, "tok-mission", ids::AGENT_QUALITY).await);
    shutdown(daemon);
}

#[tokio::test]
async fn explicit_agent_full_access_overrides_a_mission_approval_requirement() {
    use v1::PermissionScope::{Agent, Mission};
    use v1::RuntimeMode::{ApprovalRequired, FullAccess};
    let (_dir, daemon) = seeded("gate-override");
    assert_accepted(
        &set_permissions(
            &daemon,
            Mission,
            ApprovalRequired,
            mission(ids::MISSION_LIVE),
        )
        .await,
    );
    assert_accepted(&set_permissions(&daemon, Agent, FullAccess, entity(ids::AGENT_QUALITY)).await);
    assert!(!gated_by_runtime_mode(&daemon, "tok-free", ids::AGENT_QUALITY).await);
    assert!(gated_by_runtime_mode(&daemon, "tok-held", ids::AGENT_MAP_VIEW).await);
    shutdown(daemon);
}

#[tokio::test]
async fn mcp_watcher_notify_passes_the_actor_and_a_stale_generation_is_stale_turn() {
    let (_dir, daemon) = seeded("mcp-notify");
    let enable = daemon
        .submit(
            &owner(),
            v1::SetWatcherRequest {
                meta: meta(
                    v1::Target {
                        mission_id: Some(ids::MISSION_LIVE.into()),
                        ..entity(ids::WATCHER_PRS)
                    },
                    0,
                ),
                rule_ref: None,
                action: Some(v1::WatcherAction::Enable as i32),
            },
        )
        .await
        .expect("enable");
    assert_accepted(&enable);
    run_due(&daemon, akort_daemon_runtime::fixture::at(11, 0))
        .await
        .expect("run due");
    let trigger: String = rusqlite::Connection::open_with_flags(
        daemon.database_path(),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .expect("ledger")
    .query_row("SELECT trigger_key FROM watcher_runs LIMIT 1", [], |row| {
        row.get(0)
    })
    .expect("trigger");
    let watcher = agent_actor(&daemon, "tok-watch", ids::AGENT_PR_WATCH, "watcher").await;
    let notify = |generation: u64| {
        dispatch_builtin_tool(
            &daemon,
            &watcher,
            "akort.watcher_notify",
            json!({
                "watcher_id": ids::WATCHER_PRS,
                "watcher_generation": generation,
                "trigger_key": trigger,
            }),
        )
    };

    let stale = notify(99).await.expect("rejection is a tool result");
    assert!(stale.is_error);
    assert_eq!(
        stale.payload["issue"]["code"], "ISSUE_CODE_STALE_TURN",
        "{}",
        stale.payload
    );
    let fresh = notify(1).await.expect("notify");
    assert!(!fresh.is_error, "{}", fresh.payload);
    assert_eq!(fresh.payload["phase"], "completed");
    shutdown(daemon);
}

mod stop_and_steer {
    //! D2a: Stop's cancel row, SafeRestart and SendNow through the real outbox, hibernator and `PoolRunner`.

    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use akort_daemon_containment::daemon::instance::DaemonInstance;
    use akort_daemon_containment::process::{Liveness, ProcessHost, ProcfsHost};
    use akort_daemon_harness::hibernation::{Hibernator, WakeOutcome};
    use akort_daemon_harness::memory::FakeSampler;
    use akort_daemon_harness::runner::PoolRunner;
    use akort_daemon_harness::settle::{SettlementBridge, TurnLedger};
    use akort_daemon_kernel::Io;
    use akort_daemon_kernel::outbox::{OUTBOX_KIND_CANCEL_TURN, OUTBOX_KIND_SEND};
    use akort_daemon_kernel::session::{
        HandleState, PoolError, Prepared, RuntimeClass, SessionBinding, SessionKey, SessionLaunch,
    };
    use akort_daemon_kernel::state::{
        AccountEndpoint, AccountMeta, ActiveAttempt, AgentMeta, AttemptKey, AttemptKind,
        AttemptPhase, DaemonState,
    };
    use akort_daemon_mission::harness::session_store as store;
    use akort_daemon_mission::mission::{
        AgentDispatch, AgentOutboxPayload, AgentRunner, DispatchAck, DispatchError,
        cancel_intent_key, send_intent_key,
    };
    use akort_daemon_routing::routing::accounts::{SourceBinding, register_source};
    use akort_daemon_runtime::bound;
    use akort_daemon_runtime::daemon::{AkortDaemon, DaemonConfig};
    use akort_daemon_runtime::fixture::ids;
    use akort_daemon_workspace::harness::workspace::{LaunchSpecSource, WorkspaceError};
    use akort_proto::v1;
    use akort_providers::pool::{
        CancelOutcome, FakeAdapter, FakeCall, LaunchSpec, ReattachRefused, Reattached,
        RuntimeAdapter, TerminateOutcome, TurnAccepted, TurnAttempt, TurnObserver as _,
        TurnOutcome, TurnReconcile, TurnRequest,
    };
    use akort_providers::registry::RuntimeTable;
    use parking_lot::Mutex;

    use crate::common::{self, TestDir, assert_accepted, entity, meta, owner};

    const AGENT: &str = "agent-mc";
    const THREAD: &str = "thread-mc";
    const MISSION: &str = "mission-mc";

    /// A `FakeAdapter` that can run a Stop mid-delivery and answer reconcile like ACP's empty book.
    struct Hooked {
        fake: Arc<FakeAdapter>,
        stop_on_deliver: Mutex<Option<Arc<AkortDaemon>>>,
        reconcile_unknown: AtomicBool,
        /// The provider accepts the next delivery but its answer never reaches the runner.
        lose_delivery_ack: AtomicBool,
    }

    impl RuntimeAdapter for Hooked {
        fn adapter_key(&self) -> &'static str {
            self.fake.adapter_key()
        }
        fn runtime_class(&self) -> RuntimeClass {
            self.fake.runtime_class()
        }
        fn prepare<'a>(
            &'a self,
            key: &'a SessionKey,
            spec: &'a LaunchSpec,
        ) -> Io<'a, Result<Prepared, PoolError>> {
            self.fake.prepare(key, spec)
        }
        fn spawn<'a>(
            &'a self,
            key: &'a SessionKey,
            spec: &'a LaunchSpec,
            binding: &'a SessionBinding,
        ) -> Io<'a, Result<SessionLaunch, PoolError>> {
            self.fake.spawn(key, spec, binding)
        }
        fn resume<'a>(
            &'a self,
            key: &'a SessionKey,
            spec: &'a LaunchSpec,
            external_session_id: &'a str,
            binding: &'a SessionBinding,
        ) -> Io<'a, Result<SessionLaunch, PoolError>> {
            self.fake.resume(key, spec, external_session_id, binding)
        }
        fn reattach<'a>(
            &'a self,
            key: &'a SessionKey,
            binding: &'a SessionBinding,
        ) -> Io<'a, Result<Reattached, ReattachRefused>> {
            self.fake.reattach(key, binding)
        }
        fn terminate<'a>(
            &'a self,
            launch: &'a SessionLaunch,
        ) -> Io<'a, Result<TerminateOutcome, PoolError>> {
            self.fake.terminate(launch)
        }
        fn deliver_turn<'a>(
            &'a self,
            launch: &'a SessionLaunch,
            turn: &'a TurnRequest,
        ) -> Io<'a, Result<TurnAccepted, PoolError>> {
            Box::pin(async move {
                let stop = self.stop_on_deliver.lock().take();
                if let Some(daemon) = stop {
                    stop_agent(&daemon).await;
                }
                let accepted = self.fake.deliver_turn(launch, turn).await?;
                if self.lose_delivery_ack.swap(false, Ordering::SeqCst) {
                    return Err(PoolError::Launch("lost delivery acknowledgment".into()));
                }
                Ok(accepted)
            })
        }
        fn reconcile_turn<'a>(
            &'a self,
            launch: &'a SessionLaunch,
            intent_key: &'a str,
        ) -> Io<'a, TurnReconcile> {
            match self.reconcile_unknown.load(Ordering::SeqCst) {
                true => {
                    Box::pin(async { TurnReconcile::Unknown("empty book after reattach".into()) })
                }
                false => self.fake.reconcile_turn(launch, intent_key),
            }
        }
        fn cancel_turn<'a>(
            &'a self,
            launch: &'a SessionLaunch,
            attempt: &'a TurnAttempt,
        ) -> Io<'a, Result<(), PoolError>> {
            self.fake.cancel_turn(launch, attempt)
        }
        fn steer_turn<'a>(
            &'a self,
            launch: &'a SessionLaunch,
            attempt: &'a TurnAttempt,
            text: &'a str,
        ) -> Io<'a, Result<(), PoolError>> {
            self.fake.steer_turn(launch, attempt, text)
        }
        fn turn_identity<'a>(
            &'a self,
            launch: &'a SessionLaunch,
            attempt: &'a TurnAttempt,
        ) -> Io<'a, Option<String>> {
            self.fake.turn_identity(launch, attempt)
        }
        fn cancel_provider_turn<'a>(
            &'a self,
            launch: &'a SessionLaunch,
            attempt: &'a TurnAttempt,
            provider_turn_id: &'a str,
        ) -> Io<'a, CancelOutcome> {
            self.fake
                .cancel_provider_turn(launch, attempt, provider_turn_id)
        }
        fn resume_tracking<'a>(
            &'a self,
            launch: &'a SessionLaunch,
            attempt: &'a TurnAttempt,
            provider_turn_id: Option<&'a str>,
        ) -> Io<'a, Result<(), PoolError>> {
            self.fake.resume_tracking(launch, attempt, provider_turn_id)
        }
    }

    struct Specs;

    impl LaunchSpecSource for Specs {
        fn launch_spec(
            &self,
            _state: &DaemonState,
            _key: &SessionKey,
        ) -> Result<LaunchSpec, WorkspaceError> {
            Ok(LaunchSpec {
                cwd: std::env::temp_dir(),
                ..LaunchSpec::default()
            })
        }
    }

    struct Rig {
        dir: TestDir,
        daemon: Arc<AkortDaemon>,
        adapter: Arc<Hooked>,
        ledger: Arc<TurnLedger>,
        hibernator: Arc<Hibernator>,
        runner: PoolRunner,
        harness: &'static str,
        host: Arc<dyn ProcessHost>,
    }

    fn key(harness: &str) -> SessionKey {
        SessionKey {
            agent_id: AGENT.into(),
            harness_key: harness.into(),
            provider_key: harness.into(),
            account_key: "acct".into(),
        }
    }

    /// A host on which every recorded process is alive, as the fake adapter's live sessions are.
    struct AliveHost;

    impl ProcessHost for AliveHost {
        fn inspect(&self, _pid: u32, _start_identity: &str) -> Liveness {
            Liveness::Alive
        }
    }

    fn runtime(
        daemon: &Arc<AkortDaemon>,
        adapter: Arc<Hooked>,
        host: Arc<dyn ProcessHost>,
    ) -> (Arc<TurnLedger>, Arc<Hibernator>, PoolRunner) {
        let registry = RuntimeTable::empty().with(adapter);
        let hibernator = Arc::new(
            Hibernator::new(
                daemon.clone(),
                Arc::new(FakeSampler::new(10.0)),
                common::clock(),
                host,
            )
            .with_registry(&registry)
            .with_launch_specs(Arc::new(Specs)),
        );
        let ledger = Arc::new(TurnLedger::new(daemon.clone()));
        let runner = PoolRunner::new(
            daemon.clone(),
            &registry,
            hibernator.clone(),
            ledger.clone(),
        );
        (ledger, hibernator, runner)
    }

    fn open(dir: &TestDir) -> Arc<AkortDaemon> {
        common::open_plain(dir, ids::ENV_LOCAL, common::clock())
    }

    /// The identity of a stand-in daemon process that has verifiably exited.
    fn exited_process() -> DaemonInstance {
        let mut child = std::process::Command::new("cat")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .expect("spawn stand-in daemon process");
        let instance = DaemonInstance::of(child.id()).expect("procfs identity of the child");
        drop(child.stdin.take());
        child.wait().expect("stand-in daemon exits");
        instance
    }

    /// Opens the store as a separate daemon process that has since died, as a real crash and restart would leave it.
    fn open_as_new_process(dir: &TestDir) -> Arc<AkortDaemon> {
        AkortDaemon::open(
            DaemonConfig::new(dir.path())
                .with_environment(ids::ENV_LOCAL, ids::ENV_LOCAL)
                .with_clock(common::clock())
                .with_process(exited_process()),
        )
        .expect("open daemon")
    }

    /// A Waiting agent in a live mission pinned on `harness`/acct (with its route event), warm at session gen 1.
    async fn rig(label: &str, harness: &'static str, class: RuntimeClass) -> Rig {
        rig_on(label, harness, class, Arc::new(ProcfsHost)).await
    }

    /// [`rig`] in a daemon process that later dies, so a reopen as a new process proves its in-process runtime gone.
    async fn rig_in_dead_process(label: &str, harness: &'static str, class: RuntimeClass) -> Rig {
        let dir = TestDir::new(label);
        let daemon = open_as_new_process(&dir);
        rig_with(dir, daemon, harness, class, Arc::new(ProcfsHost)).await
    }

    async fn rig_on(
        label: &str,
        harness: &'static str,
        class: RuntimeClass,
        host: Arc<dyn ProcessHost>,
    ) -> Rig {
        let dir = TestDir::new(label);
        let daemon = open(&dir);
        rig_with(dir, daemon, harness, class, host).await
    }

    async fn rig_with(
        dir: TestDir,
        daemon: Arc<AkortDaemon>,
        harness: &'static str,
        class: RuntimeClass,
        host: Arc<dyn ProcessHost>,
    ) -> Rig {
        bound::harness::write(&daemon, move |tx| {
            tx.put(v1::Mission {
                r#ref: Some(tx.make_ref("missions", MISSION, 1)),
                pause_phase: Some(v1::PausePhase::Live as i32),
                ..Default::default()
            });
            tx.put(v1::Agent {
                r#ref: Some(tx.make_ref("agents", AGENT, 1)),
                thread_id: THREAD.into(),
                role_key: "lead".into(),
                state: Some(v1::AgentState::Waiting as i32),
                ..Default::default()
            });
            tx.internal().agents.insert(
                AGENT.into(),
                AgentMeta {
                    mission_id: MISSION.into(),
                    turn_settled: true,
                    ..Default::default()
                },
            );
            tx.put(v1::Pool {
                r#ref: Some(tx.make_ref("pools", "pool", 1)),
                harness_key: harness.into(),
                ..Default::default()
            });
            tx.put(v1::Account {
                r#ref: Some(tx.make_ref("accounts", "acct", 1)),
                harness_key: harness.into(),
                status: Some(v1::AccountLifecycleStatus::AccountStatusActive as i32),
                health: Some(v1::AccountHealth::Healthy as i32),
                ..Default::default()
            });
            tx.internal().accounts.insert(
                "acct".into(),
                AccountMeta {
                    pool_key: "pool".into(),
                    aimd_window: 8,
                    aimd_capacity: 8,
                    // The dispatch gate fingerprints a local-v1 account's endpoint and refuses without one.
                    endpoint: (harness == "local-v1").then(|| AccountEndpoint {
                        url: "http://127.0.0.1:9".into(),
                        secret: None,
                    }),
                    ..Default::default()
                },
            );
            let (provider, binding) = match harness {
                "local-v1" => ("local_v1", SourceBinding::Endpoint("http://127.0.0.1:9")),
                provider => (provider, SourceBinding::OwnHome),
            };
            register_source(tx, provider, "acct", "acct", 0, binding).expect("source");
            let route = v1::RouteTarget {
                harness_key: harness.into(),
                model_key: "model".into(),
                pool_key: "pool".into(),
                execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
                ..Default::default()
            };
            tx.put(v1::Pin {
                r#ref: Some(tx.make_ref("pins", AGENT, 1)),
                agent_id: AGENT.into(),
                route: Some(route.clone()),
                account_key: "acct".into(),
                generation: 1,
                ..Default::default()
            });
            tx.put(v1::RouteEvent {
                r#ref: Some(tx.make_ref("route_events", "route-event-mc-1", 1)),
                agent_id: AGENT.into(),
                pin_generation: 1,
                kind: Some(v1::RouteEventKind::Pinned as i32),
                to_route: Some(route),
                to_account_key: "acct".into(),
                ..Default::default()
            });
            Ok(())
        })
        .await
        .expect("seed agent");
        let adapter = Arc::new(Hooked {
            fake: Arc::new(FakeAdapter::new(harness, class)),
            stop_on_deliver: Mutex::new(None),
            reconcile_unknown: AtomicBool::new(false),
            lose_delivery_ack: AtomicBool::new(false),
        });
        let (ledger, hibernator, runner) = runtime(&daemon, adapter.clone(), host.clone());
        let turn = bound::harness::write(&daemon, |tx| Ok(store::turn_fence(tx, AGENT)))
            .await
            .unwrap();
        let launched = hibernator
            .launch_fresh(&key(harness), turn)
            .await
            .expect("launch");
        assert!(
            matches!(launched, WakeOutcome::Resumed { session_gen: 1, .. }),
            "{launched:?}"
        );
        Rig {
            dir,
            daemon,
            adapter,
            ledger,
            hibernator,
            runner,
            harness,
            host,
        }
    }

    async fn stop_agent(daemon: &AkortDaemon) {
        let receipt = daemon
            .submit(
                &owner(),
                v1::StopAgentRequest {
                    meta: meta(entity(AGENT), 0),
                    turn_id: String::new(),
                },
            )
            .await
            .expect("stop");
        assert_accepted(&receipt);
    }

    impl Rig {
        /// Closes this daemon and reopens it on the same state; the provider (`adapter`) outlives the restart.
        fn reopen(self) -> Rig {
            self.reopen_with(open)
        }

        /// Reopens as a new daemon process after this one died.
        fn reopen_as_new_process(self) -> Rig {
            self.reopen_with(open_as_new_process)
        }

        fn reopen_with(self, open: fn(&TestDir) -> Arc<AkortDaemon>) -> Rig {
            let Rig {
                dir,
                daemon,
                adapter,
                ledger,
                hibernator,
                runner,
                harness,
                host,
            } = self;
            drop((ledger, hibernator, runner));
            common::shutdown(daemon);
            let daemon = open(&dir);
            let (ledger, hibernator, runner) = runtime(&daemon, adapter.clone(), host.clone());
            Rig {
                dir,
                daemon,
                adapter,
                ledger,
                hibernator,
                runner,
                harness,
                host,
            }
        }

        async fn send(&self, command_id: &str, text: &str) -> String {
            let intent_key = send_intent_key(AGENT, "", "", command_id);
            let (key, text, command_id) =
                (intent_key.clone(), text.to_owned(), command_id.to_owned());
            bound::harness::write(&self.daemon, move |tx| {
                let turn_generation = tx.internal_ref().agents[AGENT].turn_generation + 1;
                let mut payload = serde_json::to_value(AgentOutboxPayload::Send {
                    agent_id: AGENT.into(),
                    thread_id: THREAD.into(),
                    turn_id: format!("turn-mc-{turn_generation}"),
                    turn_generation,
                    payload_text: text,
                    attachments: Vec::new(),
                    command_id,
                    actor: String::new(),
                    device_id: String::new(),
                    target_bytes: Vec::new(),
                    result_ref_bytes: Vec::new(),
                    revision: 0,
                })
                .unwrap();
                payload["origin"] = serde_json::to_value(store::turn_fence(tx, AGENT)).unwrap();
                tx.enqueue(
                    key,
                    OUTBOX_KIND_SEND,
                    ("agents", AGENT),
                    serde_json::to_vec(&payload).unwrap(),
                );
                Ok(())
            })
            .await
            .unwrap();
            intent_key
        }

        async fn drain(&self) -> akort_daemon_mission::mission::AgentOutboxReport {
            self.daemon
                .drain_agent_outbox_gated(&self.runner, self.hibernator.clone())
                .await
                .expect("drain")
        }

        fn active(&self) -> Option<ActiveAttempt> {
            self.daemon
                .read(|state| state.internal.agents[AGENT].active_attempt.clone())
        }

        fn generation(&self) -> (u64, bool) {
            self.daemon.read(|state| {
                let meta = &state.internal.agents[AGENT];
                (meta.turn_generation, meta.turn_settled)
            })
        }

        async fn row_state(&self, intent_key: &str) -> Option<String> {
            let intent_key = intent_key.to_owned();
            bound::harness::write(&self.daemon, move |tx| {
                Ok(tx
                    .sql
                    .query_row(
                        "SELECT state FROM outbox WHERE intent_key = ?1",
                        [intent_key],
                        |row| row.get(0),
                    )
                    .ok())
            })
            .await
            .unwrap()
        }

        async fn cancel_rows(&self) -> usize {
            bound::harness::write(&self.daemon, |tx| {
                Ok(tx
                    .sql
                    .query_row(
                        "SELECT COUNT(*) FROM outbox WHERE kind = ?1",
                        [OUTBOX_KIND_CANCEL_TURN],
                        |row| row.get::<_, i64>(0),
                    )
                    .unwrap() as usize)
            })
            .await
            .unwrap()
        }

        async fn session_state(&self) -> HandleState {
            let key = key(self.harness);
            bound::harness::write(&self.daemon, move |tx| store::load(tx.sql, &key))
                .await
                .unwrap()
                .expect("session")
                .state
        }

        /// Writes `phase` as the agent's open attempt on the warm session, as a delivery would have.
        async fn open_attempt(&self, intent_key: &str, phase: AttemptPhase) -> ActiveAttempt {
            let key = key(self.harness);
            let attempt_key = intent_key.to_owned();
            bound::harness::write(&self.daemon, move |tx| {
                let handle = store::load(tx.sql, &key)?.expect("session");
                let attempt = ActiveAttempt {
                    intent_key: attempt_key,
                    turn_id: "turn-mc-1".into(),
                    turn_generation: 1,
                    kind: AttemptKind::Send,
                    key: AttemptKey {
                        harness_key: key.harness_key.clone(),
                        provider_key: key.provider_key.clone(),
                        account_key: key.account_key.clone(),
                    },
                    session_gen: handle.session_gen,
                    session_bind_token: handle.session_bind_token.clone().unwrap_or_default(),
                    pin_generation: 1,
                    phase,
                };
                let meta = tx.internal().agents.get_mut(AGENT).unwrap();
                meta.active_attempt = Some(attempt.clone());
                meta.turn_id = "turn-mc-1".into();
                meta.turn_generation = 1;
                meta.turn_settled = false;
                let mut agent = tx.get::<v1::Agent>(AGENT).cloned().unwrap();
                agent.state = Some(v1::AgentState::Running as i32);
                tx.put(agent);
                Ok(attempt)
            })
            .await
            .unwrap()
        }

        /// Hands `intent_key` straight to the provider, as a delivery that crashed before its accept commit would.
        async fn provider_accepts(&self, intent_key: &str) {
            let key = key(self.harness);
            let launch = bound::harness::write(&self.daemon, move |tx| {
                let handle = store::load(tx.sql, &key)?.expect("session");
                Ok(store::launch_of(
                    &handle,
                    store::session_process(tx, &key).as_ref(),
                ))
            })
            .await
            .unwrap();
            let turn = TurnRequest {
                attempt: TurnAttempt {
                    intent_key: intent_key.into(),
                    turn_id: "turn-mc-1".into(),
                    turn_generation: 1,
                },
                thread_id: THREAD.into(),
                text: "work".into(),
                replay: None,
            };
            self.adapter
                .fake
                .deliver_turn(&launch, &turn)
                .await
                .expect("provider accepts");
        }

        fn calls(&self) -> Vec<FakeCall> {
            self.adapter.fake.calls()
        }

        fn provider_cancels(&self) -> Vec<String> {
            self.calls()
                .into_iter()
                .filter_map(|call| match call {
                    FakeCall::CancelProviderTurn {
                        provider_turn_id, ..
                    } => Some(provider_turn_id),
                    _ => None,
                })
                .collect()
        }

        fn legacy_cancels(&self) -> usize {
            self.calls()
                .iter()
                .filter(|call| matches!(call, FakeCall::CancelTurn(_)))
                .count()
        }

        fn delivered(&self) -> Vec<TurnRequest> {
            self.adapter.fake.delivered_turns()
        }

        async fn settle(&self, attempt: &ActiveAttempt) {
            let turn = TurnAttempt {
                intent_key: attempt.intent_key.clone(),
                turn_id: attempt.turn_id.clone(),
                turn_generation: attempt.turn_generation,
            };
            let ticket = self.ledger.ticket(&turn.intent_key).expect("ledger entry");
            SettlementBridge::new(self.ledger.clone())
                .on_turn_settled(AGENT, &turn, TurnOutcome::Completed)
                .await;
            ticket.wait().await;
        }

        fn queue(&self) -> Vec<v1::QueueItem> {
            self.daemon
                .read(|state| state.tables.queue_items.values().cloned().collect())
        }

        async fn steer_message(&self, method: v1::SteerMethod, text: &str) -> v1::Ref {
            let target = v1::Target {
                mission_id: Some(MISSION.into()),
                thread_id: Some(THREAD.into()),
                entity_id: Some(AGENT.into()),
                ..common::local()
            };
            let staged = self
                .daemon
                .submit(
                    &owner(),
                    v1::StageBatchRequest {
                        meta: meta(target.clone(), 0),
                        batch_id: common::rid(),
                        purpose: Some(v1::StagePurpose::MessageBody as i32),
                        ordinal: 0,
                        digest: akort_daemon_kernel::staging::digest(text.as_bytes()),
                        chunk: text.as_bytes().to_vec(),
                        final_chunk: true,
                    },
                )
                .await
                .expect("stage")
                .result
                .expect("staged ref");
            let turn_id = self
                .daemon
                .read(|state| state.internal.agents[AGENT].turn_id.clone());
            let receipt = self
                .daemon
                .submit(
                    &owner(),
                    v1::SteerRequest {
                        meta: meta(target, 0),
                        turn_id,
                        method: Some(method as i32),
                        message_ref: Some(staged.clone()),
                        promote_item_id: None,
                    },
                )
                .await
                .expect("steer");
            assert_accepted(&receipt);
            staged
        }
    }

    #[tokio::test]
    async fn stop_between_revalidate_and_accept_cancels_after_accept() {
        let rig = rig("mc-stop-race", "claude", RuntimeClass::PerSessionSubprocess).await;
        rig.adapter.fake.script_turn_identity(Some("pt-1".into()));
        rig.adapter
            .fake
            .script_cancel_provider_turn(CancelOutcome::Cancelled);
        *rig.adapter.stop_on_deliver.lock() = Some(rig.daemon.clone());
        let send = rig.send("cmd-1", "work").await;

        rig.drain().await;

        assert_eq!(rig.delivered().len(), 1, "the turn reached the provider");
        assert_eq!(
            rig.provider_cancels(),
            vec!["pt-1".to_owned()],
            "the delivering runner cancels its own turn once its accept sees the Stop"
        );
        assert_eq!(rig.active(), None, "the proven cancel clears the attempt");
        rig.drain().await;
        assert_eq!(
            rig.row_state(&cancel_intent_key(&send)).await.as_deref(),
            Some("done")
        );
        assert_eq!(
            rig.provider_cancels().len(),
            1,
            "the Stop row finds it over"
        );
        assert_eq!(rig.legacy_cancels(), 0);
    }

    #[tokio::test]
    async fn stop_after_send_done_cancels_running_turn() {
        let rig = rig(
            "mc-stop-running",
            "claude",
            RuntimeClass::PerSessionSubprocess,
        )
        .await;
        rig.adapter.fake.script_turn_identity(Some("pt-1".into()));
        rig.adapter
            .fake
            .script_cancel_provider_turn(CancelOutcome::Cancelled);
        let send = rig.send("cmd-1", "work").await;
        rig.drain().await;
        assert!(matches!(
            rig.active().map(|active| active.phase),
            Some(AttemptPhase::Accepted {
                provider_turn_id: Some(_)
            })
        ));

        stop_agent(&rig.daemon).await;
        assert_eq!(rig.cancel_rows().await, 1);
        rig.drain().await;

        assert_eq!(rig.provider_cancels(), vec!["pt-1".to_owned()]);
        assert_eq!(rig.legacy_cancels(), 0, "Stop never uses the legacy cancel");
        assert_eq!(rig.active(), None);
        assert_eq!(
            rig.row_state(&cancel_intent_key(&send)).await.as_deref(),
            Some("done")
        );
        assert_eq!(rig.session_state().await, HandleState::Warm);
    }

    #[tokio::test]
    async fn stop_cancel_survives_reopen_reserved_and_accepted() {
        for (label, reserved) in [("mc-reopen-reserved", true), ("mc-reopen-accepted", false)] {
            let rig = rig(label, "claude", RuntimeClass::PerSessionSubprocess).await;
            rig.adapter.fake.script_turn_identity(Some("pt-r".into()));
            rig.adapter
                .fake
                .script_cancel_provider_turn(CancelOutcome::AlreadyTerminal);
            let phase = match reserved {
                true => AttemptPhase::Reserved,
                false => AttemptPhase::Accepted {
                    provider_turn_id: Some("pt-r".into()),
                },
            };
            rig.provider_accepts("send-r").await;
            rig.open_attempt("send-r", phase).await;
            stop_agent(&rig.daemon).await;

            let rig = rig.reopen();
            rig.drain().await;

            assert_eq!(rig.provider_cancels(), vec!["pt-r".to_owned()], "{label}");
            assert_eq!(rig.active(), None, "{label}");
            assert_eq!(
                rig.row_state(&cancel_intent_key("send-r")).await.as_deref(),
                Some("done"),
                "{label}"
            );
        }
    }

    #[tokio::test]
    async fn codex_cancel_after_reopen_uses_persisted_turn_id() {
        let rig = rig("mc-codex-reopen", "codex", RuntimeClass::Multiplexed).await;
        rig.adapter
            .fake
            .script_cancel_provider_turn(CancelOutcome::Cancelled);
        rig.open_attempt(
            "send-codex",
            AttemptPhase::Accepted {
                provider_turn_id: Some("codex-turn-9".into()),
            },
        )
        .await;
        stop_agent(&rig.daemon).await;

        let rig = rig.reopen();
        rig.drain().await;

        assert_eq!(rig.provider_cancels(), vec!["codex-turn-9".to_owned()]);
        assert_eq!(
            rig.legacy_cancels(),
            0,
            "codex's legacy cancel acks unknown turns"
        );
        assert_eq!(rig.active(), None);
    }

    #[tokio::test]
    async fn cancel_unknown_goes_recovery_hold() {
        let rig = rig(
            "mc-cancel-unknown",
            "claude",
            RuntimeClass::PerSessionSubprocess,
        )
        .await;
        let attempt = rig
            .open_attempt(
                "send-u",
                AttemptPhase::Accepted {
                    provider_turn_id: Some("pt-u".into()),
                },
            )
            .await;
        stop_agent(&rig.daemon).await;

        rig.drain().await;

        assert_eq!(rig.provider_cancels(), vec!["pt-u".to_owned()]);
        assert_eq!(rig.session_state().await, HandleState::RecoveryHold);
        assert_eq!(
            rig.active(),
            Some(attempt),
            "the unproven attempt is kept as evidence"
        );
        assert_ne!(
            rig.row_state(&cancel_intent_key("send-u")).await.as_deref(),
            Some("done"),
            "a held cancel stays open"
        );
    }

    #[tokio::test]
    async fn stop_without_turn_identity_cancels_by_runtime_class() {
        let own = rig(
            "mc-noid-subprocess",
            "claude",
            RuntimeClass::PerSessionSubprocess,
        )
        .await;
        own.open_attempt(
            "send-n",
            AttemptPhase::Accepted {
                provider_turn_id: None,
            },
        )
        .await;
        stop_agent(&own.daemon).await;
        own.drain().await;
        assert_eq!(
            own.legacy_cancels(),
            1,
            "a per-session process's own cancel"
        );
        assert!(
            own.active().is_some(),
            "a written interrupt keeps the attempt until its terminal or a proven exit"
        );
        assert_eq!(own.session_state().await, HandleState::Warm);

        let shared = rig("mc-noid-multiplexed", "codex", RuntimeClass::Multiplexed).await;
        let attempt = shared
            .open_attempt(
                "send-n",
                AttemptPhase::Accepted {
                    provider_turn_id: None,
                },
            )
            .await;
        stop_agent(&shared.daemon).await;
        shared.drain().await;
        assert_eq!(
            shared.legacy_cancels(),
            0,
            "a shared host's legacy cancel proves nothing"
        );
        assert_eq!(shared.session_state().await, HandleState::RecoveryHold);
        assert_eq!(shared.active(), Some(attempt));
    }

    #[tokio::test]
    async fn acp_reserved_cancel_across_reopen_holds() {
        let rig = rig("mc-acp-reopen", "antigravity", RuntimeClass::Multiplexed).await;
        rig.adapter.reconcile_unknown.store(true, Ordering::SeqCst);
        let attempt = rig.open_attempt("send-acp", AttemptPhase::Reserved).await;
        stop_agent(&rig.daemon).await;

        let rig = rig.reopen();
        rig.drain().await;

        assert_eq!(rig.session_state().await, HandleState::RecoveryHold);
        assert_eq!(
            rig.active(),
            Some(attempt),
            "an empty book never proves non-execution"
        );
        assert!(rig.provider_cancels().is_empty());
        rig.drain().await;
        assert_eq!(
            rig.session_state().await,
            HandleState::RecoveryHold,
            "the hold is durable"
        );
    }

    #[tokio::test]
    async fn safe_restart_settles_old_before_new_generation() {
        let rig = rig(
            "mc-safe-restart",
            "claude",
            RuntimeClass::PerSessionSubprocess,
        )
        .await;
        rig.adapter.fake.script_turn_identity(Some("pt-1".into()));
        rig.adapter
            .fake
            .script_cancel_provider_turn(CancelOutcome::Cancelled);
        rig.send("cmd-1", "work").await;
        rig.drain().await;
        let old = rig.active().expect("running attempt");
        let (before, settled) = rig.generation();
        assert!(!settled);

        rig.steer_message(v1::SteerMethod::SafeRestart, "start over")
            .await;
        rig.drain().await;

        assert_eq!(rig.provider_cancels(), vec!["pt-1".to_owned()]);
        assert_eq!(
            rig.generation(),
            (before, false),
            "no new generation before the old settles"
        );
        assert_eq!(rig.delivered().len(), 1);

        rig.settle(&old).await;
        assert_eq!(rig.generation(), (before, true));
        rig.drain().await;

        let delivered = rig.delivered();
        assert_eq!(
            delivered.len(),
            2,
            "the steer turn starts once the old one settled"
        );
        assert_eq!(delivered[1].attempt.turn_generation, before + 1);
        assert!(delivered[1].text.contains("start over"));
        assert_eq!(rig.generation(), (before + 1, false));
        assert_eq!(
            rig.active().map(|active| active.kind),
            Some(AttemptKind::SafeRestart)
        );
    }

    #[tokio::test]
    async fn send_now_unsupported_restores_draft() {
        let rig = rig(
            "mc-send-now-unsupported",
            "claude",
            RuntimeClass::PerSessionSubprocess,
        )
        .await;
        rig.send("cmd-1", "work").await;
        rig.drain().await;

        let draft = rig
            .steer_message(v1::SteerMethod::SendNow, "look here")
            .await;
        let report = rig.drain().await;

        assert_eq!(report.failed, 1, "{report:?}");
        let queue = rig.queue();
        assert_eq!(queue.len(), 1, "the draft comes back: {queue:?}");
        assert_eq!(queue[0].message_ref.as_ref(), Some(&draft));
        assert!(queue[0].held, "restored, never sent unasked");
        assert_eq!(queue[0].thread_id, THREAD);
        assert_eq!(rig.delivered().len(), 1);
    }

    #[tokio::test]
    async fn send_now_native_codex() {
        let rig = rig("mc-send-now-codex", "codex", RuntimeClass::Multiplexed).await;
        rig.adapter
            .fake
            .script_turn_identity(Some("codex-turn-1".into()));
        rig.adapter.fake.script_steer(Ok(()));
        rig.send("cmd-1", "work").await;
        rig.drain().await;
        let running = rig.active().expect("running attempt");

        rig.steer_message(v1::SteerMethod::SendNow, "also check tests")
            .await;
        let report = rig.drain().await;

        assert_eq!((report.settled, report.failed), (1, 0), "{report:?}");
        let steered: Vec<_> = rig
            .calls()
            .into_iter()
            .filter_map(|call| match call {
                FakeCall::SteerTurn { attempt, text } => Some((attempt, text)),
                _ => None,
            })
            .collect();
        assert_eq!(steered.len(), 1);
        assert_eq!(steered[0].0.intent_key, running.intent_key);
        assert!(steered[0].1.contains("also check tests"));
        assert!(rig.queue().is_empty(), "nothing to restore");
        assert_eq!(rig.active(), Some(running), "the same turn keeps running");
    }

    #[tokio::test]
    async fn restart_after_stop_repins_and_seeds() {
        let rig = rig(
            "mc-restart-after-stop",
            "claude",
            RuntimeClass::PerSessionSubprocess,
        )
        .await;
        stop_agent(&rig.daemon).await;
        assert!(
            rig.daemon
                .read(|state| state.get::<v1::Pin>(AGENT).is_none())
        );

        let receipt = rig
            .daemon
            .submit(
                &owner(),
                v1::RestartAgentRequest {
                    meta: meta(entity(AGENT), 0),
                    context_policy: Some(v1::ContextPolicy::Fresh as i32),
                },
            )
            .await
            .expect("restart");
        assert_accepted(&receipt);
        let pin = rig
            .daemon
            .read(|state| state.get::<v1::Pin>(AGENT).cloned())
            .expect("re-pinned");
        assert_eq!(
            pin.route.as_ref().map(|route| route.harness_key.as_str()),
            Some("claude")
        );

        let report = rig.drain().await;

        assert_eq!(report.settled, 1, "{report:?}");
        assert_eq!(
            rig.delivered().len(),
            1,
            "the restart seeded the relaunched session"
        );
        assert_eq!(
            rig.active().map(|active| active.kind),
            Some(AttemptKind::Seed)
        );
    }

    #[tokio::test]
    async fn boot_reconcile_then_stop_cancel_reaches_the_persisted_codex_turn() {
        let rig = rig("mc-boot-cancel", "codex", RuntimeClass::Multiplexed).await;
        rig.adapter
            .fake
            .script_cancel_provider_turn(CancelOutcome::Cancelled);
        rig.open_attempt(
            "send-boot",
            AttemptPhase::Accepted {
                provider_turn_id: Some("codex-turn-boot".into()),
            },
        )
        .await;
        stop_agent(&rig.daemon).await;

        let rig = rig.reopen();
        rig.hibernator.reconcile_on_boot().await.expect("boot");
        rig.drain().await;

        assert_eq!(rig.provider_cancels(), ["codex-turn-boot"]);
        assert_eq!(rig.active(), None);
    }

    #[tokio::test]
    async fn boot_reconcile_keeps_the_hold_when_the_exact_cancel_is_unproven() {
        let rig = rig("mc-boot-unknown", "codex", RuntimeClass::Multiplexed).await;
        let attempt = rig
            .open_attempt(
                "send-boot",
                AttemptPhase::Accepted {
                    provider_turn_id: Some("codex-turn-boot".into()),
                },
            )
            .await;
        stop_agent(&rig.daemon).await;

        let rig = rig.reopen();
        rig.hibernator.reconcile_on_boot().await.expect("boot");
        rig.drain().await;

        assert_eq!(rig.provider_cancels(), ["codex-turn-boot"]);
        assert_eq!(rig.session_state().await, HandleState::RecoveryHold);
        assert_eq!(rig.active(), Some(attempt));
    }

    /// Round-1 P1-3: the reattach a rebooted daemon's Stop cancel relies on restores the attempt's terminal tracking,
    /// so an unproven cancel still leaves a turn that settles through its own terminal.
    #[tokio::test]
    async fn a_reattach_after_reboot_restores_terminal_tracking_for_the_open_attempt() {
        let rig = rig("mc-boot-track", "codex", RuntimeClass::Multiplexed).await;
        let attempt = rig
            .open_attempt(
                "send-boot",
                AttemptPhase::Accepted {
                    provider_turn_id: Some("codex-turn-boot".into()),
                },
            )
            .await;
        stop_agent(&rig.daemon).await;

        let rig = rig.reopen();
        rig.adapter.fake.script_resume_tracking(Ok(()));
        rig.hibernator.reconcile_on_boot().await.expect("boot");
        rig.drain().await;

        assert_eq!(rig.provider_cancels(), ["codex-turn-boot"]);
        assert_eq!(
            rig.active(),
            Some(attempt.clone()),
            "the cancel is unproven"
        );
        assert!(rig.calls().iter().any(|call| matches!(
            call,
            FakeCall::ResumeTracking { attempt: tracked, .. } if tracked.intent_key == attempt.intent_key
        )));
        rig.settle(&attempt).await;
        assert_eq!(rig.active(), None, "its terminal settled it");
    }

    /// Round-1 P1-3: a Stop that finds its held binding exactly `Absent` resolves the open attempt as a proven exit.
    #[tokio::test]
    async fn a_stop_that_finds_its_binding_exactly_absent_resolves_the_open_attempt() {
        let rig = rig("mc-absent-stop", "codex", RuntimeClass::Multiplexed).await;
        rig.open_attempt(
            "send-absent",
            AttemptPhase::Accepted {
                provider_turn_id: Some("codex-turn-absent".into()),
            },
        )
        .await;
        stop_agent(&rig.daemon).await;

        let rig = rig.reopen();
        rig.adapter
            .fake
            .script_reattach(Err(ReattachRefused::Absent));
        rig.hibernator.reconcile_on_boot().await.expect("boot");
        rig.drain().await;

        assert_eq!(rig.active(), None, "resolved, never left open");
        let open_cancels = bound::harness::write(&rig.daemon, |tx| {
            Ok(tx
                .sql
                .query_row(
                    "SELECT COUNT(*) FROM outbox WHERE kind = ?1 AND state != 'done'",
                    [OUTBOX_KIND_CANCEL_TURN],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap())
        })
        .await
        .unwrap();
        assert_eq!(open_cancels, 0, "the cancel row closed on the proven exit");
        assert!(rig.provider_cancels().is_empty());
    }

    /// Reboots onto an empty replacement adapter of `class`, then boots, Stops and Owner-resumes the agent.
    async fn reboot_stop_and_owner_resume(rig: Rig, class: RuntimeClass, stop: bool) -> Rig {
        let harness = rig.harness;
        let mut rig = rig.reopen_as_new_process();
        let adapter = Arc::new(Hooked {
            fake: Arc::new(FakeAdapter::new(harness, class)),
            stop_on_deliver: Mutex::new(None),
            reconcile_unknown: AtomicBool::new(false),
            lose_delivery_ack: AtomicBool::new(false),
        });
        (rig.ledger, rig.hibernator, rig.runner) =
            runtime(&rig.daemon, adapter.clone(), rig.host.clone());
        rig.adapter = adapter;
        assert_eq!(rig.adapter.fake.live_sessions(&key(harness)), 0);
        rig.hibernator.reconcile_on_boot().await.expect("boot");
        if stop {
            stop_agent(&rig.daemon).await;
            rig.drain().await;
        }
        let resumed = rig
            .daemon
            .submit(
                &owner(),
                v1::ResumeAgentRequest {
                    meta: meta(entity(AGENT), 0),
                    ..Default::default()
                },
            )
            .await
            .expect("resume");
        assert_accepted(&resumed);
        rig.drain().await;
        rig
    }

    /// Round-2 P1-1: an in-process runtime cannot outlive its daemon, so boot's absence proof lets Stop and the
    /// Owner's resume end the old turn, recover the session cold, and launch the next turn fresh.
    #[tokio::test]
    async fn a_stopped_in_process_turn_across_a_reboot_recovers_cold_then_launches_fresh() {
        let rig = rig_in_dead_process("mc-local-reboot", "local-v1", RuntimeClass::InProcess).await;
        let sent = rig
            .send("in-process-at-crash", "continue across the restart")
            .await;
        rig.drain().await;
        assert_eq!(rig.active().expect("accepted turn").intent_key, sent);

        let rig = reboot_stop_and_owner_resume(rig, RuntimeClass::InProcess, true).await;
        assert_eq!(rig.active(), None, "the proven-absent turn ended");
        assert_ne!(rig.session_state().await, HandleState::RecoveryHold);
        assert!(
            rig.daemon
                .read(|state| state.internal.agents[AGENT].boot_absence.is_none()),
            "the proof was consumed"
        );
        let cold_reports = common::agent_transcripts(&rig.daemon)
            .iter()
            .filter(|item| {
                matches!(
                    &item.body,
                    Some(v1::transcript_item::Body::Marker(marker))
                        if marker.label.starts_with(akort_daemon_mission::mission::OWNER_RECOVERED_COLD)
                )
            })
            .count();
        assert_eq!(
            cold_reports, 1,
            "the Owner's resume recovered the session cold"
        );

        let next = rig.send("after-recovery", "carry on").await;
        rig.drain().await;
        rig.hibernator.join_resumes().await;
        rig.drain().await;
        assert_eq!(
            rig.delivered()
                .iter()
                .map(|turn| turn.attempt.intent_key.clone())
                .collect::<Vec<_>>(),
            [next],
            "the next turn runs on a freshly launched runtime"
        );
        assert_eq!(rig.adapter.fake.live_sessions(&key("local-v1")), 1);
    }

    /// Round-2 P1-1: without a Stop, the Owner's cold recovery itself consumes the proof and ends the turn.
    #[tokio::test]
    async fn an_owner_resume_alone_recovers_an_in_process_turn_across_a_reboot() {
        let rig =
            rig_in_dead_process("mc-local-reboot-owner", "local-v1", RuntimeClass::InProcess).await;
        rig.send("in-process-owner", "continue across the restart")
            .await;
        rig.drain().await;
        assert!(rig.active().is_some());

        let rig = reboot_stop_and_owner_resume(rig, RuntimeClass::InProcess, false).await;
        assert_eq!(rig.active(), None);
        assert_ne!(rig.session_state().await, HandleState::RecoveryHold);
        assert!(
            rig.daemon
                .read(|state| state.internal.agents[AGENT].boot_absence.is_none())
        );
    }

    /// Round-2 P1-1: a subprocess runtime may outlive its daemon, so no boot proof exists and the open turn stays held.
    #[tokio::test]
    async fn a_stopped_subprocess_turn_across_a_reboot_stays_held() {
        let rig = rig_on(
            "mc-subprocess-reboot",
            "claude",
            RuntimeClass::PerSessionSubprocess,
            Arc::new(AliveHost),
        )
        .await;
        let sent = rig
            .send("subprocess-at-crash", "continue across the restart")
            .await;
        rig.drain().await;
        assert_eq!(rig.active().expect("accepted turn").intent_key, sent);

        let rig = reboot_stop_and_owner_resume(rig, RuntimeClass::PerSessionSubprocess, true).await;
        assert_eq!(rig.active().map(|open| open.intent_key), Some(sent));
        assert_eq!(rig.session_state().await, HandleState::RecoveryHold);
        assert!(
            rig.daemon
                .read(|state| state.internal.agents[AGENT].boot_absence.is_none())
        );
    }

    /// Round-3 P1-1: the instance id is the daemon's, so a hibernator rebuilt around the live adapter proves nothing.
    #[tokio::test]
    async fn a_hibernator_rebuilt_in_the_same_daemon_gives_no_absence_proof() {
        let mut rig = rig("mc-r3-rebuild", "local-v1", RuntimeClass::InProcess).await;
        rig.send("live", "keep the live attempt").await;
        rig.drain().await;
        let active = rig.active().expect("live accepted attempt");

        (rig.ledger, rig.hibernator, rig.runner) =
            runtime(&rig.daemon, rig.adapter.clone(), rig.host.clone());
        rig.hibernator.reconcile_on_boot().await.expect("reconcile");
        assert!(
            rig.daemon
                .read(|s| s.internal.agents[AGENT].boot_absence.is_none())
        );
        stop_agent(&rig.daemon).await;
        rig.drain().await;

        assert_eq!(rig.active(), Some(active), "Stop kept the live attempt");
        assert_eq!(rig.adapter.fake.live_sessions(&key(rig.harness)), 1);
    }

    /// An open attempt whose reserving daemon is unrecorded is never proven gone, even when that daemon is.
    #[tokio::test]
    async fn an_unstamped_open_attempt_stays_held_across_a_reboot() {
        let rig = rig_in_dead_process("mc-r3-unstamped", "local-v1", RuntimeClass::InProcess).await;
        let sent = rig.send("unstamped", "open turn at the crash").await;
        rig.drain().await;
        bound::harness::write(&rig.daemon, |tx| {
            tx.internal().agents.get_mut(AGENT).unwrap().attempt_daemon = None;
            Ok(())
        })
        .await
        .unwrap();

        let rig = reboot_stop_and_owner_resume(rig, RuntimeClass::InProcess, false).await;
        assert_eq!(rig.active().map(|open| open.intent_key), Some(sent));
        assert_eq!(rig.session_state().await, HandleState::RecoveryHold);
        assert!(
            rig.daemon
                .read(|state| state.internal.agents[AGENT].boot_absence.is_none())
        );
    }

    /// Round-3 P2: the reservation's runtime class, not boot's registry, decides absence.
    #[tokio::test]
    async fn a_replacement_in_process_adapter_does_not_reclassify_a_stamped_attempt() {
        for class in [
            RuntimeClass::PerSessionSubprocess,
            RuntimeClass::Multiplexed,
        ] {
            let harness = "opencode";
            let mut rig = rig_on("mc-r3-class", harness, class, Arc::new(AliveHost)).await;
            rig.send("live", "open turn on a runtime that can survive")
                .await;
            rig.drain().await;
            let active = rig.active().expect("accepted turn");
            let replacement = Arc::new(Hooked {
                fake: Arc::new(FakeAdapter::new(harness, RuntimeClass::InProcess)),
                stop_on_deliver: Mutex::new(None),
                reconcile_unknown: AtomicBool::new(false),
                lose_delivery_ack: AtomicBool::new(false),
            });
            rig = rig.reopen();
            (rig.ledger, rig.hibernator, rig.runner) =
                runtime(&rig.daemon, replacement.clone(), rig.host.clone());
            rig.adapter = replacement;
            rig.hibernator.reconcile_on_boot().await.expect("boot");
            assert_eq!(rig.active(), Some(active));
            assert!(
                rig.daemon
                    .read(|s| s.internal.agents[AGENT].boot_absence.is_none()),
                "{class:?} was reclassified by the replacement adapter"
            );
        }
    }

    async fn corrupt(rig: &Rig, intent_key: String, agent_id: &'static str, state: &'static str) {
        bound::harness::write(&rig.daemon, move |tx| {
            tx.sql
                .execute(
                    "INSERT INTO outbox (intent_key, kind, target_kind, target_id, payload, state, claim_generation, created_cursor)
                     VALUES (?1, ?2, 'agents', ?3, X'FF', ?4, 1, 0)
                     ON CONFLICT(intent_key) DO UPDATE SET payload = X'FF', state = ?4, claim_generation = 1",
                    rusqlite::params![intent_key, OUTBOX_KIND_SEND, agent_id, state],
                )
                .unwrap();
            Ok(())
        })
        .await
        .unwrap();
    }

    /// Round-3 P1-3: an uncertain claim is held for the Owner across drains, then the Owner's resume closes it.
    #[tokio::test]
    async fn an_uncertain_claim_stays_held_across_drains_until_the_owner_closes_it() {
        let rig = rig("mc-r3-uncertain-claim", "local-v1", RuntimeClass::InProcess).await;
        let intent = rig.send("uncertain", "keep for Owner review").await;
        let target = intent.clone();
        bound::harness::write(&rig.daemon, move |tx| {
            tx.sql.execute(
                "UPDATE outbox SET state = 'claimed', claim_generation = 1 WHERE intent_key = ?1",
                [target],
            )?;
            Ok(())
        })
        .await
        .unwrap();
        let rig = rig.reopen();
        rig.hibernator.reconcile_on_boot().await.expect("boot");
        assert_eq!(rig.drain().await.uncertain, 1);
        rig.drain().await;
        assert!(rig.delivered().is_empty());
        assert_eq!(rig.row_state(&intent).await.as_deref(), Some("claimed"));
        assert!(rig.daemon.uncertain_outbox_intents().contains_key(&intent));

        let resumed = rig
            .daemon
            .submit(
                &owner(),
                v1::ResumeAgentRequest {
                    meta: meta(entity(AGENT), 0),
                    ..Default::default()
                },
            )
            .await
            .expect("owner close");
        assert_accepted(&resumed);
        assert_eq!(rig.row_state(&intent).await.as_deref(), Some("done"));
        assert!(rig.daemon.uncertain_outbox_intents().is_empty());
        assert!(rig.delivered().is_empty(), "closed, never delivered");
    }

    /// Round-3 P1-3: corrupt rows, claimed or pending, are held on their own and another agent's Send still runs.
    #[tokio::test]
    async fn a_corrupt_row_is_held_alone_and_never_blocks_another_agents_send() {
        let rig =
            rig_in_dead_process("mc-r3-corrupt-other", "local-v1", RuntimeClass::InProcess).await;
        corrupt(&rig, "corrupt-claimed".into(), "agent-other", "claimed").await;
        corrupt(&rig, "corrupt-pending".into(), "agent-other", "pending").await;
        let rig = rig.reopen_as_new_process();
        rig.hibernator.reconcile_on_boot().await.expect("boot");
        let sent = rig.send("healthy", "runs regardless").await;
        let report = rig
            .daemon
            .drain_agent_outbox_gated(&rig.runner, rig.hibernator.clone())
            .await;
        assert!(report.is_ok(), "{report:?}");
        rig.hibernator.join_resumes().await;
        rig.drain().await;
        assert_eq!(rig.active().map(|open| open.intent_key), Some(sent));
        let held = rig.daemon.uncertain_outbox_intents();
        for row in ["corrupt-claimed", "corrupt-pending"] {
            assert!(held.contains_key(row), "{row} is held: {held:?}");
        }
        assert_eq!(
            rig.row_state("corrupt-claimed").await.as_deref(),
            Some("claimed")
        );
    }

    /// Round-3 P1-3: Stop closes the agent's own corrupt claim through its usual close path.
    #[tokio::test]
    async fn stop_closes_a_corrupt_claim() {
        let rig = rig("mc-r3-corrupt-stop", "local-v1", RuntimeClass::InProcess).await;
        let intent = rig.send("unreadable", "retain this claim").await;
        corrupt(&rig, intent.clone(), AGENT, "claimed").await;
        let rig = rig.reopen();
        rig.hibernator.reconcile_on_boot().await.expect("boot");
        rig.drain().await;
        assert_eq!(rig.row_state(&intent).await.as_deref(), Some("claimed"));

        stop_agent(&rig.daemon).await;
        assert_eq!(rig.row_state(&intent).await.as_deref(), Some("done"));
        assert!(rig.daemon.uncertain_outbox_intents().is_empty());
        assert!(rig.delivered().is_empty());
    }

    /// Round-3 P1-3: the Owner's resume closes the agent's own corrupt claim by its row identity.
    #[tokio::test]
    async fn an_owner_resume_closes_a_corrupt_claim() {
        let rig = rig("mc-r3-corrupt-owner", "local-v1", RuntimeClass::InProcess).await;
        let intent = rig.send("unreadable", "retain this claim").await;
        corrupt(&rig, intent.clone(), AGENT, "claimed").await;
        let rig = rig.reopen();
        rig.hibernator.reconcile_on_boot().await.expect("boot");
        rig.drain().await;

        let resumed = rig
            .daemon
            .submit(
                &owner(),
                v1::ResumeAgentRequest {
                    meta: meta(entity(AGENT), 0),
                    ..Default::default()
                },
            )
            .await
            .expect("owner close");
        assert_accepted(&resumed);
        assert_eq!(rig.row_state(&intent).await.as_deref(), Some("done"));
        assert!(rig.daemon.uncertain_outbox_intents().is_empty());
        let next = rig.send("after-close", "carry on").await;
        rig.drain().await;
        rig.hibernator.join_resumes().await;
        rig.drain().await;
        assert_eq!(rig.active().map(|open| open.intent_key), Some(next));
    }

    async fn store_payload_as_text(rig: &Rig, intent_key: &str) {
        let intent_key = intent_key.to_owned();
        bound::harness::write(&rig.daemon, move |tx| {
            tx.sql.execute(
                "UPDATE outbox SET payload = 'unreadable' WHERE intent_key = ?1",
                [intent_key],
            )?;
            Ok(())
        })
        .await
        .unwrap();
    }

    /// A payload SQLite stores as TEXT is held on its own row and never aborts another agent's drain.
    #[tokio::test]
    async fn a_text_typed_payload_is_held_alone_and_never_blocks_another_agents_send() {
        let rig = rig("mc-text-payload-other", "local-v1", RuntimeClass::InProcess).await;
        corrupt(&rig, "text-claimed".into(), "agent-other", "claimed").await;
        corrupt(&rig, "text-pending".into(), "agent-other", "pending").await;
        store_payload_as_text(&rig, "text-claimed").await;
        store_payload_as_text(&rig, "text-pending").await;
        let sent = rig.send("healthy", "runs regardless").await;
        let report = rig
            .daemon
            .drain_agent_outbox_gated(&rig.runner, rig.hibernator.clone())
            .await;
        assert!(report.is_ok(), "{report:?}");
        rig.hibernator.join_resumes().await;
        rig.drain().await;
        assert_eq!(rig.active().map(|open| open.intent_key), Some(sent));
        let held = rig.daemon.uncertain_outbox_intents();
        for row in ["text-claimed", "text-pending"] {
            assert!(held.contains_key(row), "{row} is held: {held:?}");
        }
    }

    /// Stop and the Owner's resume each close the agent's own TEXT-typed claim by its row identity.
    #[tokio::test]
    async fn stop_or_owner_resume_closes_a_text_typed_claim() {
        for stop in [true, false] {
            let rig = rig("mc-text-payload-close", "local-v1", RuntimeClass::InProcess).await;
            let intent = rig.send("unreadable", "retain this claim").await;
            corrupt(&rig, intent.clone(), AGENT, "claimed").await;
            store_payload_as_text(&rig, &intent).await;
            let report = rig
                .daemon
                .drain_agent_outbox_gated(&rig.runner, rig.hibernator.clone())
                .await;
            assert!(report.is_ok(), "{report:?}");
            assert!(rig.daemon.uncertain_outbox_intents().contains_key(&intent));
            match stop {
                true => stop_agent(&rig.daemon).await,
                false => {
                    let resumed = rig
                        .daemon
                        .submit(
                            &owner(),
                            v1::ResumeAgentRequest {
                                meta: meta(entity(AGENT), 0),
                                ..Default::default()
                            },
                        )
                        .await
                        .expect("owner close");
                    assert_accepted(&resumed);
                }
            }
            assert_eq!(
                rig.row_state(&intent).await.as_deref(),
                Some("done"),
                "stop={stop}"
            );
            assert!(rig.daemon.uncertain_outbox_intents().is_empty());
            assert!(rig.delivered().is_empty());
        }
    }

    /// The Owner's resume of a Stopped agent restamps pending Sends; a TEXT-typed one is skipped, never rejecting it.
    #[tokio::test]
    async fn owner_resume_skips_a_text_typed_pending_send_when_restamping() {
        let rig = rig(
            "mc-text-pending-resume",
            "local-v1",
            RuntimeClass::InProcess,
        )
        .await;
        stop_agent(&rig.daemon).await;
        corrupt(&rig, "text-pending".into(), AGENT, "pending").await;
        store_payload_as_text(&rig, "text-pending").await;
        let resumed = rig
            .daemon
            .submit(
                &owner(),
                v1::ResumeAgentRequest {
                    meta: meta(entity(AGENT), 0),
                    ..Default::default()
                },
            )
            .await
            .expect("owner resume");
        assert_accepted(&resumed);
        let kept: (String, String) = bound::harness::write(&rig.daemon, |tx| {
            Ok(tx.sql.query_row(
                "SELECT typeof(payload), state FROM outbox WHERE intent_key = 'text-pending'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?)
        })
        .await
        .unwrap();
        assert_eq!(
            kept,
            ("text".into(), "pending".into()),
            "left for the drain to hold"
        );
    }

    /// A held Send whose payload no longer decodes still blocks its mission, resolved from the row's agent target.
    #[tokio::test]
    async fn an_unreadable_held_send_is_a_mission_blocker() {
        use akort_daemon_plan_engine::plan_engine::review_gates::{MISSION_FENCED, blockers_for};

        let rig = rig("mc-unreadable-blocker", "local-v1", RuntimeClass::InProcess).await;
        let intent = rig.send("unreadable", "must show up for the Owner").await;
        corrupt(&rig, intent.clone(), AGENT, "claimed").await;
        rig.drain().await;
        assert_eq!(rig.row_state(&intent).await.as_deref(), Some("claimed"));
        assert!(rig.daemon.uncertain_outbox_intents().contains_key(&intent));

        let blockers = bound::harness::write(&rig.daemon, |tx| {
            let mission = tx.internal_ref().agents[AGENT].mission_id.clone();
            Ok(blockers_for(
                tx.state(),
                tx.sql,
                ids::ENV_LOCAL,
                &v1::Ref {
                    kind: MISSION_FENCED.into(),
                    id: mission,
                    ..Default::default()
                },
            )
            .expect("mission blockers"))
        })
        .await
        .expect("read blockers");
        assert!(
            blockers
                .iter()
                .any(|row| row.r#ref.as_ref().is_some_and(|r| r.id == intent)),
            "the unreadable claim is held but absent from mission blockers: {blockers:?}"
        );
    }

    /// Reopening the store inside one process proves nothing about an in-process runtime that is still live.
    #[tokio::test]
    async fn reopening_the_daemon_in_process_never_proves_a_live_runtime_gone() {
        let rig = rig("mc-reopen-live", "local-v1", RuntimeClass::InProcess).await;
        rig.send("before-reopen", "still active").await;
        rig.drain().await;
        let attempt = rig.active().expect("active turn");
        let rig = rig.reopen();
        assert_eq!(rig.adapter.fake.live_sessions(&key(rig.harness)), 1);

        rig.hibernator.reconcile_on_boot().await.expect("boot");
        let proof = rig
            .daemon
            .read(|s| s.internal.agents[AGENT].boot_absence.clone());
        stop_agent(&rig.daemon).await;
        rig.drain().await;

        assert_eq!(rig.adapter.fake.live_sessions(&key(rig.harness)), 1);
        assert_eq!((proof, rig.active()), (None, Some(attempt)));
    }

    #[tokio::test]
    async fn a_replayed_stop_cancel_keeps_the_held_unknown_attempt() {
        let rig = rig_on(
            "mc-replay-hold",
            "claude",
            RuntimeClass::PerSessionSubprocess,
            Arc::new(AliveHost),
        )
        .await;
        rig.adapter
            .fake
            .script_turn_identity(Some("pt-unknown".into()));
        *rig.adapter.stop_on_deliver.lock() = Some(rig.daemon.clone());
        let send = rig.send("cmd-1", "work").await;
        rig.drain().await;
        let held = rig.active().expect("the first cancel had no proof");
        assert_eq!(held.intent_key, send);
        assert_eq!(rig.session_state().await, HandleState::RecoveryHold);

        rig.drain().await;

        assert_eq!(rig.active(), Some(held), "replaying Stop cannot prove exit");
        assert_eq!(rig.session_state().await, HandleState::RecoveryHold);
        assert_ne!(
            rig.row_state(&cancel_intent_key(&send)).await.as_deref(),
            Some("done")
        );
    }

    #[tokio::test]
    async fn an_accepted_safe_restart_with_a_lost_ack_reconciles_without_restoring_the_draft() {
        let rig = rig(
            "mc-safe-lost-ack",
            "claude",
            RuntimeClass::PerSessionSubprocess,
        )
        .await;
        rig.send("cmd-1", "work").await;
        rig.drain().await;
        let old = rig.active().unwrap();
        rig.steer_message(v1::SteerMethod::SafeRestart, "start over")
            .await;
        rig.settle(&old).await;
        rig.adapter.lose_delivery_ack.store(true, Ordering::SeqCst);

        rig.drain().await;
        let attempt = rig.delivered().last().unwrap().attempt.clone();
        assert_ne!(attempt.intent_key, old.intent_key);
        rig.drain().await;

        assert!(
            rig.queue().is_empty(),
            "the provider accepted the steer once"
        );
        let active = rig.active().expect("the steer turn is open");
        assert_eq!(active.intent_key, attempt.intent_key);
        assert!(matches!(active.phase, AttemptPhase::Accepted { .. }));
        assert_eq!(rig.delivered().len(), 2, "never redelivered");
    }

    /// Commits a Restart or a Stop between the outbox's claim revalidation and the runner's dispatch.
    struct Interrupting<'a> {
        rig: &'a Rig,
        restart: bool,
    }

    impl AgentRunner for Interrupting<'_> {
        fn dispatch(&self, intent: AgentDispatch) -> Io<'_, Result<DispatchAck, DispatchError>> {
            Box::pin(async move {
                if self.restart {
                    let receipt = self
                        .rig
                        .daemon
                        .submit(
                            &owner(),
                            v1::RestartAgentRequest {
                                meta: meta(entity(AGENT), 0),
                                context_policy: Some(v1::ContextPolicy::Fresh as i32),
                            },
                        )
                        .await
                        .expect("restart");
                    assert_accepted(&receipt);
                } else {
                    stop_agent(&self.rig.daemon).await;
                }
                self.rig.runner.dispatch(intent).await
            })
        }
    }

    #[tokio::test]
    async fn send_now_after_a_restart_moved_the_generation_restores_the_held_draft() {
        let rig = rig("mc-send-now-restart", "codex", RuntimeClass::Multiplexed).await;
        rig.adapter.fake.script_steer(Ok(()));
        rig.send("cmd-1", "work").await;
        rig.drain().await;
        let draft = rig.steer_message(v1::SteerMethod::SendNow, "hold").await;
        let before = rig.generation().0;

        rig.daemon
            .drain_agent_outbox_gated(
                &Interrupting {
                    rig: &rig,
                    restart: true,
                },
                rig.hibernator.clone(),
            )
            .await
            .unwrap();

        assert_eq!(rig.generation().0, before + 1);
        assert!(
            !rig.calls()
                .iter()
                .any(|call| matches!(call, FakeCall::SteerTurn { .. }))
        );
        let queue = rig.queue();
        let restored = queue
            .iter()
            .find(|item| item.message_ref.as_ref() == Some(&draft))
            .expect("draft restored");
        assert!(restored.held);
        assert_eq!(restored.text_preview, "hold");
    }

    #[tokio::test]
    async fn a_claimed_safe_restart_never_overwrites_a_committed_stop() {
        let rig = rig("mc-safe-stop", "claude", RuntimeClass::PerSessionSubprocess).await;
        rig.send("cmd-1", "work").await;
        rig.drain().await;
        rig.steer_message(v1::SteerMethod::SafeRestart, "start over")
            .await;
        rig.settle(&rig.active().unwrap()).await;
        let before = rig.generation();

        rig.daemon
            .drain_agent_outbox_gated(
                &Interrupting {
                    rig: &rig,
                    restart: false,
                },
                rig.hibernator.clone(),
            )
            .await
            .unwrap();

        assert_eq!(rig.generation(), before);
        assert_eq!(
            rig.daemon
                .read(|s| s.get::<v1::Agent>(AGENT).unwrap().state),
            Some(v1::AgentState::Stopped as i32)
        );
        assert_eq!(rig.delivered().len(), 1, "the steer turn never started");
    }

    impl Rig {
        async fn cancel_phase(&self, attempt_intent_key: &str) -> Option<String> {
            let key = cancel_intent_key(attempt_intent_key);
            bound::harness::write(&self.daemon, move |tx| {
                Ok(tx
                    .sql
                    .query_row(
                        "SELECT payload FROM outbox WHERE intent_key = ?1",
                        [key],
                        |row| row.get::<_, Vec<u8>>(0),
                    )
                    .ok()
                    .and_then(|payload| serde_json::from_slice::<serde_json::Value>(&payload).ok())
                    .and_then(|value| value.get("cancel_progress").map(ToString::to_string)))
            })
            .await
            .unwrap()
        }
    }

    #[tokio::test]
    async fn a_verified_boot_cancel_keeps_its_hold_and_restart_waits_for_the_owner() {
        let rig = rig("mc-boot-restart", "codex", RuntimeClass::Multiplexed).await;
        rig.adapter
            .fake
            .script_cancel_provider_turn(CancelOutcome::Cancelled);
        rig.open_attempt(
            "send-boot",
            AttemptPhase::Accepted {
                provider_turn_id: Some("codex-turn-boot".into()),
            },
        )
        .await;
        stop_agent(&rig.daemon).await;
        let rig = rig.reopen();
        rig.hibernator.reconcile_on_boot().await.expect("boot");
        assert_eq!(rig.session_state().await, HandleState::RecoveryHold);

        rig.drain().await;

        assert_eq!(rig.provider_cancels(), ["codex-turn-boot"]);
        assert_eq!(rig.active(), None);
        assert_eq!(
            rig.session_state().await,
            HandleState::RecoveryHold,
            "a cancel never infers the hold's cause; the Owner resumes it"
        );
        assert!(
            rig.cancel_phase("send-boot")
                .await
                .is_some_and(|phase| phase.contains("Cancelled"))
        );
        let receipt = rig
            .daemon
            .submit(
                &owner(),
                v1::RestartAgentRequest {
                    meta: meta(entity(AGENT), 0),
                    context_policy: Some(v1::ContextPolicy::Fresh as i32),
                },
            )
            .await
            .unwrap();
        assert_accepted(&receipt);
        let report = rig.drain().await;
        assert_eq!(report.settled, 0, "{report:?}");
        assert!(
            rig.delivered().is_empty(),
            "no seed before the Owner resumes the hold"
        );
        assert_eq!(rig.session_state().await, HandleState::RecoveryHold);
    }

    #[tokio::test]
    async fn a_proven_subprocess_exit_resolves_the_boot_cancel() {
        let rig = rig(
            "mc-claude-exit",
            "claude",
            RuntimeClass::PerSessionSubprocess,
        )
        .await;
        rig.open_attempt(
            "send-dead",
            AttemptPhase::Accepted {
                provider_turn_id: None,
            },
        )
        .await;
        let session_key = key(rig.harness);
        let process = bound::harness::write(&rig.daemon, move |tx| {
            Ok(store::session_process(tx, &session_key).unwrap())
        })
        .await
        .unwrap();
        assert!(matches!(
            ProcfsHost.inspect(process.pid, &process.start_identity),
            Liveness::Exited | Liveness::Reused
        ));
        stop_agent(&rig.daemon).await;
        let rig = rig.reopen();
        rig.hibernator.reconcile_on_boot().await.expect("boot");

        rig.drain().await;

        assert!(
            rig.active().is_none(),
            "the exact subprocess exit was proven"
        );
        assert_eq!(
            rig.row_state(&cancel_intent_key("send-dead"))
                .await
                .as_deref(),
            Some("done")
        );
        assert!(
            rig.cancel_phase("send-dead")
                .await
                .is_some_and(|phase| phase.contains("ProvenExit"))
        );
        assert_eq!(rig.legacy_cancels(), 0, "a dead process is not interrupted");
    }

    #[tokio::test]
    async fn a_held_subprocess_without_exit_proof_stays_held() {
        let rig = rig_on(
            "mc-claude-alive",
            "claude",
            RuntimeClass::PerSessionSubprocess,
            Arc::new(AliveHost),
        )
        .await;
        let attempt = rig
            .open_attempt(
                "send-alive",
                AttemptPhase::Accepted {
                    provider_turn_id: None,
                },
            )
            .await;
        stop_agent(&rig.daemon).await;
        let rig = rig.reopen();
        rig.hibernator.reconcile_on_boot().await.expect("boot");

        rig.drain().await;

        assert_eq!(rig.active(), Some(attempt));
        assert_eq!(rig.session_state().await, HandleState::RecoveryHold);
        assert!(
            rig.cancel_phase("send-alive")
                .await
                .is_some_and(|phase| phase.contains("Held"))
        );
    }

    #[tokio::test]
    async fn a_legacy_interrupt_stays_open_until_its_terminal_even_across_reopen() {
        let rig = rig(
            "mc-claude-interrupt",
            "claude",
            RuntimeClass::PerSessionSubprocess,
        )
        .await;
        let send = rig.send("cmd-legacy", "work").await;
        rig.drain().await;
        let running = rig.active().expect("running");
        stop_agent(&rig.daemon).await;

        rig.drain().await;
        assert_eq!(rig.legacy_cancels(), 1);
        assert_eq!(rig.active(), Some(running.clone()));
        assert_ne!(
            rig.row_state(&cancel_intent_key(&send)).await.as_deref(),
            Some("done"),
            "an interrupt write is not terminal proof"
        );
        assert!(
            rig.cancel_phase(&send)
                .await
                .is_some_and(|phase| phase.contains("Sent"))
        );
        rig.drain().await;
        assert_eq!(
            rig.legacy_cancels(),
            1,
            "a sent interrupt is never rewritten"
        );

        rig.settle(&running).await;
        rig.drain().await;
        assert_eq!(rig.active(), None);
        assert_eq!(
            rig.row_state(&cancel_intent_key(&send)).await.as_deref(),
            Some("done")
        );
        assert!(
            rig.cancel_phase(&send)
                .await
                .is_some_and(|phase| phase.contains("Terminal"))
        );
    }

    #[tokio::test]
    async fn a_sent_interrupt_is_found_again_after_reopen() {
        let rig = rig_on(
            "mc-claude-interrupt-reopen",
            "claude",
            RuntimeClass::PerSessionSubprocess,
            Arc::new(AliveHost),
        )
        .await;
        let send = rig.send("cmd-legacy", "work").await;
        rig.drain().await;
        stop_agent(&rig.daemon).await;
        rig.drain().await;
        assert_eq!(rig.legacy_cancels(), 1);

        let rig = rig.reopen();
        rig.hibernator.reconcile_on_boot().await.expect("boot");
        rig.drain().await;

        assert_ne!(
            rig.row_state(&cancel_intent_key(&send)).await.as_deref(),
            Some("done")
        );
        assert!(rig.active().is_some(), "still unresolved, never dropped");
        assert_eq!(rig.legacy_cancels(), 1);
    }

    impl Rig {
        async fn restart_seeds(&self) -> akort_daemon_mission::mission::AgentOutboxReport {
            let receipt = self
                .daemon
                .submit(
                    &owner(),
                    v1::RestartAgentRequest {
                        meta: meta(entity(AGENT), 0),
                        context_policy: Some(v1::ContextPolicy::Fresh as i32),
                    },
                )
                .await
                .unwrap();
            assert_accepted(&receipt);
            self.drain().await
        }

        async fn retiring(&self) -> bool {
            let session_key = key(self.harness);
            bound::harness::write(&self.daemon, move |tx| {
                let handle = store::load(tx.sql, &session_key)?.unwrap();
                Ok(store::retiring_intent(&handle).is_some())
            })
            .await
            .unwrap()
        }
    }

    #[tokio::test]
    async fn a_verified_stop_cancel_keeps_an_independent_retire_hold() {
        let rig = rig("mc-retire-hold", "codex", RuntimeClass::Multiplexed).await;
        rig.provider_accepts("send-retire").await;
        rig.open_attempt(
            "send-retire",
            AttemptPhase::Accepted {
                provider_turn_id: Some("codex-turn-retire".into()),
            },
        )
        .await;
        let receipt = rig
            .daemon
            .submit(
                &owner(),
                v1::RestartAgentRequest {
                    meta: meta(entity(AGENT), 0),
                    context_policy: Some(v1::ContextPolicy::Fresh as i32),
                },
            )
            .await
            .unwrap();
        assert_accepted(&receipt);
        rig.drain().await;
        assert_eq!(rig.session_state().await, HandleState::RecoveryHold);
        assert!(
            rig.retiring().await,
            "the old session keeps its retire marker"
        );

        stop_agent(&rig.daemon).await;
        rig.adapter
            .fake
            .script_cancel_provider_turn(CancelOutcome::Cancelled);
        rig.drain().await;

        assert_eq!(rig.active(), None);
        assert_eq!(
            rig.row_state(&cancel_intent_key("send-retire"))
                .await
                .as_deref(),
            Some("done")
        );
        assert_eq!(
            rig.session_state().await,
            HandleState::RecoveryHold,
            "cancelling the turn proves nothing about the independent retire"
        );
        assert!(rig.retiring().await);
    }

    #[tokio::test]
    async fn a_proven_subprocess_exit_recovers_through_the_held_transition_and_restart_seeds() {
        let rig = rig(
            "mc-dead-restart",
            "claude",
            RuntimeClass::PerSessionSubprocess,
        )
        .await;
        rig.open_attempt(
            "send-dead",
            AttemptPhase::Accepted {
                provider_turn_id: None,
            },
        )
        .await;
        stop_agent(&rig.daemon).await;
        let rig = rig.reopen();
        rig.hibernator.reconcile_on_boot().await.expect("boot");
        assert_eq!(rig.session_state().await, HandleState::RecoveryHold);

        rig.drain().await;

        assert!(
            rig.cancel_phase("send-dead")
                .await
                .is_some_and(|phase| phase.contains("ProvenExit"))
        );
        assert_eq!(rig.active(), None);
        assert_ne!(rig.session_state().await, HandleState::RecoveryHold);
        let report = rig.restart_seeds().await;
        assert_eq!(report.settled, 1, "{report:?}");
        assert_eq!(rig.delivered().len(), 1, "the restart seeded");
    }

    #[tokio::test]
    async fn a_non_crash_stop_releases_through_proven_exit_without_the_owner() {
        let rig = rig("mc-live-exit", "claude", RuntimeClass::PerSessionSubprocess).await;
        rig.adapter.fake.script_turn_identity(Some("pt-1".into()));
        rig.send("cmd-1", "work").await;
        rig.drain().await;
        stop_agent(&rig.daemon).await;
        rig.drain().await;
        assert_eq!(rig.provider_cancels(), ["pt-1"]);
        assert_eq!(
            rig.session_state().await,
            HandleState::RecoveryHold,
            "the provider could not prove the cancel"
        );

        rig.drain().await;

        assert_eq!(rig.active(), None, "its exact process is gone");
        assert_ne!(rig.session_state().await, HandleState::RecoveryHold);
        let report = rig.restart_seeds().await;
        assert_eq!(report.settled, 1, "{report:?}");
        assert_eq!(
            rig.delivered().len(),
            2,
            "the restart seeded after the stopped turn"
        );
    }

    #[tokio::test]
    async fn restart_on_another_account_waits_while_any_session_is_held() {
        let rig = rig("mc-boot-cancel-repin", "codex", RuntimeClass::Multiplexed).await;
        bound::harness::write(&rig.daemon, |tx| {
            let alternate_pool = "pool-primary";
            let alternate_account = "acct-primary";
            let policy_id = "test-policy-primary";
            tx.put(v1::Pool {
                r#ref: Some(tx.make_ref("pools", alternate_pool, 1)),
                harness_key: "codex".into(),
                ..Default::default()
            });
            tx.put(v1::Account {
                r#ref: Some(tx.make_ref("accounts", alternate_account, 1)),
                harness_key: "codex".into(),
                status: Some(v1::AccountLifecycleStatus::AccountStatusActive as i32),
                health: Some(v1::AccountHealth::Healthy as i32),
                ..Default::default()
            });
            tx.internal().accounts.insert(
                alternate_account.into(),
                AccountMeta {
                    pool_key: alternate_pool.into(),
                    aimd_window: 8,
                    aimd_capacity: 8,
                    ..Default::default()
                },
            );
            register_source(
                tx,
                "codex",
                alternate_account,
                alternate_account,
                1,
                SourceBinding::OwnHome,
            )
            .expect("source");
            tx.put(v1::FallbackPolicy {
                r#ref: Some(tx.make_ref("policies", policy_id, 1)),
                scope: Some(v1::fallback_policy::Scope::MissionId(MISSION.into())),
                primary: Some(v1::RouteTarget {
                    harness_key: "codex".into(),
                    model_key: "model".into(),
                    pool_key: alternate_pool.into(),
                    execution_mode: Some(v1::RouteExecutionMode::LocalExecution as i32),
                    ..Default::default()
                }),
                ..Default::default()
            });
            tx.internal().agents.get_mut(AGENT).unwrap().policy_id = Some(policy_id.into());
            Ok(())
        })
        .await
        .expect("fallback account alongside a different policy primary");

        rig.provider_accepts("send-boot").await;
        rig.open_attempt(
            "send-boot",
            AttemptPhase::Accepted {
                provider_turn_id: Some("codex-turn-boot".into()),
            },
        )
        .await;
        stop_agent(&rig.daemon).await;
        let rig = rig.reopen();
        rig.hibernator.reconcile_on_boot().await.expect("boot");
        rig.adapter
            .fake
            .script_cancel_provider_turn(CancelOutcome::Cancelled);
        rig.drain().await;

        assert_eq!(rig.provider_cancels(), ["codex-turn-boot"]);
        assert_eq!(rig.active(), None);
        assert_eq!(rig.session_state().await, HandleState::RecoveryHold);

        let report = rig.restart_seeds().await;
        let restart_account = rig
            .daemon
            .read(|s| s.get::<v1::Pin>(AGENT).unwrap().account_key.clone());
        assert_eq!(restart_account, "acct-primary");
        assert_eq!(rig.session_state().await, HandleState::RecoveryHold);
        assert_eq!(
            report.settled, 0,
            "Restart must await Owner ResumeAgent: {report:?}"
        );
        assert_eq!(
            rig.delivered().len(),
            1,
            "only the stopped turn; no seed into a second runtime"
        );
        assert!(
            !rig.calls().iter().any(
                |call| matches!(call, FakeCall::Spawn(key) if key.account_key == "acct-primary")
            ),
            "nothing launched on the new account"
        );
    }
}
