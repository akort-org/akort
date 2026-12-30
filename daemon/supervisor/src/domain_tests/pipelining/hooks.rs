mod baseline;
mod evidence;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use akort_proto::v1;
use akort_proto::v1::IssueCode;

use crate::AkortDaemon;
use crate::daemon::DaemonConfig;
use crate::error::Rejection;
use crate::plan_engine::pipelining::command::TipAdmission;
use crate::plan_engine::pipelining::hooks::*;
use crate::plan_engine::pipelining::test_support::{
    attestation, carry_attestation, locator, on_attested, on_contract_published, on_done,
    remove_nodes, scope_stamp,
};
use crate::plan_engine::pipelining::{
    BumpObservation, CodeReady, ContractBump, ExplicitRequest, Intent, Proof, ReconcileState,
    RepoBinding, SpeculativeDep, Upstream, store,
};
use crate::plan_engine::review_gates;
use crate::plan_engine::test_support::{contract_id, live_node};
use crate::state::Attestation;
use crate::storage::Tx;

const MISSION: &str = "mission-1";
const P: &str = "p";
const N: &str = "n";

struct Fixture {
    dir: PathBuf,
    daemon: Arc<AkortDaemon>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.daemon.shutdown();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Fixture {
    /// `P` marked at C1, and `N` launched on it.
    async fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("akort-hooks-{}", uuid::Uuid::now_v7()));
        let daemon = crate::daemon::test_support::template::open(DaemonConfig::new(&dir))
            .expect("open daemon");
        let fixture = Self { dir, daemon };
        fixture
            .run(|tx| {
                for id in [P, N] {
                    node(tx, MISSION, id)?;
                }
                store::put_mark(tx, P, mark('1'))?;
                put(tx, N, dep())
            })
            .await;
        fixture
    }

    async fn try_run<R: Send + 'static>(
        &self,
        body: impl FnOnce(&mut Tx) -> Result<R, Rejection> + Send + 'static,
    ) -> Result<R, Rejection> {
        self.daemon.host(body).await.expect("host")
    }

    async fn run<R: Send + 'static>(
        &self,
        body: impl FnOnce(&mut Tx) -> Result<R, Rejection> + Send + 'static,
    ) -> R {
        self.try_run(body).await.expect("accepted")
    }

    /// `(target, payload)` of every reconcile intent, oldest first.
    async fn intents(&self) -> Vec<(String, Intent)> {
        let query = |sql: &rusqlite::Connection| {
            let mut stmt = sql.prepare(
                "SELECT target_id, payload FROM outbox WHERE kind = 'plan_reconcile' ORDER BY rowid",
            )?;
            let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
            Ok(rows.collect::<Result<Vec<(String, Vec<u8>)>, _>>()?)
        };
        let rows = self.daemon.query_ledger(query).await.expect("intents");
        rows.into_iter()
            .map(|(target, body)| (target, serde_json::from_slice(&body).expect("intent")))
            .collect()
    }

    fn owed(&self, id: &str) -> SpeculativeDep {
        self.daemon.read(|s| {
            let mut deps = s.internal.pipelining.deps_of(id);
            deps.next().expect("dep").1.clone()
        })
    }

    fn final_sha(&self, id: &str) -> Option<String> {
        self.daemon
            .read(|s| s.internal.pipelining.mark(id)?.final_sha.clone())
    }

    fn node(&self, id: &str) -> v1::PlanNode {
        self.daemon
            .read(|s| s.get::<v1::PlanNode>(id).cloned().expect("node"))
    }

    fn attestation(&self) -> Option<Attestation> {
        self.daemon.read(|s| attestation(s, N).cloned())
    }
}

fn sha(digit: char) -> String {
    digit.to_string().repeat(40)
}

fn node(tx: &mut Tx, mission: &str, id: &str) -> Result<(), Rejection> {
    let node = v1::PlanNode {
        id: id.to_owned(),
        kind: Some(v1::PlanNodeKind::Lane as i32),
        ..Default::default()
    };
    crate::plan_engine::add_node(tx, mission, "repo", node).map(drop)
}

fn mark(digit: char) -> CodeReady {
    CodeReady {
        code_ready: true,
        sha: sha(digit),
        branch: None,
        final_sha: None,
    }
}

/// Launched on C1 = `1…`, proven at tip `2…`.
fn dep() -> SpeculativeDep {
    SpeculativeDep {
        base_sha: sha('1'),
        consumed_contracts: BTreeMap::new(),
        final_sha: None,
        proof: Some(proof('1')),
        bump: None,
        state: ReconcileState::None,
    }
}

fn proof(upstream: char) -> Proof {
    Proof {
        upstream_sha: sha(upstream),
        tip: sha('2'),
    }
}

fn consuming(version: u64) -> SpeculativeDep {
    SpeculativeDep {
        consumed_contracts: BTreeMap::from([("api".to_owned(), version)]),
        ..dep()
    }
}

