//! One mission over one real repository, driven through the MCP tools and daemon commands.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use akort_daemon_kernel::clock::ManualClock;
use akort_daemon_kernel::pipelining::{
    NeedsReconcile, Proof, ReconcileState, SpeculativeDep, Upstream,
};
use akort_daemon_kernel::state::{Attestation, MissionMeta};
use akort_daemon_kernel::storage::Tx;
use akort_daemon_mcp::mcp::dispatch_builtin_tool;
use akort_daemon_plan_engine::plan_engine::verify::VerifyConfig;
use akort_daemon_runtime::daemon::AkortDaemon;
use akort_daemon_supervisor::plan_engine::pipelining::worker::{self, StopAt};
use akort_daemon_supervisor::plan_engine::verify;
use akort_daemon_supervisor::plan_engine::verify::worker::AttemptOutcome;
use akort_proto::v1;
use serde_json::{Value, json};

use crate::common::{
    TestDir, assert_accepted, clock, count, meta, node, node_revision, open_plain, owner,
};

pub use super::repo::*;

pub const ENV: &str = akort_daemon_runtime::fixture::ids::ENV_LOCAL;
pub const MISSION: &str = "mission-pipelining";
pub const PROJECT: &str = "project-pipelining";
pub const REPO: &str = "acme/app";
pub const P: &str = "p";
pub const N: &str = "n";
pub const P_FILE: &str = "src/p.txt";
pub const N_FILE: &str = "src/n.txt";
/// Bounds every wait; it elapses only in a test that is about to fail.
const LIMIT: Duration = Duration::from_secs(120);

pub async fn within<T>(work: impl Future<Output = T>) -> T {
    let done = tokio::time::timeout(LIMIT, work).await;
    done.expect("finished within the limit")
}

pub struct Node {
    pub id: &'static str,
    kind: &'static str,
    files: Vec<&'static str>,
}

/// A node that completes through `mark_done`, without a PR.
pub fn seam(id: &'static str, files: &[&'static str]) -> Node {
    Node {
        id,
        kind: "seam",
        files: files.to_vec(),
    }
}

/// A node that completes through its PR and `land_lane`.
pub fn lane(id: &'static str, files: &[&'static str]) -> Node {
    Node {
        kind: "lane",
        ..seam(id, files)
    }
}

