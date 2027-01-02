use std::sync::Arc;

use akort_proto::v1::{self, IssueCode, PlanNodeKind};

use crate::AkortDaemon;
use crate::clock::ManualClock;
use crate::daemon::{Actor, DaemonConfig};
use crate::fixture::{at, ids};
use crate::plan_engine::commit_dag::test_support::*;
use crate::plan_engine::commit_dag::*;
use crate::plan_engine::node_launchable;
use crate::plan_engine::pipelining::UnlockOn;
use crate::plan_engine::test_support::release_files;
use crate::state::MissionMeta;

async fn seed_clean_mission(daemon: &AkortDaemon, mission_id: &str) {
    let mid = mission_id.to_owned();
    daemon
        .host(move |tx| {
            tx.internal().missions.insert(
                mid.clone(),
                MissionMeta {
                    owner_epoch: 1,
                    owner_environment_id: ids::ENV_LOCAL.into(),
                    ..Default::default()
                },
            );
            tx.put(v1::Mission {
                r#ref: Some(tx.make_ref("missions", &mid, 1)),
                project_id: format!("proj-{mid}"),
                pause_phase: Some(v1::PausePhase::Live as i32),
                owner_epoch: 1,
                ..Default::default()
            });
            Ok(())
        })
        .await
        .expect("host")
        .expect("seed");
}