fn put(tx: &mut Tx, id: &str, dep: SpeculativeDep) -> Result<(), Rejection> {
    store::put_upstream(tx, id, P, Upstream::Speculative(dep))
}

fn attest(tx: &mut Tx, head: char, passed: Option<bool>) {
    attest_node(tx, N, head, passed);
}

fn attest_node(tx: &mut Tx, id: &str, head: char, passed: Option<bool>) {
    let (evidence_revision, scope_grant_version) = scope_stamp(tx.state(), id);
    let attestation = Attestation {
        head_sha: sha(head),
        passed,
        evidence_revision,
        scope_grant_version,
        ..Default::default()
    };
    tx.internal()
        .nodes
        .modify(id, |meta| meta.attestation = Some(attestation));
}

fn publish(tx: &mut Tx, version: u64) {
    let id = contract_id(MISSION, "api");
    tx.put(v1::Contract {
        r#ref: Some(tx.make_ref("contracts", &id, version)),
        name: "api".to_owned(),
        publisher_node_id: P.to_owned(),
        version,
        mission_id: MISSION.to_owned(),
        ..Default::default()
    });
}

#[tokio::test]
async fn an_unchanged_proven_upstream_is_clean_without_an_intent() {
    let f = Fixture::new().await;
    f.run(|tx| {
        attest(tx, '2', Some(true));
        on_done(tx, P, Some(&sha('1')))
    })
    .await;
    let owed = f.owed(N);
    assert_eq!(owed.state, ReconcileState::Clean);
    assert_eq!(owed.final_sha, Some(sha('1')));
    assert_eq!(owed.proof, Some(proof('1')), "the proof is untouched");
    assert!(f.intents().await.is_empty());
    assert!(f.attestation().is_some(), "evidence is kept");
}

#[tokio::test]
async fn a_changed_or_unproven_upstream_waits_and_runs_only_if_a_run_can_help() {
    #[derive(Clone, Copy)]
    enum Started {
        No,
        Attested,
        Marked,
    }
    for (f1, vouching, started, runs) in [
        ('3', Some('1'), Started::No, true),
        ('1', None, Started::No, false),
        ('1', None, Started::Attested, true),
        ('1', None, Started::Marked, true),
        ('1', Some('4'), Started::Attested, true),
    ] {
        let f = Fixture::new().await;
        f.run(move |tx| {
            let proof = vouching.map(proof);
            put(tx, N, SpeculativeDep { proof, ..dep() })?;
            match started {
                Started::No => {}
                Started::Attested => attest(tx, '2', Some(true)),
                Started::Marked => store::put_mark(tx, N, mark('2'))?,
            }
            on_done(tx, P, Some(&sha(f1)))
        })
        .await;
        assert_eq!(f.owed(N).state, ReconcileState::None);
        assert_eq!(f.owed(N).final_sha, Some(sha(f1)));
        let expected = runs.then(|| (N.to_owned(), Intent::default()));
        assert_eq!(f.intents().await, Vec::from_iter(expected));
    }
}

#[tokio::test]
async fn a_live_bump_at_done_keeps_its_observation_and_waits_for_a_run() {
    let f = Fixture::new().await;
    let observed = BumpObservation {
        bumps: vec![ContractBump {
            name: "api".to_owned(),
            consumed: 1,
            published: 2,
        }],
        observed_tip: sha('2'),
    };
    let bump = Some(observed.clone());
    f.run(move |tx| {
        publish(tx, 2);
        let consumed = consuming(1);
        put(tx, N, SpeculativeDep { bump, ..consumed })?;
        on_done(tx, P, Some(&sha('1')))
    })
    .await;
    assert_eq!(f.owed(N).state, ReconcileState::None);
    assert_eq!(f.owed(N).bump, Some(observed));
    assert_eq!(f.intents().await.len(), 1);
}

#[tokio::test]
async fn the_final_sha_is_recorded_once_and_never_missing() {
    let f = Fixture::new().await;
    let missing = f.try_run(|tx| on_done(tx, P, None)).await;
    assert_eq!(
        missing.expect_err("a marked node needs F1").code(),
        Some(IssueCode::GateBlocked)
    );
    assert_eq!(f.owed(N).final_sha, None);

    f.run(|tx| on_done(tx, P, Some(&sha('3')))).await;
    f.run(|tx| on_done(tx, P, Some(&sha('4')))).await;
    assert_eq!(f.final_sha(P), Some(sha('3')));
    assert_eq!(f.owed(N).final_sha, Some(sha('3')));
    assert_eq!(f.intents().await.len(), 1);
}

#[tokio::test]
async fn a_marked_node_without_dependents_still_records_its_final_sha() {
    let f = Fixture::new().await;
    f.run(|tx| {
        store::put_mark(tx, N, mark('2'))?;
        on_done(tx, N, Some(&sha('4')))
    })
    .await;
    assert_eq!(f.final_sha(N), Some(sha('4')));
    assert!(f.intents().await.is_empty());
}

