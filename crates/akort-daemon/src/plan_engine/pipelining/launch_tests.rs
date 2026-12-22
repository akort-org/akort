use std::path::PathBuf;
use std::sync::Arc;

use super::*;
use crate::daemon::{Actor, DaemonConfig};
use crate::fixture::ids as seeded;
use crate::plan_engine::pipelining::CodeReady;
use crate::plan_engine::{self, AdoptEvidence, AdoptRequest, node_launchable};
use crate::state::{Attestation, NodeMeta};

const REPO: &str = "atlas-app";
const API: &str = "contract:api@>=1";

struct Fixture(PathBuf, Arc<crate::AkortDaemon>);

impl Fixture {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("akort-launch-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let daemon = crate::AkortDaemon::open(DaemonConfig::new(&dir).with_atlas_seed())
            .expect("open daemon");
        Self(dir, daemon)
    }

    async fn run<R: Send + 'static>(
        &self,
        body: impl FnOnce(&mut Tx) -> Result<R, Rejection> + Send + 'static,
    ) -> Result<R, Rejection> {
        self.1.host(body).await.expect("host")
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.1.shutdown();
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn sha(digit: char) -> String {
    digit.to_string().repeat(40)
}

fn ids(names: &[&str]) -> BTreeSet<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

fn add_node(tx: &mut Tx, id: &str) {
    tx.internal().nodes.insert(
        id.into(),
        NodeMeta {
            mission_id: seeded::MISSION_LIVE.into(),
            repo_id: REPO.into(),
            ..Default::default()
        },
    );
    tx.put(v1::PlanNode {
        id: id.into(),
        revision: 1,
        requires_pr: Some(false),
        ..Default::default()
    });
}

/// Nodes `p` and `n` joined by one edge.
fn pair(tx: &mut Tx, policy: UnlockOn, output: &str) -> Result<v1::Edge, Rejection> {
    add_node(tx, "p");
    add_node(tx, "n");
    let edge = plan_engine::add_edge(tx, "p", "n", output)?;
    store::put_edge_policy(tx, &ref_id(&edge.r#ref), policy)?;
    Ok(edge)
}

fn mark(tx: &mut Tx, final_sha: Option<String>) -> Result<(), Rejection> {
    let row = CodeReady {
        code_ready: true,
        sha: sha('1'),
        branch: None,
        final_sha,
    };
    store::put_mark(tx, "p", row)
}

fn finish(tx: &mut Tx, id: &str) {
    tx.internal().nodes.entry(id.into()).or_default().done = true;
}

fn publish(tx: &mut Tx, version: u64) {
    let id = contract_id(seeded::MISSION_LIVE, "api");
    tx.put(v1::Contract {
        r#ref: Some(tx.make_ref("contracts", &id, version)),
        name: "api".into(),
        publisher_node_id: "p".into(),
        version,
        mission_id: seeded::MISSION_LIVE.into(),
        ..Default::default()
    });
}

fn row(tx: &Tx) -> Option<Upstream> {
    tx.internal_ref().pipelining.upstream("n", "p").cloned()
}

fn speculative(consumed: &[(&str, u64)], final_sha: Option<String>) -> Option<Upstream> {
    Some(Upstream::Speculative(SpeculativeDep {
        base_sha: sha('1'),
        consumed_contracts: consumed
            .iter()
            .map(|(name, version)| ((*name).to_owned(), *version))
            .collect(),
        final_sha,
        proof: None,
        bump: None,
        state: ReconcileState::None,
    }))
}

fn launchable(tx: &Tx) -> bool {
    let node = tx.get::<v1::PlanNode>("n").expect("node");
    node_launchable(tx.state(), seeded::MISSION_LIVE, node)
}

fn command_meta(target: v1::Target) -> Option<v1::CommandMeta> {
    Some(v1::CommandMeta {
        client_request_id: akort_proto::new_request_id(),
        target: Some(v1::Target {
            environment_id: seeded::ENV_LOCAL.into(),
            ..target
        }),
        ..Default::default()
    })
}

fn run_ready(tx: &mut Tx) -> crate::storage::Decision {
    let request = v1::RunReadyRequest {
        meta: command_meta(v1::Target {
            mission_id: Some(seeded::MISSION_LIVE.into()),
            ..Default::default()
        }),
        selection_ref: Some(tx.make_ref("plan_nodes", "n", 0)),
    };
    plan_engine::run_ready(tx, &request)
}

#[tokio::test]
async fn verified_edge_ignores_the_mark() {
    let fixture = Fixture::new();
    let body = |tx: &mut Tx| {
        let edge = pair(tx, UnlockOn::Verified, "")?;
        assert!(!edge_unlocked(tx.state(), &edge));
        mark(tx, None)?;
        assert!(!edge_unlocked(tx.state(), &edge));
        assert!(!launchable(tx));
        finish(tx, "p");
        assert!(edge_unlocked(tx.state(), &edge));
        assert!(launchable(tx));
        record(tx, "n", LaunchKind::Launch)?;
        assert_eq!(row(tx), None);
        Ok(())
    };
    fixture.run(body).await.expect("decide");
}

#[tokio::test]
async fn code_ready_edge_unlocks_on_the_mark_or_done_once_the_contract_is_published() {
    let fixture = Fixture::new();
    let body = |tx: &mut Tx| {
        let edge = pair(tx, UnlockOn::CodeReady, API)?;
        publish(tx, 1);
        assert!(!launchable(tx), "neither marked nor done");
        finish(tx, "p");
        assert!(launchable(tx), "done without a mark");
        tx.internal().nodes.entry("p".into()).or_default().done = false;
        mark(tx, None)?;
        assert!(edge_unlocked(tx.state(), &edge));
        assert!(launchable(tx), "marked");
        tx.remove::<v1::Contract>(&contract_id(seeded::MISSION_LIVE, "api"));
        assert!(!launchable(tx), "contract not published");
        Ok(())
    };
    fixture.run(body).await.expect("decide");
}

#[tokio::test]
async fn run_ready_records_the_mark_and_the_published_version() {
    let fixture = Fixture::new();
    let body = |tx: &mut Tx| {
        pair(tx, UnlockOn::CodeReady, API)?;
        mark(tx, None)?;
        publish(tx, 3);
        run_ready(tx)?;
        assert!(tx.internal_ref().nodes["n"].running);
        let recorded = speculative(&[("api", 3)], None);
        assert_eq!(row(tx), recorded);
        let remark = CodeReady {
            code_ready: true,
            sha: sha('9'),
            branch: None,
            final_sha: None,
        };
        store::put_mark(tx, "p", remark)?;
        record(tx, "n", LaunchKind::Late)?;
        assert_eq!(row(tx), recorded, "an existing row is never rewritten");
        Ok(())
    };
    fixture.run(body).await.expect("decide");
}

#[tokio::test]
async fn launch_after_done_owes_nothing() {
    for marked in [false, true] {
        let fixture = Fixture::new();
        let body = move |tx: &mut Tx| {
            pair(tx, UnlockOn::CodeReady, "")?;
            if marked {
                mark(tx, Some(sha('2')))?;
            }
            finish(tx, "p");
            run_ready(tx)?;
            assert_eq!(row(tx), Some(Upstream::AfterDone));
            Ok(())
        };
        fixture.run(body).await.expect("decide");
    }
}

type Edit = fn(&mut Tx) -> Result<(), Rejection>;

/// Every sign that `n` was worked on before `run_ready`.
const WORK: [Edit; 8] = [
    |tx| attested(tx, Some(true)),
    |tx| attested(tx, Some(false)),
    |tx| attested(tx, None),
    |tx| edit_n(tx, |node| node.verdict = Some(v1::Verdict::Approve as i32)),
    |tx| edit_n(tx, |node| node.reviewed_sha = Some(sha('3'))),
    |tx| edit_n(tx, |node| node.review_count = 1),
    |tx| {
        let own = CodeReady {
            code_ready: true,
            sha: sha('3'),
            branch: None,
            final_sha: None,
        };
        store::put_mark(tx, "n", own)
    },
    |tx| {
        tx.put(v1::PullRequest {
            r#ref: Some(tx.make_ref("prs", "pr-7", 1)),
            number: 7,
            lane_id: "n".into(),
            ..Default::default()
        });
        Ok(())
    },
];

fn attested(tx: &mut Tx, passed: Option<bool>) -> Result<(), Rejection> {
    let attestation = Attestation {
        head_sha: sha('3'),
        passed,
        ..Default::default()
    };
    let nodes = &mut tx.internal().nodes;
    nodes.modify("n", |meta| meta.attestation = Some(attestation));
    Ok(())
}

fn edit_n(tx: &mut Tx, edit: impl FnOnce(&mut v1::PlanNode)) -> Result<(), Rejection> {
    let mut node = tx.get::<v1::PlanNode>("n").cloned().expect("node");
    edit(&mut node);
    tx.put(node);
    Ok(())
}

#[tokio::test]
async fn run_ready_on_a_lane_with_work_keeps_its_obligation() {
    for (index, show) in WORK.into_iter().enumerate() {
        let fixture = Fixture::new();
        let body = move |tx: &mut Tx| {
            pair(tx, UnlockOn::CodeReady, API)?;
            publish(tx, 3);
            show(tx)?;
            mark(tx, Some(sha('2')))?;
            finish(tx, "p");
            run_ready(tx)?;
            assert!(tx.internal_ref().nodes["n"].running);
            let owed = speculative(&[("api", 1)], Some(sha('2')));
            assert_eq!(row(tx), owed, "sign {index}");
            Ok(())
        };
        fixture.run(body).await.expect("decide");
    }
}

/// `(marked, done, expected row)` for a lane recorded late on an edge that needs api v1 while v3 is out.
#[tokio::test]
async fn late_recording_follows_the_prerequisite_and_takes_the_minimum_version() {
    let api = [("api", 1)];
    for (marked, done, expected) in [
        (true, false, speculative(&api, None)),
        (true, true, speculative(&api, Some(sha('2')))),
        (false, true, Some(Upstream::AfterDone)),
        (false, false, None),
    ] {
        let fixture = Fixture::new();
        let body = move |tx: &mut Tx| {
            pair(tx, UnlockOn::CodeReady, API)?;
            publish(tx, 3);
            if marked {
                mark(tx, done.then(|| sha('2')))?;
            }
            if done {
                finish(tx, "p");
            }
            record(tx, "n", LaunchKind::Late)?;
            assert_eq!(row(tx), expected, "marked {marked}, done {done}");
            Ok(())
        };
        fixture.run(body).await.expect("decide");
    }
}

#[tokio::test]
async fn absent_prerequisite_needs_no_row_and_a_missing_final_sha_is_refused() {
    let fixture = Fixture::new();
    let body = |tx: &mut Tx| {
        let edge = pair(tx, UnlockOn::CodeReady, "")?;
        mark(tx, None)?;
        finish(tx, "p");
        let refused = record(tx, "n", LaunchKind::Late).expect_err("no final sha");
        assert_eq!(refused.code(), Some(v1::IssueCode::GateBlocked));
        tx.remove::<v1::PlanNode>("p");
        assert!(edge_unlocked(tx.state(), &edge));
        for kind in [LaunchKind::Launch, LaunchKind::Late] {
            record(tx, "n", kind)?;
            assert_eq!(row(tx), None);
        }
        Ok(())
    };
    fixture.run(body).await.expect("decide");
}

fn compact(tx: &mut Tx) -> crate::storage::Decision {
    let revision = tx.get::<v1::PlanNode>("p").expect("node").revision;
    let request = v1::CompactPlanRequest {
        meta: command_meta(v1::Target::default()),
        milestone_id: "m1".into(),
        selection: vec![v1::NodeRevisionPrecondition {
            node_id: "p".into(),
            expected_revision: revision,
        }],
        ..Default::default()
    };
    plan_engine::compact_plan(tx, &request)
}

#[tokio::test]
async fn compaction_waits_for_unfinished_dependents() {
    let fixture = Fixture::new();
    let body = |tx: &mut Tx| {
        let edge = pair(tx, UnlockOn::CodeReady, "")?;
        finish(tx, "p");
        assert_eq!(compaction_blockers(tx.state(), &ids(&["p"])), 0, "unmarked");
        mark(tx, Some(sha('1')))?;
        assert_eq!(compaction_blockers(tx.state(), &ids(&["p"])), 1, "no row");
        let Some(Upstream::Speculative(dep)) = speculative(&[], Some(sha('1'))) else {
            unreachable!()
        };
        let settled = SpeculativeDep {
            state: ReconcileState::Clean,
            ..dep
        };
        store::put_upstream(tx, "n", "p", Upstream::Speculative(settled))?;
        let refused = compact(tx).expect_err("settled but unfinished");
        assert_eq!(refused.code(), Some(v1::IssueCode::GateBlocked));
        assert!(tx.get::<v1::PlanNode>("p").is_some());

        finish(tx, "n");
        compact(tx)?;
        let left = &tx.internal_ref().pipelining;
        assert!(left.nodes.is_empty() && left.upstreams.is_empty());
        let key = ref_id(&edge.r#ref);
        assert_eq!(left.policy(&key), UnlockOn::CodeReady, "the edge survives");
        tx.remove::<v1::Edge>(&key);
        on_compacted(tx, &ids(&["p"]))?;
        assert!(tx.internal_ref().pipelining.is_empty());
        Ok(())
    };
    fixture.run(body).await.expect("decide");
}

/// `n` attested at one tip while `p` holds a path `n` planned; `stale` attests an older evidence revision.
async fn attestation_is_current_after(
    stale: bool,
    change: impl FnOnce(&mut Tx) -> Result<(), Rejection> + Send + 'static,
) -> bool {
    let fixture = Fixture::new();
    let body = move |tx: &mut Tx| {
        pair(tx, UnlockOn::CodeReady, "")?;
        mark(tx, None)?;
        record(tx, "n", LaunchKind::Launch)?;
        tx.internal()
            .node_specs
            .entry("n".into())
            .or_default()
            .planned_owned_files = vec!["src/held.rs".into()];
        let key = plan_engine::lock_key(REPO, "src/held.rs");
        tx.put(v1::FileLock {
            r#ref: Some(tx.make_ref("file_locks", &key, 1)),
            repo_id: REPO.into(),
            canonical_path: "src/held.rs".into(),
            holder_lane_id: "p".into(),
            grant_ref: Some(tx.make_ref("grants", "held", 1)),
            ..Default::default()
        });
        let node = tx.get::<v1::PlanNode>("n").cloned().expect("node");
        tx.internal()
            .nodes
            .entry("n".into())
            .or_default()
            .attestation = Some(Attestation {
            head_sha: sha('3'),
            passed: Some(true),
            evidence_revision: node.evidence_revision + u64::from(stale),
            scope_grant_version: node.ownership_version,
            ..Default::default()
        });
        change(tx)?;
        let after = tx.get::<v1::PlanNode>("n").cloned().expect("node");
        assert!(after.ownership_version > node.ownership_version);
        let held = tx.internal_ref().nodes["n"].attestation.clone();
        let held = held.expect("attestation");
        assert_eq!(held.head_sha, sha('3'));
        Ok(held.evidence_revision == after.evidence_revision
            && held.scope_grant_version == after.ownership_version)
    };
    fixture.run(body).await.expect("decide")
}

/// `p` finishes and releases its grant, so the daemon hands the path to `n`.
fn hand_off(tx: &mut Tx) -> Result<(), Rejection> {
    finish(tx, "p");
    let request = v1::ReleaseFilesRequest {
        grant_ref: Some(tx.make_ref("grants", "held", 1)),
        ..Default::default()
    };
    plan_engine::release_files(tx, &request)?;
    let lock = tx.get::<v1::FileLock>(&plan_engine::lock_key(REPO, "src/held.rs"));
    assert_eq!(lock.expect("lock").holder_lane_id, "n");
    Ok(())
}

#[tokio::test]
async fn daemon_handoff_carries_current_evidence_forward() {
    assert!(attestation_is_current_after(false, hand_off).await);
}

#[tokio::test]
async fn stale_evidence_and_explicit_grants_are_not_carried() {
    assert!(!attestation_is_current_after(true, hand_off).await);
    let grant = |tx: &mut Tx| {
        let request = v1::GrantFilesRequest {
            meta: command_meta(v1::Target {
                node_id: Some("n".into()),
                ..Default::default()
            }),
            repo_id: REPO.into(),
            paths: vec!["src/more.rs".into()],
            ..Default::default()
        };
        plan_engine::grant_files(tx, &request).map(drop)
    };
    assert!(!attestation_is_current_after(false, grant).await);
}

#[path = "adoption_tests.rs"]
mod adoption;
