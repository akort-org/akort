use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use akort_proto::v1;

use super::super::git::test_support::Repo;
use super::super::{
    CodeReady, ExplicitRequest, Move, NeedsReconcile, Proof, ReconcileBaseline, ReconcileReason,
    ReconcileState, SpeculativeDep, Upstream, hooks, store,
};
use super::*;
use crate::daemon::DaemonConfig;
use crate::plan_engine::live_node;
use crate::state::{Attestation, NodeDesignAdoption};

mod bumps;
mod crash;
mod evidence;
mod foreign;
mod histories;
mod ledger;
mod overtaken;
mod requests;
mod wakes;

const MISSION: &str = "mission-1";
const P: &str = "p";
const N: &str = "n";
const ADOPTER: &str = "adopter";
/// Bounds every wait; it only ever elapses when a test is about to fail.
const LIMIT: Duration = Duration::from_secs(90);

async fn within<T>(work: impl Future<Output = T>) -> T {
    let done = tokio::time::timeout(LIMIT, work).await;
    done.expect("finished within the limit")
}

/// `P` marked at C1 and finished at F1; `N` launched on C1, with evidence at its only commit C2.
struct Lane {
    repo: Repo,
    daemon: Arc<AkortDaemon>,
    upstream: PathBuf,
    tree: PathBuf,
    c1: String,
    c2: String,
    f1: String,
}

impl Drop for Lane {
    fn drop(&mut self) {
        self.daemon.shutdown();
    }
}

fn open(repo: &Repo) -> Arc<AkortDaemon> {
    crate::daemon::test_support::template::open(DaemonConfig::new(repo.dir().join("state")))
        .expect("open daemon")
}

fn node(tx: &mut Tx, id: &str) -> Result<(), Rejection> {
    let node = v1::PlanNode {
        id: id.to_owned(),
        kind: Some(v1::PlanNodeKind::Lane as i32),
        ..Default::default()
    };
    crate::plan_engine::add_node(tx, MISSION, "repo", node).map(drop)
}

fn bind(tx: &Tx, repo_root: &Path) {
    let sql = "INSERT INTO project_repo_bindings (project_id, repo_root, updated_at)
               VALUES ('project', ?1, 'now')
               ON CONFLICT(project_id) DO UPDATE SET repo_root = excluded.repo_root";
    let root = repo_root.to_str().expect("utf8");
    tx.sql().execute(sql, [root]).expect("bind");
}

fn worktree_ref(path: &Path) -> Option<v1::Ref> {
    Some(v1::Ref {
        kind: "worktree".to_owned(),
        id: path.to_str().expect("utf8").to_owned(),
        ..Default::default()
    })
}

/// A passing attestation and an approval at `head`, after three review rounds.
fn approve(tx: &mut Tx, head: &str) -> Result<(), Rejection> {
    approve_against(tx, head, "")
}

/// `approve`, verified against `baseline`.
fn approve_against(tx: &mut Tx, head: &str, baseline: &str) -> Result<(), Rejection> {
    let mut node = live_node(tx, N)?;
    let attestation = Attestation {
        baseline_id: baseline.to_owned(),
        head_sha: head.to_owned(),
        passed: Some(true),
        evidence_revision: node.evidence_revision,
        ..Default::default()
    };
    tx.internal().nodes.modify(N, |meta| {
        meta.attestation = Some(attestation);
        meta.review_rounds = 3;
    });
    node.verdict = Some(v1::Verdict::Approve as i32);
    node.reviewed_sha = Some(head.to_owned());
    tx.put(node);
    Ok(())
}

/// A live adoption of the lane at `sha`, as `AdoptAgent` records it.
fn adopt(tx: &mut Tx, sha: &str) -> Result<(), Rejection> {
    let mut own = live_node(tx, N)?;
    own.owner = ADOPTER.to_owned();
    tx.put(own);
    let record = NodeDesignAdoption {
        adopted_at_sha: Some(sha.to_owned()),
        adopted_by: Some(ADOPTER.to_owned()),
        ..Default::default()
    };
    let adoptions = &mut tx.internal().node_design_adoption;
    adoptions.insert(N.to_owned(), record);
    let stamp = "INSERT INTO meta (key, value) VALUES ('adopt.owner_epoch.n', '0:')";
    tx.sql().execute(stamp, []).expect("stamp");
    Ok(())
}