pub struct Edge(pub &'static str, pub &'static str, pub Option<&'static str>);

pub fn code_ready(prerequisite: &'static str, dependent: &'static str) -> Edge {
    Edge(prerequisite, dependent, Some("code_ready"))
}

pub fn api(id: &str) -> String {
    format!("{id}-api")
}

pub fn phase(payload: &Value) -> &str {
    payload["phase"].as_str().expect("phase")
}

#[track_caller]
pub fn assert_done(payload: &Value) {
    assert_eq!(phase(payload), "completed", "{payload}");
}

/// The call was refused by a gate whose blocker ref has this kind.
#[track_caller]
pub fn assert_blocked(payload: &Value, kind: &str) {
    assert_eq!(phase(payload), "rejected", "{payload}");
    assert_eq!(payload["issue"]["blockers"]["kind"], kind, "{payload}");
}

pub struct World {
    pub dir: TestDir,
    pub daemon: Arc<AkortDaemon>,
    pub main: PathBuf,
    /// The first commit of `main`.
    pub base: String,
    clock: Arc<ManualClock>,
}

impl Drop for World {
    fn drop(&mut self) {
        self.daemon.shutdown();
    }
}

impl World {
    pub async fn new(name: &str) -> Self {
        let dir = TestDir::new(name);
        let main = dir.path().join("repo");
        std::fs::create_dir_all(&main).expect("repo dir");
        git(&main, &["init", "-q", "-b", "main"]);
        write(&main, ".gitignore", "*.log\n");
        write(&main, "README.md", "app\n");
        git(&main, &["add", "-A"]);
        git(&main, &["commit", "-q", "-m", "base"]);
        let base = git(&main, &["rev-parse", "HEAD"]);
        let clock = clock();
        let world = Self {
            daemon: open_plain(&dir, ENV, clock.clone()),
            dir,
            main,
            base,
            clock,
        };
        world
            .tx(|tx| {
                let meta = MissionMeta {
                    owner_epoch: 1,
                    owner_environment_id: ENV.to_owned(),
                    ..Default::default()
                };
                tx.internal().missions.insert(MISSION.to_owned(), meta);
                tx.put(v1::Mission {
                    r#ref: Some(tx.make_ref("missions", MISSION, 1)),
                    project_id: PROJECT.to_owned(),
                    root_id: "root".to_owned(),
                    title: "Pipelining".to_owned(),
                    owner_epoch: 1,
                    pause_phase: Some(v1::PausePhase::Live as i32),
                    ..Default::default()
                });
            })
            .await;
        world.bind(&world.main).await;
        world
    }

    /// `P -> N` unlocking on code-ready, with P marked at C1 and N launched on a worktree at C1.
    pub async fn stacked(name: &str, n: Node) -> (Self, String) {
        let world = Self::new(name).await;
        world
            .dag(&[seam(P, &[P_FILE]), n], &[code_ready(P, N)])
            .await;
        let c1 = world.open_upstream(P, P_FILE).await;
        world.run_ready(N).await;
        world.start(N, &c1).await;
        (world, c1)
    }

    /// Launches `id` on `main` with one commit to `file` and marks it code-ready there.
    pub async fn open_upstream(&self, id: &str, file: &str) -> String {
        self.run_ready(id).await;
        self.start(id, &self.base.clone()).await;
        let c1 = self.commit(id, &[(file, "one\ntwo\nthree\n")]);
        self.mark(id, &c1).await;
        c1
    }

    /// Ends the daemon and opens the next one on the same state, without its boot pass.
    pub fn restart(&mut self) {
        self.daemon.shutdown();
        self.daemon = open_plain(&self.dir, ENV, self.clock.clone());
    }

    pub async fn tx<R: Send + 'static>(
        &self,
        body: impl FnOnce(&mut Tx) -> R + Send + 'static,
    ) -> R {
        let ran = within(self.daemon.host(move |tx| Ok(body(tx)))).await;
        ran.expect("host").expect("accepted")
    }

    pub async fn bind(&self, repo: &Path) {
        let root = shown(repo).to_owned();
        let sql = "INSERT INTO project_repo_bindings (project_id, repo_root, updated_at)
                   VALUES (?1, ?2, 'now')
                   ON CONFLICT(project_id) DO UPDATE SET repo_root = excluded.repo_root";
        self.tx(move |tx| tx.sql.execute(sql, [PROJECT, &root]).expect("bind"))
            .await;
    }

    pub async fn mcp(&self, tool: &str, args: Value) -> Value {
        let actor = owner();
        let call = dispatch_builtin_tool(&self.daemon, &actor, tool, args);
        within(call).await.expect("tool call").payload
    }

    pub async fn commit_dag(&self, nodes: &[Node], edges: &[Edge]) -> Value {
        let revision = self
            .daemon
            .read(|s| s.internal.missions[MISSION].plan_revision);
        let publishers = nodes.iter().map(|node| node.id);
        let publishers = publishers.filter(|id| edges.iter().any(|edge| edge.0 == *id));
        let edges = edges.iter().map(|Edge(from, to, unlock_on)| {
            let mut edge = json!({
                "prerequisite_id": from, "dependent_id": to,
                "required_output": format!("contract:{}@>=1", api(from)),
            });
            if let Some(unlock_on) = unlock_on {
                edge["unlock_on"] = json!(unlock_on);
            }
            edge
        });
        let args = json!({
            "action": "commit_dag",
            "mission_id": MISSION,
            "repo_id": REPO,
            "expected_revision": revision,
            "nodes": nodes.iter().map(|node| json!({
                "id": node.id, "title": node.id, "kind": node.kind, "owned_files": node.files,
            })).collect::<Vec<_>>(),
            "edges": edges.collect::<Vec<_>>(),
            "contracts": publishers.map(|id| json!({
                "name": api(id), "publisher_node_id": id, "version": 1,
            })).collect::<Vec<_>>(),
        });
        self.mcp("akort.plan_manage", args).await
    }

    /// Commits the plan and gives every node its own idle owner, so that one running lane never holds back another.
    pub async fn dag(&self, nodes: &[Node], edges: &[Edge]) {
        let committed = self.commit_dag(nodes, edges).await;
        assert_eq!(phase(&committed), "accepted", "{committed}");
        for node in nodes {
            let agent = format!("agent-{}", node.id);
            self.idle_agent(&agent, "implementer").await;
            self.edit(node.id, "owner", &agent).await;
        }
    }

    pub async fn edit(&self, id: &str, kind: &str, value: &str) {
        let args = json!({
            "action": "edit_node", "mission_id": MISSION, "node_id": id,
            "expected_revision": node_revision(&self.daemon, id),
            "patch_ref": { "kind": kind, "id": value },
        });
        assert_done(&self.mcp("akort.plan_manage", args).await);
    }

    pub async fn file_grant(&self, mut args: Value) {
        args["repo_id"] = json!(REPO);
        let granted = self.mcp("akort.file_grant", args).await;
        assert_ne!(phase(&granted), "rejected", "{granted}");
    }

    /// Releases every file the plan granted to `id`, which hands them to the lanes waiting for them.
    pub async fn release(&self, id: &str) {
        let grant = json!({ "kind": "grants", "id": format!("commit-dag-{id}") });
        let args = json!({ "action": "release", "node_id": id, "grant_ref": grant });
        self.file_grant(args).await;
    }

    pub async fn run_ready(&self, id: &str) -> Value {
        let args = json!({
            "action": "run_ready", "mission_id": MISSION,
            "selection_ref": { "kind": "plan_nodes", "id": id },
        });
        let ran = self.mcp("akort.plan_manage", args).await;
        assert_eq!(phase(&ran), "accepted", "{ran}");
        assert_eq!(ran["issue"], Value::Null, "a ready node was left: {ran}");
        ran
    }

    pub fn running(&self, id: &str) -> bool {
        self.daemon.read(|s| s.internal.nodes[id].running)
    }

    pub fn is_done(&self, id: &str) -> bool {
        self.daemon.read(|s| s.internal.nodes[id].done)
    }

    pub fn tree(&self, id: &str) -> PathBuf {
        self.dir.path().join(format!("lane {id}"))
    }

    /// Creates branch `id` at `at` in its own worktree and binds the node to it.
    pub async fn start(&self, id: &str, at: &str) {
        let tree = self.tree(id);
        let args = ["worktree", "add", "-q", "-b", id, shown(&tree), at];
        git(&self.main, &args);
        self.edit(id, "worktree", shown(&tree)).await;
    }

    pub fn commit(&self, id: &str, files: &[(&str, &str)]) -> String {
        let tree = self.tree(id);
        for (path, body) in files {
            write(&tree, path, body);
        }
        self.commit_tree(id)
    }

    /// Commits whatever the lane's worktree holds, even nothing.
    pub fn commit_tree(&self, id: &str) -> String {
        self.git(id, &["add", "-A"]);
        self.git(id, &["commit", "-q", "--allow-empty", "-m", "work"]);
        self.tip(id)
    }

    pub fn git(&self, id: &str, args: &[&str]) -> String {
        git(&self.tree(id), args)
    }

    pub fn tip(&self, branch: &str) -> String {
        git(&self.main, &["rev-parse", &format!("refs/heads/{branch}")])
    }

    pub fn contains(&self, tip: &str, ancestor: &str) -> bool {
        let args = ["merge-base", "--is-ancestor", ancestor, tip];
        try_git(&self.main, &args).status.success()
    }

    /// The lane's tip, which must be checked out on its branch without a local change.
    #[track_caller]
    pub fn clean_tip(&self, id: &str) -> String {
        assert_eq!(self.git(id, &["status", "--porcelain"]), "");
        assert_eq!(self.git(id, &["symbolic-ref", "--short", "HEAD"]), id);
        self.tip(id)
    }

    pub async fn try_mark(&self, id: &str, sha: &str) -> Value {
        let args = json!({
            "action": "mark_code_ready", "node_id": id, "head_sha": sha, "branch": id,
        });
        self.mcp("akort.lane_complete", args).await
    }

    pub async fn mark(&self, id: &str, sha: &str) {
        assert_done(&self.try_mark(id, sha).await);
    }

    pub async fn publish(&self, id: &str, current: u64) {
        let args = json!({
            "action": "publish", "node_id": id, "name": api(id), "expected_version": current,
            "signature_ref": { "kind": "contract_signatures", "id": api(id) },
        });
        assert_done(&self.mcp("akort.contract_manage", args).await);
    }

    pub async fn try_verify(&self, id: &str, head: &str, baseline: Option<&str>) -> Value {
        let mut args = json!({ "action": "verify", "node_id": id, "head_sha": head });
        if let Some(baseline) = baseline {
            args["baseline_ref"] = json!({ "kind": "baselines", "id": baseline });
        }
        self.mcp("akort.lane_verify", args).await
    }

    /// Runs one real verification; without a baseline the daemon picks the lane's own.
    pub async fn verify(&self, id: &str, head: &str, baseline: Option<&str>) -> AttemptOutcome {
        let asked = self.try_verify(id, head, baseline).await;
        assert_eq!(phase(&asked), "accepted", "{asked}");
        let config = VerifyConfig::default();
        let run = verify::worker::run_one(&self.daemon, &config, verify::worker::StopAt::Settled);
        let ran = within(run).await.expect("verify").expect("claimed");
        assert_eq!(asked["result"]["id"], ran.attempt_id.as_str());
        ran
    }

    pub async fn approve(&self, id: &str, head: &str) {
        let node = self.node(id);
        let request = v1::ReviewSubmitRequest {
            meta: meta(crate::common::node(id), node.revision),
            reviewed_sha: head.to_owned(),
            review_slot_id: format!("slot-{id}"),
            review_generation: node.review_generation,
            verdict: Some(v1::ReviewVerdict {
                verdict: Some(v1::Verdict::Approve as i32),
                ..Default::default()
            }),
            ..Default::default()
        };
        let submitted = within(self.daemon.submit(&owner(), request)).await;
        assert_accepted(&submitted.expect("review"));
    }

    /// Verifies and approves `head`, and leaves the reconcile runs that this queues undone.
    pub async fn evidence(&self, id: &str, head: &str, baseline: Option<&str>) {
        let ran = self.verify(id, head, baseline).await;
        assert!(ran.passed, "{id}: {ran:?}");
        self.approve(id, head).await;
    }

    pub async fn mark_done(&self, id: &str) -> Value {
        let args = json!({ "action": "mark_done", "node_id": id });
        self.mcp("akort.lane_complete", args).await
    }

    /// Takes a PR-less node without upstreams of its own to done at `head`.
    pub async fn finish(&self, id: &str, head: &str) {
        let base = self.base.clone();
        self.evidence(id, head, Some(&base)).await;
        assert_done(&self.mark_done(id).await);
    }

    /// `reconcile_upstream` up to its durable intent; the run itself is `step` or `drain`.
    pub async fn ask(&self, id: &str) -> String {
        let request = v1::ReconcileUpstreamRequest {
            meta: meta(node(id), 0),
        };
        let asked = within(self.daemon.submit(&owner(), request)).await;
        let asked = asked.expect("reconcile_upstream");
        assert_accepted(&asked);
        asked.result.expect("intent").id
    }

    pub async fn run(&self, stop: StopAt) -> Option<String> {
        let ran = within(worker::run_one(&self.daemon, stop)).await;
        ran.expect("reconcile run")
    }

    /// Runs reconcile intents until none is pending.
    pub async fn drain(&self) {
        while self.run(StopAt::Settled).await.is_some() {}
    }

    pub async fn reconcile(&self, id: &str) {
        self.ask(id).await;
        self.drain().await;
    }

    pub fn reconcile_rows(&self, filter: &str) -> i64 {
        let sql = format!("SELECT COUNT(*) FROM outbox WHERE kind = 'plan_reconcile' AND {filter}");
        count(&self.daemon, &sql)
    }

    pub fn node(&self, id: &str) -> v1::PlanNode {
        self.daemon
            .read(|s| s.get::<v1::PlanNode>(id).cloned().expect("live node"))
    }

    pub fn attestation(&self, id: &str) -> Option<Attestation> {
        self.daemon
            .read(|s| s.internal.nodes[id].attestation.clone())
    }

    pub fn upstream(&self, id: &str, prerequisite: &str) -> Option<Upstream> {
        self.daemon
            .read(|s| s.internal.pipelining.upstream(id, prerequisite).cloned())
    }

    #[track_caller]
    pub fn dep(&self, id: &str, prerequisite: &str) -> SpeculativeDep {
        match self.upstream(id, prerequisite) {
            Some(Upstream::Speculative(dep)) => dep,
            other => panic!("{id} has no speculative dep on {prerequisite}: {other:?}"),
        }
    }

    #[track_caller]
    pub fn refusal(&self, id: &str, prerequisite: &str) -> NeedsReconcile {
        match self.dep(id, prerequisite).state {
            ReconcileState::NeedsReconcile(record) => record,
            state => panic!("expected a refusal, got {state:?}"),
        }
    }

    /// The dep is settled and proven at `tip`, which is where the lane's branch is.
    #[track_caller]
    pub fn assert_reconciled(&self, id: &str, prerequisite: &str, final_sha: &str, tip: &str) {
        let dep = self.dep(id, prerequisite);
        let reconciled = ReconcileState::Reconciled {
            reconciled_sha: tip.to_owned(),
        };
        assert_eq!(dep.state, reconciled);
        assert_eq!(dep.proof, proof(final_sha, tip));
        assert_eq!(self.clean_tip(id), tip);
        assert!(self.contains(tip, final_sha));
    }

    pub async fn inspect(&self, id: &str) -> Value {
        let args = json!({ "action": "lane_inspect", "mission_id": MISSION, "node_id": id });
        self.mcp("akort.plan_manage", args).await
    }

    /// The reason of every blocker `lane_inspect` reports, sorted.
    pub async fn gate(&self, id: &str) -> Vec<String> {
        let inspected = self.inspect(id).await;
        let reasons = inspected["gate"]["blocker_reasons"].as_array();
        let reasons = reasons.unwrap_or_else(|| panic!("no reasons: {inspected}"));
        let text = |reason: &Value| reason.as_str().expect("reason").to_owned();
        let mut reasons: Vec<String> = reasons.iter().map(text).collect();
        reasons.sort();
        reasons
    }
}

pub fn proof(upstream: &str, tip: &str) -> Option<Proof> {
    Some(Proof {
        upstream_sha: upstream.to_owned(),
        tip: tip.to_owned(),
    })
}