#[tokio::test]
async fn atomic_commit_handoff_and_durable_outcome_replay_across_reopen() {
    let dir = std::env::temp_dir().join(format!("akort-commit-dag-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let open = || {
        crate::domain_tests::open(
            DaemonConfig::new(&dir).with_clock(Arc::new(ManualClock::new(at(10, 50)))),
        )
        .expect("open")
    };
    let daemon = open();
    let owner = Actor::owner();
    let mid = "mission-clean-1";
    seed_clean_mission(&daemon, mid).await;

    // P1 #2 + P1 #4: ambiguous hyphenated node IDs + prefix-overlapping ordered lanes (`sub/` -> `sub/item.rs`).
    let ordered_prefix = CommitDagInput {
        mission_id: mid.into(),
        repo_id: Some("atlas-app".into()),
        expected_revision: 0,
        client_request_id: "req-prefix-handoff".into(),
        nodes: vec![
            node("a-b", PlanNodeKind::Seam, &["crates/core/src/sub/"]),
            node("c", PlanNodeKind::Lane, &["crates/core/src/sub/item.rs"]),
            node("a", PlanNodeKind::Lane, &["crates/core/src/a.rs"]),
            node("b-c", PlanNodeKind::Lane, &["crates/core/src/bc.rs"]),
        ],
        edges: vec![
            edge("a-b", "c", "contract:sub_api@>=1"),
            edge("a", "b-c", "contract:a_api@>=1"),
        ],
        contracts: vec![contract("sub_api", "a-b", 1), contract("a_api", "a", 1)],
        dry_run: false,
        quote: None,
    };
    let CommitDagOutcome::Accepted(committed) = daemon
        .commit_dag(&owner, ordered_prefix.clone())
        .await
        .expect("commit")
    else {
        panic!("commit")
    };
    assert!(!committed.replayed && committed.revision == 1);
    // Exclusive active FileLock: `a-b` holds `crates/core/src/sub/`; `c` must NOT hold an overlapping active lock yet!
    daemon.read(|s| {
        assert!(
            s.tables
                .edges
                .contains_key(&commit_dag_edge_key("a-b", "c"))
        );
        assert!(
            s.tables
                .edges
                .contains_key(&commit_dag_edge_key("a", "b-c"))
        );
        assert!(
            s.get::<v1::FileLock>("atlas-app:crates/core/src/sub/")
                .is_some()
        );
        assert!(
            s.get::<v1::FileLock>("atlas-app:crates/core/src/sub/item.rs")
                .is_none()
        );
    });

    // Releasing `a-b`'s grant hands off the planned lock to `c` automatically!
    daemon
        .host(|tx| {
            let grant_ref = tx
                .get::<v1::FileLock>("atlas-app:crates/core/src/sub/")
                .and_then(|l| l.grant_ref.clone())
                .expect("a-b grant_ref");
            release_files(
                tx,
                &v1::ReleaseFilesRequest {
                    grant_ref: Some(grant_ref),
                    ..Default::default()
                },
            )?;
            Ok(())
        })
        .await
        .expect("host")
        .expect("release");
    daemon.read(|s| {
        assert!(
            s.get::<v1::FileLock>("atlas-app:crates/core/src/sub/")
                .is_none()
        );
        let handed = s
            .get::<v1::FileLock>("atlas-app:crates/core/src/sub/item.rs")
            .expect("c acquired planned lock via handoff");
        assert_eq!(handed.holder_lane_id, "c");
    });

    // P1 #6: Rejected commit_dag stores exact diagnostics & next_step in commit_dag_outcomes and replays across reopen!
    let bad = CommitDagInput {
        mission_id: mid.into(),
        repo_id: Some("atlas-app".into()),
        expected_revision: 1,
        client_request_id: "req-bad-replay".into(),
        nodes: vec![
            node("bad-1", PlanNodeKind::Lane, &["crates/core/src/dup.rs"]),
            node("bad-2", PlanNodeKind::Lane, &["crates/core/src/dup.rs"]),
        ],
        edges: vec![],
        contracts: vec![],
        dry_run: false,
        quote: None,
    };
    let CommitDagOutcome::Rejected(bad_rej) =
        daemon.commit_dag(&owner, bad.clone()).await.expect("bad")
    else {
        panic!("expected rejected")
    };
    assert_eq!(bad_rej.code, IssueCode::GateBlocked);
    assert!(!bad_rej.diagnostics.is_empty());

    daemon.shutdown();
    let reopened = open();
    let CommitDagOutcome::Accepted(replayed_ok) = reopened
        .commit_dag(&owner, ordered_prefix.clone())
        .await
        .expect("replay ok")
    else {
        panic!("replay ok")
    };
    assert!(replayed_ok.replayed && replayed_ok.metrics == committed.metrics);

    let CommitDagOutcome::Rejected(replayed_rej) =
        reopened.commit_dag(&owner, bad).await.expect("replay rej")
    else {
        panic!("replay rej")
    };
    assert_eq!(replayed_rej.diagnostics, bad_rej.diagnostics);
    assert_eq!(replayed_rej.metrics, bad_rej.metrics);
    assert_eq!(replayed_rej.next_step, bad_rej.next_step);

    // Idempotency conflict still wins over stored commit_dag_outcomes!
    let mut mutated = ordered_prefix;
    mutated.nodes[0].title = "Mutated".into();
    let CommitDagOutcome::Rejected(conflict) = reopened
        .commit_dag(&owner, mutated)
        .await
        .expect("conflict")
    else {
        panic!("conflict")
    };
    assert_eq!(conflict.code, IssueCode::IdempotencyConflict);

    reopened.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn edge_policies_are_written_only_by_an_accepted_commit() {
    let dir = std::env::temp_dir().join(format!("akort-dag-policy-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let open = || {
        crate::domain_tests::open(
            DaemonConfig::new(&dir).with_clock(Arc::new(ManualClock::new(at(10, 50)))),
        )
        .expect("open")
    };
    let daemon = open();
    let owner = Actor::owner();
    let mid = "mission-policy";
    seed_clean_mission(&daemon, mid).await;
    let policies = |daemon: &AkortDaemon| {
        let memory = daemon.read(|s| s.internal.pipelining.edge_policies.clone());
        let conn = rusqlite::Connection::open(dir.join(crate::storage::DATABASE_FILE)).expect("db");
        let stored = crate::pipelining::test_support::load(&conn)
            .expect("load")
            .edge_policies;
        assert_eq!(memory, stored);
        memory
    };

    let mut bad = valid_dag(mid, "req-bad-policy", false);
    bad.edges[0].unlock_on = Some("code_ready".into());
    bad.edges[1].unlock_on = Some("soon".into());
    let CommitDagOutcome::Rejected(rejected) =
        daemon.commit_dag(&owner, bad).await.expect("bad policy")
    else {
        panic!("rejected")
    };
    assert_eq!(rejected.diagnostics[0]["code"], "invalid_unlock_on");
    assert!(policies(&daemon).is_empty());
    daemon.read(|s| {
        assert!(s.get::<v1::PlanNode>("seam").is_none());
        assert_eq!(s.internal.missions.get(mid).unwrap().plan_revision, 0);
    });

    let mut good = valid_dag(mid, "req-policy", true);
    good.edges[0].unlock_on = Some("code_ready".into());
    good.edges[1].unlock_on = Some("verified".into());
    assert!(matches!(
        daemon.commit_dag(&owner, good.clone()).await.expect("dry"),
        CommitDagOutcome::Accepted(_)
    ));
    assert!(policies(&daemon).is_empty());

    good.dry_run = false;
    let CommitDagOutcome::Accepted(committed) = daemon
        .commit_dag(&owner, good.clone())
        .await
        .expect("commit")
    else {
        panic!("accepted")
    };
    let expected = std::collections::BTreeMap::from([(
        commit_dag_edge_key("seam", "lane-a"),
        UnlockOn::CodeReady,
    )]);
    assert_eq!(policies(&daemon), expected);
    daemon.read(|s| {
        let launchable: Vec<&str> = ["lane-a", "lane-b", "seam"]
            .into_iter()
            .filter(|id| node_launchable(s, mid, s.get::<v1::PlanNode>(id).unwrap()))
            .collect();
        assert_eq!(committed.ready_node_ids, launchable);
    });

    daemon.shutdown();
    let reopened = open();
    let CommitDagOutcome::Accepted(replayed) =
        reopened.commit_dag(&owner, good).await.expect("replay")
    else {
        panic!("replayed")
    };
    assert!(replayed.replayed);
    assert_eq!(replayed.ready_node_ids, committed.ready_node_ids);
    assert_eq!(policies(&reopened), expected);
    reopened.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}