/// Runs the production `mark_done` on a PR-less `P` marked on branch `p` and attested at `3…`.
async fn mark_done(f: &Fixture, admitted: bool) -> Result<(), Rejection> {
    f.try_run(move |tx| {
        tx.put(v1::Mission {
            r#ref: Some(tx.make_ref("missions", MISSION, 1)),
            project_id: "project".to_owned(),
            ..Default::default()
        });
        let bind = "INSERT INTO project_repo_bindings (project_id, repo_root, updated_at)
                    VALUES ('project', '/repo', 'now')";
        tx.sql.execute(bind, []).expect("bind");
        let branch = Some("p".to_owned());
        store::put_mark(
            tx,
            P,
            CodeReady {
                branch,
                ..mark('1')
            },
        )?;
        let mut node = live_node(tx, P)?;
        node.requires_pr = Some(false);
        let request = v1::MarkDoneRequest {
            meta: Some(v1::CommandMeta {
                target: Some(v1::Target {
                    node_id: Some(P.to_owned()),
                    ..Default::default()
                }),
                expected_revision: node.revision,
                ..Default::default()
            }),
            ..Default::default()
        };
        tx.put(node.clone());
        attest_node(tx, P, '3', Some(true));
        let tip = if admitted {
            TipAdmission::Tip {
                repo: RepoBinding::current(tx, P)?.expect("bound repository"),
                locator: locator(tx.state(), &node)?.expect("marked branch"),
                tip: sha('3'),
            }
        } else {
            TipAdmission::NotNeeded
        };
        review_gates::mark_done_admitted(tx, &request, tip).map(drop)
    })
    .await
}

#[tokio::test]
async fn mark_done_records_the_attested_tip_as_the_final_sha() {
    let f = Fixture::new().await;
    mark_done(&f, true).await.expect("done");
    assert_eq!(f.final_sha(P), Some(sha('3')));
    assert_eq!(f.owed(N).final_sha, Some(sha('3')));
    assert_eq!(f.intents().await, [(N.to_owned(), Intent::default())]);
}

#[tokio::test]
async fn mark_done_refuses_a_marked_node_whose_tip_was_not_read() {
    let f = Fixture::new().await;
    let refused = mark_done(&f, false).await;
    assert_eq!(
        refused.expect_err("no F1").code(),
        Some(IssueCode::RevisionConflict)
    );
    assert!(!f.daemon.read(|s| s.internal.nodes[P].done));
}

#[tokio::test]
async fn an_attestation_asks_for_a_run_only_when_a_dep_is_unproven_at_its_head() {
    let f = Fixture::new().await;
    f.run(|tx| {
        attest(tx, '2', Some(true));
        on_attested(tx, N)?;
        attest(tx, '3', Some(false));
        on_attested(tx, N)
    })
    .await;
    assert!(
        f.intents().await.is_empty(),
        "proven and failing lanes need no run"
    );
    f.run(|tx| {
        attest(tx, '3', Some(true));
        on_attested(tx, N)
    })
    .await;
    assert_eq!(f.intents().await, [(N.to_owned(), Intent::default())]);
}

#[tokio::test]
async fn a_publish_reaches_only_unfinished_lanes_of_the_mission_on_a_lower_version() {
    let f = Fixture::new().await;
    f.run(|tx| {
        for (id, mission, version) in [
            ("current", MISSION, 2),
            ("finished", MISSION, 1),
            ("elsewhere", "mission-2", 1),
        ] {
            node(tx, mission, id)?;
            put(tx, id, consuming(version))?;
        }
        tx.internal()
            .nodes
            .modify("finished", |meta| meta.done = true);
        put(tx, N, consuming(1))?;
        publish(tx, 2);
        on_contract_published(tx, MISSION, "other")?;
        on_contract_published(tx, MISSION, "api")
    })
    .await;
    assert_eq!(f.intents().await, [(N.to_owned(), Intent::default())]);
}

#[tokio::test]
async fn an_explicit_request_travels_in_its_intent() {
    let f = Fixture::new().await;
    let request = ExplicitRequest {
        tip: Some(sha('2')),
        bumps: BTreeMap::from([(P.to_owned(), Vec::new())]),
    };
    let explicit = Some(request.clone());
    let (first, second) = f
        .run(move |tx| Ok((enqueue(tx, N, explicit), enqueue(tx, N, None))))
        .await;
    assert!(first.starts_with("reconcile:n:"), "{first}");
    let explicit = Some(request);
    assert_eq!(
        f.intents().await,
        [
            (N.to_owned(), Intent { explicit }),
            (N.to_owned(), Intent::default())
        ]
    );
    let stored = f
        .run(|tx| {
            let sql = "SELECT intent_key FROM outbox WHERE state = 'pending' ORDER BY rowid";
            let mut stmt = tx.sql.prepare(sql).expect("prepare");
            let rows = stmt.query_map([], |row| row.get(0)).expect("query");
            Ok(rows.collect::<Result<Vec<String>, _>>().expect("keys"))
        })
        .await;
    assert_eq!(
        stored,
        [first, second],
        "the returned key is the stored one"
    );
}
