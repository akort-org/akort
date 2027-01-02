mod budget;

use super::builder::render_delta;

use std::path::PathBuf;
use std::sync::Arc;

use super::*;
use crate::clock::ManualClock;
use crate::daemon::DaemonConfig;
use crate::fixture::{at, ids};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "akort-mcp-preamble-{label}-{}",
            uuid::Uuid::now_v7()
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn open_seeded(dir: &TempDir) -> Arc<AkortDaemon> {
    crate::daemon::test_support::template::open(
        DaemonConfig::new(&dir.0)
            .with_clock(Arc::new(ManualClock::new(at(10, 50))))
            .with_atlas_seed(),
    )
    .expect("open seeded daemon")
}

fn role_contract(role: CanonicalRole) -> String {
    build_role_instructions(role)
        .sections
        .into_iter()
        .filter(|section| section.id.starts_with("role_contract"))
        .map(|section| section.body)
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn f183_dag_shape_rules_are_in_coordinator_speccer_and_spec_reviewer_preambles() {
    let shape_rules = |role: CanonicalRole, text: &str| {
        let lower = text.to_lowercase();
        for needle in [
            "thin seam",
            "disjoint parallel fan-out",
            "thin wire-up",
            ">8 files",
            ">2 top-level modules",
            "never serialize disjoint work",
            "akort.plan_manage",
            "sole plan truth",
            "static html",
            "mermaid",
            "infodump the full dag into chat",
        ] {
            assert!(
                lower.contains(needle),
                "{role:?} contract lacks {needle:?}: {text}"
            );
        }
    };

    for role in [
        CanonicalRole::Root,
        CanonicalRole::SubCoordinator,
        CanonicalRole::Lead,
    ] {
        shape_rules(role, &role_contract(role));
    }

    let researcher = role_contract(CanonicalRole::Researcher);
    assert!(
        researcher.contains("speccer"),
        "Researcher preamble serves speccer: {researcher}"
    );
    shape_rules(CanonicalRole::Researcher, &researcher);

    let spec_reviewer = role_contract(CanonicalRole::SpecReviewer).to_lowercase();
    for needle in [
        "p1",
        "blocking_findings",
        "akort.review_submit",
        ">8 files",
        ">2 top-level modules",
        "serial",
    ] {
        assert!(
            spec_reviewer.contains(needle),
            "SpecReviewer contract lacks {needle:?}: {spec_reviewer}"
        );
    }
}

#[test]
fn every_role_is_told_whom_to_ask_and_with_what() {
    for role in CanonicalRole::ALL {
        let protocol: String = build_role_instructions(role)
            .sections
            .into_iter()
            .filter(|section| section.id.starts_with("shared_protocol"))
            .map(|section| section.body)
            .collect();
        let way = match role {
            CanonicalRole::Root => "Ask the owner in your reply;",
            _ => "Ask with akort.ask_parent only;",
        };
        assert!(protocol.contains(way), "{role:?}: {protocol}");
        assert_eq!(
            protocol
                .matches("a question through your program's own tool reaches nobody.")
                .count(),
            1,
            "{role:?}: {protocol}"
        );
    }
}

#[test]
fn f183_every_role_section_stays_under_4000_bytes_and_lead_contract_under_1400() {
    for role in CanonicalRole::ALL {
        let instructions = build_role_instructions(role);
        instructions.verify_bounds().expect("within bounds");
        for section in &instructions.sections {
            assert!(
                section.byte_len() <= MAX_SECTION_BYTES
                    && section.byte_len() < HARD_SECTION_LIMIT_BYTES,
                "{} {} is {} bytes",
                role.as_str(),
                section.id,
                section.byte_len()
            );
        }
    }
    let lead = role_contract(CanonicalRole::Lead);
    assert!(lead.len() < 1_400, "Lead contract is {} bytes", lead.len());
}

#[test]
fn commit_dag_is_in_coordinator_lead_and_speccer_role_contracts() {
    for role in [
        CanonicalRole::Root,
        CanonicalRole::SubCoordinator,
        CanonicalRole::Lead,
        CanonicalRole::Researcher,
    ] {
        let text = role_contract(role);
        for needle in ["commit_dag", "plan_manage"] {
            assert!(
                text.contains(needle),
                "{role:?} contract lacks {needle:?}: {text}"
            );
        }
    }
}

#[test]
fn v1_cert_behavioral_workflows_are_explicit_in_role_contracts() {
    let sub_coord = role_contract(CanonicalRole::SubCoordinator);
    for needle in [
        "Initialize Project Docs",
        "akort.research",
        "akort.wave_manage(open) WITHOUT expected_count",
        "akort.spawn_lead(wave_id)",
        "akort.wave_manage(seal, wave_id)",
        "immediately in the same turn call akort.docs(upsert",
        "rel_path=\"overview.md\", expected_revision=0)",
    ] {
        assert!(
            sub_coord.contains(needle),
            "SubCoordinator lacks {needle:?}"
        );
    }

    let lead = role_contract(CanonicalRole::Lead);
    for needle in [
        "file locks",
        "seam contracts",
        "escalate mission-level structural changes",
        "blocked decisions",
        "root-cause fixes",
        "full invariant class",
        "invariant class",
        "production-helper",
        "ONLY exact named paths",
        "stage_update(evidence_ref|waive_reason) ONLY delegation check",
        "never pre-satisfy completion checks",
        "stage_check_unmet nudge",
        "Delta(no ask_parent/research)",
        "list_findings",
        "finding_manage(triage,omit assignee)",
        "implement immediately",
        "LeadScope(no ask_parent/update/implement;<=2 subtree_read): ONLY",
        "scope_manage(check_criteria)",
        "lane_verify(verify,node_id)",
        "On lead_delegation_nudge, same turn run ALL 3: implement(even if spawned)->lane_verify(verify,node_id)->lane_complete(mark_done,node_id)(no escalate).",
    ] {
        assert!(lead.contains(needle), "Lead lacks {needle:?}");
    }

    let implementer = role_contract(CanonicalRole::Implementer);
    for needle in [
        "If a task needs an edit outside your granted file locks, ask parent FIRST via akort.ask_parent",
        "Always wrap shared-resource work",
        "akort.ask_parent",
        "akort.lease_manage acquire -> release",
        "holder_id",
        "akort.docs(for_files) followed by bounded akort.docs(read)",
        "akort.lease_manage(release, lease_id) in the SAME turn",
        "never leave a lease held at turn end",
    ] {
        assert!(implementer.contains(needle), "Implementer lacks {needle:?}");
    }

    let spec_reviewer = role_contract(CanonicalRole::SpecReviewer);
    assert!(
        spec_reviewer.contains(
            "After review_submit, reply in 1-2 short plain sentences with NO arrow chains (->) or edge lists."
        ),
        "SpecReviewer lacks concise plain-text reply guidance"
    );
}

#[test]
fn questions_are_required_and_coordinators_are_told_not_to_poll() {
    let implementer = role_contract(CanonicalRole::Implementer);
    assert!(implementer.contains("question required"), "{implementer}");
    for role in CanonicalRole::ALL {
        let text = build_role_instructions(role).render();
        let coordinates = matches!(
            role,
            CanonicalRole::Root | CanonicalRole::SubCoordinator | CanonicalRole::Lead
        );
        let told = text.contains("arrive as system messages: end your turn instead of polling");
        assert_eq!(told, coordinates, "{}", role.as_str());
    }
}

#[test]
fn static_role_instructions_place_static_prefix_before_unique_ids_under_3800_bytes() {
    for role in CanonicalRole::ALL {
        let base = build_role_instructions(role);
        base.verify_bounds().expect("static sections within 3800B");

        let ctx_a = RoleInstructionContext {
            mission_id: "mission-alpha-111".into(),
            agent_id: "agent-alpha-001".into(),
            thread_id: "thread-alpha-001".into(),
            depth: 2,
            worktree_path: Some("/worktrees/mission-alpha/lane-1".into()),
            owned_files: (0..220)
                .map(|i| format!("crates/akort-daemon/src/generated/file_{i:03}.rs"))
                .collect(),
            interaction_mode: None,
            stages: (0..6)
                .map(|ord| StageSpecSummary {
                    stage_id: format!("stage-{ord}"),
                    ordinal: ord,
                    name: format!("Stage {ord}"),
                    checks: vec![format!("check-{ord}-a"), format!("check-{ord}-b")],
                })
                .collect(),
        };
        let ctx_b = RoleInstructionContext {
            mission_id: "mission-beta-222".into(),
            agent_id: "agent-beta-009".into(),
            thread_id: "thread-beta-009".into(),
            depth: 2,
            worktree_path: Some("/worktrees/mission-beta/lane-9".into()),
            owned_files: vec!["crates/akort-daemon/src/lib.rs".into()],
            interaction_mode: None,
            stages: vec![],
        };

        let inst_a = base.with_session_context(&ctx_a);
        let inst_b = base.with_session_context(&ctx_b);
        inst_a
            .verify_bounds()
            .expect("dynamic split sections within 3800B");
        inst_b
            .verify_bounds()
            .expect("sibling sections within 3800B");

        for section in &inst_a.sections {
            assert!(
                section.byte_len() <= MAX_SECTION_BYTES
                    && section.byte_len() < HARD_SECTION_LIMIT_BYTES,
                "role {} section {} exceeded 3800B ({})",
                role.as_str(),
                section.id,
                section.byte_len()
            );
        }

        let prefix_a = inst_a.static_prefix();
        let prefix_b = inst_b.static_prefix();
        assert_eq!(
            prefix_a,
            prefix_b,
            "siblings of role {} must share byte-identical static prefix",
            role.as_str()
        );
        let rendered_a = inst_a.render();
        assert!(rendered_a.starts_with(&prefix_a));
        assert!(!prefix_a.contains(&ctx_a.mission_id));
        assert!(!prefix_a.contains(&ctx_a.agent_id));
        assert!(!prefix_a.contains(&ctx_a.thread_id));
        assert!(rendered_a[prefix_a.len()..].contains(&ctx_a.agent_id));
    }
}

#[tokio::test]
async fn clean_preamble_emits_zero_bytes_when_no_new_events_exist() {
    let dir = TempDir::new("clean");
    let daemon = open_seeded(&dir);
    let builder = DeltaPreambleBuilder::new();

    initialize_cursors_at_head(&daemon, "agent-w001")
        .await
        .expect("init cursors");
    let res = builder
        .build(&daemon, "agent-w001", Some(daemon.stream_epoch()))
        .await
        .expect("build clean preamble");
    assert!(res.is_clean());
    assert_eq!(res.as_str(), "");
    assert_eq!(res.as_str().len(), 0);
    assert_eq!(res.estimated_tokens(), 0);

    daemon.shutdown();
}

#[tokio::test]
async fn critical_preempts_normal_without_skipping_normal_and_replays_until_committed() {
    let dir = TempDir::new("dual-cursor");
    let daemon = open_seeded(&dir);
    let builder = DeltaPreambleBuilder::new();

    initialize_cursors_at_head(&daemon, "agent-w001")
        .await
        .expect("init cursors");

    for i in 0..45u64 {
        daemon
            .host(move |tx| {
                let mut node = tx
                    .get::<v1::PlanNode>(ids::NODE_MAP_VIEW)
                    .cloned()
                    .expect("node");
                node.revision += 1;
                node.title = Some(format!(
                    "Map view update iteration {i:02} with extra detail"
                ));
                tx.put(node);
                Ok(())
            })
            .await
            .expect("host")
            .expect("put normal node");
    }

    let normal_tail_cursor = daemon.head();

    daemon
        .host(|tx| {
            let mut mission = tx
                .get::<v1::Mission>(ids::MISSION_LIVE)
                .cloned()
                .expect("mission");
            mission.pause_phase = Some(v1::PausePhase::Paused as i32);
            tx.put(mission);

            tx.put(v1::FileLock {
                r#ref: Some(tx.make_ref("file_locks", "atlas-app:src/map.rs", 1)),
                repo_id: "atlas-app".into(),
                canonical_path: "src/map.rs".into(),
                holder_lane_id: ids::NODE_MAP_VIEW.into(),
                ownership_version: 1,
                grant_ref: Some(tx.make_ref("grants", "grant-test", 1)),
                acquired_at: None,
            });
            tx.remove::<v1::FileLock>("atlas-app:src/map.rs");
            Ok(())
        })
        .await
        .expect("host")
        .expect("emit critical events");

    let head_after_critical = daemon.head();
    assert!(head_after_critical > normal_tail_cursor);

    let first = builder
        .build(&daemon, "agent-w001", Some(daemon.stream_epoch()))
        .await
        .expect("build first delta");
    let first_replay = builder
        .build(&daemon, "agent-w001", Some(daemon.stream_epoch()))
        .await
        .expect("crash replay before commit must return identical delta");
    assert_eq!(first, first_replay);

    let PreambleResult::Delta {
        ref text,
        estimated_tokens,
        critical_count,
        normal_count,
        deferred_normal_count,
        deferred_critical_count,
        pending_cursors,
    } = first
    else {
        panic!("expected Delta preamble, got {first:?}");
    };
    assert!(estimated_tokens <= MAX_DELTA_PREAMBLE_TOKENS);
    assert!(text.len() <= MAX_DELTA_PREAMBLE_BYTES);
    assert!(critical_count >= 2);
    assert_eq!(deferred_critical_count, 0);
    assert!(deferred_normal_count > 0);
    assert_eq!(pending_cursors.critical_cursor_seq, head_after_critical);
    assert!(
        pending_cursors.normal_cursor_seq < normal_tail_cursor,
        "critical events must never advance normal_cursor_seq past unrendered normal events"
    );
    let crit_pos = text.find("[DELTA CRITICAL]").expect("critical header");
    if normal_count > 0 {
        let norm_pos = text.find("[DELTA NORMAL]").expect("normal header");
        assert!(crit_pos < norm_pos, "critical must precede normal");
    }
    assert!(text.contains("[Pause]"));
    assert!(text.contains("[FileLockRevoke]"));

    commit_delivered_cursors(&daemon, "agent-w001", pending_cursors)
        .await
        .expect("commit turn 1 cursors");

    let mut total_normal = normal_count;
    let mut turns = 1usize;
    loop {
        turns += 1;
        assert!(turns < 20, "drain loop must converge");
        let next = builder
            .build(&daemon, "agent-w001", Some(daemon.stream_epoch()))
            .await
            .expect("build next delta");
        match next {
            PreambleResult::Clean { .. } => break,
            PreambleResult::Delta {
                ref text,
                estimated_tokens,
                critical_count,
                normal_count: n,
                pending_cursors: next_cursors,
                ..
            } => {
                assert!(estimated_tokens <= MAX_DELTA_PREAMBLE_TOKENS);
                assert!(text.len() <= MAX_DELTA_PREAMBLE_BYTES);
                assert_eq!(
                    critical_count, 0,
                    "committed critical events must not replay"
                );
                assert!(n > 0);
                total_normal += n;
                commit_delivered_cursors(&daemon, "agent-w001", next_cursors)
                    .await
                    .expect("commit next cursors");
            }
            PreambleResult::SnapshotExpired { .. } => {
                panic!("unexpected snapshot expiry during normal drain");
            }
        }
    }
    assert_eq!(
        total_normal, 45,
        "all 45 normal events must be delivered without skipping"
    );

    daemon.shutdown();
}

#[tokio::test]
async fn snapshot_expired_triggers_on_epoch_mismatch_pruned_log_and_ahead_cursor() {
    let dir = TempDir::new("snapshot-expired");
    let daemon = open_seeded(&dir);
    let builder = DeltaPreambleBuilder::new();

    initialize_cursors_at_head(&daemon, "agent-w001")
        .await
        .expect("init cursors");

    let epoch_res = builder
        .build(&daemon, "agent-w001", Some("stale-epoch-000"))
        .await
        .expect("epoch mismatch");
    assert!(epoch_res.is_snapshot_expired());
    assert!(epoch_res.estimated_tokens() <= MAX_DELTA_PREAMBLE_TOKENS);
    assert!(epoch_res.as_str().contains("[SNAPSHOT_EXPIRED]"));
    assert!(epoch_res.as_str().contains("akort.plan_manage"));

    let ahead = daemon.head() + 500;
    commit_delivered_cursors(
        &daemon,
        "agent-w001",
        PendingDeltaCursors {
            critical_cursor_seq: ahead,
            normal_cursor_seq: ahead,
            reset_on_snapshot_expired: true,
        },
    )
    .await
    .expect("set cursor ahead of head");
    let ahead_res = builder
        .build(&daemon, "agent-w001", Some(daemon.stream_epoch()))
        .await
        .expect("ahead cursor expired");
    assert!(ahead_res.is_snapshot_expired());
    commit_delivered_cursors(&daemon, "agent-w001", ahead_res.pending_cursors())
        .await
        .expect("commit reset cursors");
    let after_reset = builder
        .build(&daemon, "agent-w001", Some(daemon.stream_epoch()))
        .await
        .expect("clean after reset commit");
    assert!(after_reset.is_clean());

    for i in 0..5u64 {
        daemon
            .host(move |tx| {
                let mut node = tx
                    .get::<v1::PlanNode>(ids::NODE_MAP_VIEW)
                    .cloned()
                    .expect("node");
                node.revision += 1;
                node.title = Some(format!("prune-test-{i}"));
                tx.put(node);
                Ok(())
            })
            .await
            .expect("host")
            .expect("emit events");
    }
    let limits = crate::storage::PruneLimits {
        max_age_ms: -1,
        ..crate::retention::LIMITS.prune
    };
    let now_ms = daemon.now().timestamp_millis();
    let pruned = crate::internal::store(&daemon)
        .run(move |writer| writer.prune_events(&limits, now_ms))
        .await
        .expect("writer")
        .expect("prune event_log");
    assert!(pruned.pruned_through > 1);
    commit_delivered_cursors(
        &daemon,
        "agent-w001",
        PendingDeltaCursors {
            critical_cursor_seq: 1,
            normal_cursor_seq: 1,
            reset_on_snapshot_expired: true,
        },
    )
    .await
    .expect("rewind cursors below retention");

    let pruned_res = builder
        .build(&daemon, "agent-w001", Some(daemon.stream_epoch()))
        .await
        .expect("pruned log triggers snapshot expired");
    assert!(pruned_res.is_snapshot_expired());
    assert!(pruned_res.estimated_tokens() <= MAX_DELTA_PREAMBLE_TOKENS);
    assert!(pruned_res.as_str().len() <= MAX_DELTA_PREAMBLE_BYTES);

    daemon.shutdown();
}