async fn claimed(lane: &Lane) -> Arc<Claim> {
    Arc::new(lane.tx(claim::next).await.expect("claimed"))
}

/// Claims and plans a move, and returns what is needed to carry it out.
async fn planned(lane: &Lane) -> (String, Arc<Claim>, RepoGit, Move) {
    let key = lane.ask(None).await;
    let claim = claimed(lane).await;
    let draft = within(plan::draft(&lane.daemon, &claim.seen.facts)).await;
    match draft.expect("draft").confirm(&lane.daemon, &claim).await {
        Next::Move { git, record } => (key, claim, git, record),
        _ => panic!("expected a move"),
    }
}

impl Lane {
    /// `n.txt` is the lane's own file; `finals` is what P commits after its mark, nothing for `F1 == C1`.
    async fn with(own: &[(&str, &str)], finals: &[(&str, &str)]) -> Self {
        let repo = Repo::new();
        let upstream = repo.worktree(P);
        let c1 = repo.commit(&upstream, &[("p.txt", "p\n"), (".gitignore", "*.log\n")]);
        let tree = repo.dir().join("lane n");
        let shown = tree.to_str().expect("utf8");
        let args = ["worktree", "add", "-q", "-b", N, shown, &c1];
        repo.git(repo.main(), &args);
        let c2 = repo.commit(&tree, own);
        let f1 = if finals.is_empty() {
            c1.clone()
        } else {
            repo.commit(&upstream, finals)
        };
        let lane = Self {
            daemon: open(&repo),
            repo,
            upstream,
            tree,
            c1,
            c2,
            f1,
        };
        let (root, tree) = (lane.repo.main().to_owned(), lane.tree.clone());
        let (c1, c2, f1) = (lane.c1.clone(), lane.c2.clone(), lane.f1.clone());
        lane.tx(move |tx| {
            tx.put(v1::Mission {
                r#ref: Some(tx.make_ref("missions", MISSION, 1)),
                project_id: "project".to_owned(),
                ..Default::default()
            });
            bind(tx, &root);
            node(tx, P)?;
            node(tx, N)?;
            let mut own = live_node(tx, N)?;
            own.worktree_ref = worktree_ref(&tree);
            tx.put(own);
            tx.internal().nodes.modify(P, |meta| meta.done = true);
            let mark = CodeReady {
                code_ready: true,
                sha: c1.clone(),
                branch: Some(P.to_owned()),
                final_sha: Some(f1.clone()),
            };
            store::put_mark(tx, P, mark)?;
            let dep = SpeculativeDep {
                proof: Some(Proof {
                    upstream_sha: c1.clone(),
                    tip: c2.clone(),
                }),
                ..dep(&c1, Some(&f1))
            };
            store::put_upstream(tx, N, P, Upstream::Speculative(dep))?;
            approve(tx, &c2)
        })
        .await;
        lane
    }

    /// F1 changes a file the lane never touched.
    async fn disjoint() -> Self {
        Self::with(&[("n.txt", "n\n")], &[("p.txt", "final\n")]).await
    }

    async fn tx<R: Send + 'static>(
        &self,
        body: impl FnOnce(&mut Tx) -> Result<R, Rejection> + Send + 'static,
    ) -> R {
        write(&self.daemon, body).await.expect("accepted")
    }

    /// Queues a run and returns its key.
    async fn ask(&self, explicit: Option<ExplicitRequest>) -> String {
        self.tx(|tx| Ok(hooks::enqueue(tx, N, explicit))).await
    }

    async fn run(&self, stop: StopAt) -> Option<String> {
        within(run_one(&self.daemon, stop)).await.expect("run")
    }

    /// Runs until nothing is pending; the limit covers all runs together.
    async fn drain(&self) {
        within(async { while self.run(StopAt::Settled).await.is_some() {} }).await;
    }

    /// Ends the daemon process and starts the next one, without its boot pass.
    fn restart(&mut self) {
        self.daemon.shutdown();
        self.daemon = open(&self.repo);
    }

    async fn recover(&self) {
        within(recover(&self.daemon)).await.expect("recover");
    }

    fn dep(&self, id: &str) -> SpeculativeDep {
        let found = self
            .daemon
            .read(|s| s.internal.pipelining.upstream(N, id).cloned());
        match found {
            Some(Upstream::Speculative(dep)) => dep,
            other => panic!("no speculative dep on {id}: {other:?}"),
        }
    }

    fn refusal(&self) -> NeedsReconcile {
        match self.dep(P).state {
            ReconcileState::NeedsReconcile(record) => record,
            state => panic!("expected a refusal, got {state:?}"),
        }
    }

    fn node(&self) -> v1::PlanNode {
        self.daemon
            .read(|s| s.get::<v1::PlanNode>(N).cloned().expect("node"))
    }

    fn attested(&self) -> Option<String> {
        self.daemon.read(|s| {
            let attestation = s.internal.nodes[N].attestation.as_ref();
            attestation.map(|a| a.head_sha.clone())
        })
    }

    fn open_move(&self) -> Option<Move> {
        self.daemon
            .read(|s| s.internal.pipelining.moves.get(N).cloned())
    }

    fn baseline(&self) -> Option<ReconcileBaseline> {
        self.daemon
            .read(|s| s.internal.pipelining.baselines.get(N).cloned())
    }

    /// `(state, claim_generation)` of one intent.
    async fn row(&self, key: &str) -> (String, i64) {
        let key = key.to_owned();
        let query = "SELECT state, claim_generation FROM outbox WHERE intent_key = ?1";
        let read = move |sql: &rusqlite::Connection| {
            Ok(sql.query_row(query, [key], |row| Ok((row.get(0)?, row.get(1)?)))?)
        };
        self.daemon.query_ledger(read).await.expect("row")
    }

    fn git(&self, args: &[&str]) -> String {
        self.repo.git(&self.tree, args)
    }

    /// The lane's branch tip, which must be a clean checkout on branch `n`.
    fn clean_tip(&self) -> String {
        assert_eq!(self.clean_tip_of(&self.tree), self.repo.tip(N));
        self.repo.tip(N)
    }

    /// HEAD of `checkout`, which must be a clean checkout on branch `n`.
    fn clean_tip_of(&self, checkout: &Path) -> String {
        let git = |args: &[&str]| self.repo.git(checkout, args);
        assert_eq!(git(&["status", "--porcelain"]), "");
        assert_eq!(git(&["symbolic-ref", "--short", "HEAD"]), N);
        git(&["rev-parse", "HEAD"])
    }

    /// A reset of the lane's checkout, for a hook that outlives this borrow.
    fn resetting_to(&self, commit: &str) -> impl FnOnce() + Send + 'static {
        let (tree, commit) = (self.tree.clone(), commit.to_owned());
        move || {
            let mut git = std::process::Command::new("timeout");
            git.args(["30", "git", "-C"]).arg(tree);
            let reset = git.args(["reset", "-q", "--hard", &commit]).status();
            assert!(reset.expect("run git").success());
        }
    }

    fn merges(&self) -> usize {
        self.git(&["rev-list", "--merges", N]).lines().count()
    }

    /// Asserts the one merge of C2 and F1, settled, with every trace of older evidence gone.
    fn assert_merged_once(&self) -> String {
        let tip = self.clean_tip();
        let parents = self.git(&["show", "-s", "--format=%P", &tip]);
        assert_eq!(parents, format!("{} {}", self.c2, self.f1));
        assert_eq!(self.merges(), 1);
        self.assert_settled_at(&tip);
        assert_eq!(self.attested(), None);
        let node = self.node();
        assert_eq!((node.verdict, node.reviewed_sha), (None, None));
        tip
    }

    fn assert_settled_at(&self, tip: &str) {
        let dep = self.dep(P);
        let reconciled = ReconcileState::Reconciled {
            reconciled_sha: tip.to_owned(),
        };
        assert_eq!(dep.state, reconciled);
        assert_eq!(dep.proof, proof(&self.f1, tip));
        assert_eq!(self.open_move(), None);
    }

    /// Nothing of the first run was written: branch, evidence and dep are as they were.
    fn assert_untouched(&self) {
        assert_eq!(self.clean_tip(), self.c2);
        assert_eq!(self.dep(P).state, ReconcileState::None);
        assert_eq!(self.attested(), Some(self.c2.clone()));
        assert_eq!(self.node().reviewed_sha, Some(self.c2.clone()));
        assert_eq!((self.open_move(), self.baseline()), (None, None));
    }
}

fn dep(base_sha: &str, final_sha: Option<&str>) -> SpeculativeDep {
    SpeculativeDep {
        base_sha: base_sha.to_owned(),
        consumed_contracts: BTreeMap::new(),
        final_sha: final_sha.map(str::to_owned),
        proof: None,
        bump: None,
        state: ReconcileState::None,
    }
}

fn proof(upstream: &str, tip: &str) -> Option<Proof> {
    Some(Proof {
        upstream_sha: upstream.to_owned(),
        tip: tip.to_owned(),
    })
}

#[tokio::test]
async fn a_disjoint_final_moves_the_lane_once() {
    let lane = Lane::disjoint().await;
    let before = lane.node();
    let key = lane.ask(None).await;
    assert_eq!(lane.run(StopAt::Settled).await, Some(key.clone()));

    let tip = lane.assert_merged_once();
    assert_eq!(lane.row(&key).await, ("done".to_owned(), 1));
    let node = lane.node();
    assert!(node.revision > before.revision, "watchers see the change");
    assert!(node.review_generation > before.review_generation);
    let rounds = lane.daemon.read(|s| s.internal.nodes[N].review_rounds);
    assert_eq!(rounds, 1, "one free review round is left");
    let baseline = ReconcileBaseline {
        sha: lane.f1.clone(),
        conflicts: Vec::new(),
    };
    assert_eq!(lane.baseline(), Some(baseline));

    assert_eq!(lane.run(StopAt::Settled).await, None);
    lane.ask(None).await;
    lane.drain().await;
    assert_eq!(lane.assert_merged_once(), tip, "a second run moves nothing");
}

#[tokio::test]
async fn a_conflict_leaves_the_lane_alone_and_a_manual_merge_settles_it() {
    let lane = Lane::with(&[("p.txt", "lane\n")], &[("p.txt", "final\n")]).await;
    lane.ask(None).await;
    lane.drain().await;
    assert_eq!(lane.clean_tip(), lane.c2);
    let record = lane.refusal();
    assert_eq!(record.reason, ReconcileReason::Conflict);
    assert_eq!(record.paths, ["p.txt"]);
    assert_eq!(lane.attested(), Some(lane.c2.clone()), "nothing moved");

    lane.git(&["merge", "-q", "-X", "ours", "-m", "by hand", &lane.f1]);
    let tip = lane.clean_tip();
    lane.ask(None).await;
    lane.drain().await;
    assert_eq!(lane.clean_tip(), tip);
    lane.assert_settled_at(&tip);
    assert_eq!(lane.attested(), None, "it was at another commit");
}

#[tokio::test]
async fn an_ignored_file_in_the_way_is_named_and_kept() {
    let lane = Lane::with(&[("n.txt", "n\n")], &[("p.txt", "final\n")]).await;
    std::fs::write(lane.upstream.join("out.log"), "theirs\n").expect("write");
    lane.repo.git(&lane.upstream, &["add", "-f", "out.log"]);
    let f1 = lane.repo.commit(&lane.upstream, &[]);
    let c1 = lane.c1.clone();
    lane.tx(move |tx| store::put_upstream(tx, N, P, Upstream::Speculative(dep(&c1, Some(&f1)))))
        .await;
    std::fs::write(lane.tree.join("out.log"), "mine\n").expect("write");
    let key = lane.ask(None).await;
    lane.drain().await;

    assert_eq!(lane.clean_tip(), lane.c2);
    let record = lane.refusal();
    assert_eq!(record.reason, ReconcileReason::WorktreeCollision);
    assert_eq!(record.paths, ["out.log"]);
    let kept = std::fs::read_to_string(lane.tree.join("out.log")).expect("read");
    assert_eq!(kept, "mine\n");
    assert_eq!(lane.open_move(), None);
    assert_eq!(lane.attested(), Some(lane.c2.clone()));
    assert_eq!(lane.row(&key).await.0, "done", "no blind retry");
}
