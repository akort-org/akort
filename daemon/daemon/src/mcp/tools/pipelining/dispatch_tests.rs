//! Sends every recommended call exactly as it was given.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::super::next_step::{RailView, rail};
use super::super::tests::{TempDir, install_live_pin, open_seeded};
use super::super::wave3c::scope::tests::live_agent;
use super::*;
use crate::fixture::ids;
use crate::plan_engine::pipelining::{CodeReady, Upstream, spawn_reconcile_worker, store};
use crate::state::{NodeDesignAdoption, NodeMeta};
use crate::storage::Tx;

const LEAD: &str = "agent-spec-lead";
const P: &str = "spec-p";
const N: &str = "spec-n";

fn git(dir: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .expect("spawn git");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "git {args:?}: {stderr}");
    let stdout = String::from_utf8(output.stdout).expect("utf8");
    stdout.trim().to_owned()
}

fn commit(dir: &Path, name: &str, text: &str) -> String {
    std::fs::write(dir.join(name), text).expect("write");
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", name]);
    git(dir, &["rev-parse", "HEAD"])
}

fn put_node(tx: &mut Tx, id: &str, done: bool, worktree: Option<&Path>) {
    let meta = NodeMeta {
        mission_id: ids::MISSION_LIVE.into(),
        repo_id: "atlas-app".into(),
        done,
        ..Default::default()
    };
    tx.internal().nodes.insert(id.into(), meta);
    tx.put(v1::PlanNode {
        id: id.into(),
        revision: 1,
        kind: Some(v1::PlanNodeKind::Lane as i32),
        owner: LEAD.into(),
        requires_pr: Some(false),
        worktree_ref: worktree.map(|path| v1::Ref {
            kind: "worktree".into(),
            id: path.display().to_string(),
            ..Default::default()
        }),
        ..Default::default()
    });
}

fn put_adoption(tx: &mut Tx, adopted_at: &str) {
    let record = NodeDesignAdoption {
        adopted_at_sha: Some(adopted_at.to_owned()),
        adopted_by: Some(LEAD.into()),
        ..Default::default()
    };
    let adoptions = &mut tx.internal().node_design_adoption;
    adoptions.insert(N.into(), record);
    let owner = tx.internal().missions[ids::MISSION_LIVE].clone();
    let stamp = format!("{}:{}", owner.owner_epoch, owner.owner_environment_id);
    let key = format!("adopt.owner_epoch.{N}");
    let insert = "INSERT INTO meta (key, value) VALUES (?1, ?2)";
    tx.sql().execute(insert, [key, stamp]).expect("stamp");
}

/// A lead whose lane `N` owes the final commit of the marked and finished `P`, in a real repository.
struct Lane {
    _dir: TempDir,
    daemon: Arc<AkortDaemon>,
    lead: Actor,
    tree: PathBuf,
    /// The lane's own commit.
    head: String,
}

impl Drop for Lane {
    fn drop(&mut self) {
        self.daemon.shutdown();
    }
}

impl Lane {
    async fn new(label: &str, adopted: bool) -> Self {
        let dir = TempDir::new(label);
        let main = dir.path().join("repo");
        std::fs::create_dir(&main).expect("repo");
        git(&main, &["init", "-q", "-b", "main"]);
        commit(&main, "base.txt", "base\n");
        git(&main, &["switch", "-q", "-c", "p"]);
        let base_sha = commit(&main, "p.txt", "p\n");
        let tree = dir.path().join("lane");
        let shown = tree.to_str().expect("utf8");
        let add = ["worktree", "add", "-q", "-b", "n", shown, &base_sha];
        git(&main, &add);
        let head = commit(&tree, "n.txt", "n\n");
        let final_sha = commit(&main, "p.txt", "final\n");

        let daemon = open_seeded(&dir);
        let (lane, adopted_at) = (tree.clone(), adopted.then(|| base_sha.clone()));
        let seeded = daemon.host(move |tx| {
            tx.internal()
                .agents
                .entry(LEAD.into())
                .or_default()
                .mission_id = ids::MISSION_LIVE.into();
            tx.put(v1::Agent {
                r#ref: Some(tx.make_ref("agents", LEAD, 1)),
                parent_id: Some(ids::AGENT_COORDINATOR.into()),
                role_key: "lead".into(),
                state: Some(v1::AgentState::Running as i32),
                ..Default::default()
            });
            let bind = "INSERT INTO project_repo_bindings (project_id, repo_root, updated_at)
                        VALUES (?1, ?2, 'now')
                        ON CONFLICT(project_id) DO UPDATE SET repo_root = excluded.repo_root";
            let root = main.display().to_string();
            let bound = [ids::PROJECT_ATLAS, root.as_str()];
            tx.sql().execute(bind, bound).expect("bind");
            put_node(tx, P, true, None);
            put_node(tx, N, false, Some(&lane));
            if let Some(adopted_at) = adopted_at {
                put_adoption(tx, &adopted_at);
            }
            let mark = CodeReady {
                code_ready: true,
                sha: base_sha.clone(),
                branch: Some("p".into()),
                final_sha: Some(final_sha.clone()),
            };
            store::put_mark(tx, P, mark)?;
            let dep = SpeculativeDep {
                base_sha,
                consumed_contracts: Default::default(),
                final_sha: Some(final_sha),
                proof: None,
                bump: None,
                state: ReconcileState::None,
            };
            store::put_upstream(tx, N, P, Upstream::Speculative(dep))
        });
        seeded.await.expect("host").expect("seed");
        install_live_pin(&daemon, LEAD).await;
        let lead = live_agent(&daemon, LEAD, "lead").await;
        Self {
            _dir: dir,
            daemon,
            lead,
            tree,
            head,
        }
    }

    async fn send(&self, tool: McpTool, args: &Value) -> Result<Value, McpError> {
        dispatch_mcp_tool(&self.daemon, &self.lead, tool, Access::Full, args).await
    }

    async fn reconcile(&self) -> Value {
        let args = json!({ "action": "reconcile_upstream", "node_id": N });
        let answered = self.send(McpTool::LaneComplete, &args).await;
        answered.expect("answer")
    }

    fn rail(&self) -> NextStep {
        let view = RailView {
            agent_id: LEAD,
            role: CanonicalRole::Lead,
            allow: None,
            mission_id: ids::MISSION_LIVE,
        };
        let outcome = json!({});
        self.daemon
            .read(|state| rail(state, &view, Some(McpTool::StageUpdate), Ok(&outcome)))
    }

    /// `(head, baseline)` of the one queued verification.
    async fn queued(&self) -> (String, String) {
        let attempt = self.daemon.read(|state| {
            let attempt = state.internal.nodes[N].attestation.clone();
            attempt.expect("an attempt")
        });
        assert_eq!(attempt.passed, None);
        let key = format!("verify:{}", attempt.attempt_id);
        let row = self.daemon.query_ledger(move |sql| {
            let query = "SELECT state FROM outbox WHERE intent_key = ?1";
            Ok(sql.query_row(query, [key], |row| row.get::<_, String>(0))?)
        });
        assert_eq!(row.await.expect("row"), "pending");
        (attempt.head_sha, attempt.baseline_id)
    }
}

#[tokio::test]
async fn the_verification_recommended_after_a_move_is_queued_at_the_moved_tip() {
    for adopted in [false, true] {
        let lane = Lane::new("pipelining-moved", adopted).await;
        let worker = spawn_reconcile_worker(lane.daemon.clone());
        let answer = lane.reconcile().await;
        assert_eq!(answer["reconcile"], "reconciled", "{answer}");
        let tip = git(&lane.tree, &["rev-parse", "HEAD"]);
        assert_ne!(tip, lane.head, "the lane was moved");

        let recommended = &answer["next_step"];
        assert_eq!(recommended["recommended_tool"], McpTool::LaneVerify.name());
        let args = &recommended["recommended_args"];
        assert_eq!(args["head_sha"], tip, "adopted: {adopted}");
        let step = lane.rail();
        assert_eq!(
            step.recommended_tool.as_deref(),
            Some(McpTool::LaneVerify.name()),
            "{step:?}"
        );
        assert_eq!(step.recommended_args.as_ref(), Some(args), "{step:?}");

        let sent = lane.send(McpTool::LaneVerify, args).await;
        let receipt = sent.expect("receipt");
        assert_eq!(receipt["phase"], "accepted", "{receipt}");
        let (head, baseline) = lane.queued().await;
        assert_eq!(head, tip);
        assert_eq!(answer["pipelining"]["verify_baseline"]["sha"], baseline);
        lane.daemon.shutdown();
        worker.await.expect("worker");
    }
}

#[tokio::test]
async fn the_retry_of_an_unfinished_wait_returns_the_original_receipt() {
    let lane = Lane::new("pipelining-retry", false).await;
    let args = json!({
        "action": "reconcile_upstream",
        "node_id": N,
        "expected_revision": 1,
    });
    let request_id = akort_proto::new_request_id();
    let sent = args.as_object().expect("object");
    let limit = Duration::from_millis(50);
    let first = reconcile_within(&lane.daemon, &lane.lead, sent, &request_id, limit).await;
    let (first, _) = first.expect("answer");
    assert_eq!(first["reconcile"], "running", "{first}");
    let mut expected = args.clone();
    expected["client_request_id"] = json!(request_id);
    let retry = &first["next_step"]["recommended_args"];
    assert_eq!(retry, &expected);

    let worker = spawn_reconcile_worker(lane.daemon.clone());
    let second = lane.send(McpTool::LaneComplete, retry).await;
    let second = second.expect("the retry is a replay");
    assert_eq!(second["result"], first["result"]);
    assert_eq!(second["committed_cursor"], first["committed_cursor"]);
    assert_eq!(second["reconcile"], "reconciled", "{second}");
    lane.daemon.shutdown();
    worker.await.expect("worker");
}

#[tokio::test]
async fn a_verification_without_a_selectable_commit_names_the_argument() {
    let lane = Lane::new("pipelining-omitted", false).await;
    let verify = json!({ "action": "verify", "node_id": N });
    let refused = lane.send(McpTool::LaneVerify, &verify).await;
    let refused = refused.expect_err("no head").to_string();
    assert!(refused.contains("head_sha="), "{refused}");
    assert!(!refused.contains("baseline_ref="), "{refused}");

    let second = lane.daemon.host(|tx| {
        let mut rows = tx.internal().pipelining.upstreams[N].clone();
        let row = rows.remove(P).expect("row");
        store::put_upstream(tx, N, "spec-q", row)
    });
    second.await.expect("host").expect("second upstream");
    let mut verify = json!({ "action": "verify", "node_id": N, "head_sha": lane.head });
    let refused = lane.send(McpTool::LaneVerify, &verify).await;
    let error = refused.expect_err("two launch commits, no baseline");
    assert_eq!(error.code(), "INVALID_ARGUMENT");
    let refused = error.to_string();
    assert!(refused.contains("baseline_ref="), "{refused}");
    assert!(!refused.contains("head_sha="), "{refused}");

    verify["baseline_ref"] =
        json!({ "kind": "refs", "id": git(&lane.tree, &["rev-parse", "HEAD~1"]) });
    let accepted = lane.send(McpTool::LaneVerify, &verify).await;
    let accepted = accepted.expect("receipt");
    assert_eq!(accepted["phase"], "accepted", "{accepted}");

    install_live_pin(&lane.daemon, ids::AGENT_CLIENT).await;
    let stranger = live_agent(&lane.daemon, ids::AGENT_CLIENT, "lead").await;
    let bare = json!({ "action": "verify", "node_id": N });
    let tool = McpTool::LaneVerify;
    let denied = dispatch_mcp_tool(&lane.daemon, &stranger, tool, Access::Full, &bare).await;
    let denied = denied.expect_err("not its lane");
    assert_eq!(denied.code(), "PERMISSION_DENIED");
}

#[tokio::test]
async fn only_a_binding_pr_supplies_the_default_head() {
    let lane = Lane::new("pipelining-pr-head", false).await;
    let link = async |required: bool, head: &str| {
        let head = head.to_owned();
        let linked = lane.daemon.host(move |tx| {
            tx.put(v1::PullRequest {
                r#ref: Some(tx.make_ref("prs", "spec-pr", 1)),
                lane_id: N.into(),
                head_sha: head,
                ..Default::default()
            });
            let mut node = tx.get::<v1::PlanNode>(N).expect("node").clone();
            node.requires_pr = Some(required);
            tx.put(node);
            Ok(())
        });
        linked.await.expect("host").expect("link");
    };
    let bare = json!({ "action": "verify", "node_id": N });
    let pr_head = "8".repeat(40);
    for (required, head) in [(false, pr_head.as_str()), (true, "")] {
        link(required, head).await;
        let refused = lane.send(McpTool::LaneVerify, &bare).await;
        let refused = refused.expect_err("no head to pick").to_string();
        assert!(refused.contains("head_sha="), "{required}: {refused}");
    }

    link(false, &pr_head).await;
    let at_tip = json!({ "action": "verify", "node_id": N, "head_sha": lane.head });
    let sent = lane.send(McpTool::LaneVerify, &at_tip).await;
    assert_eq!(sent.expect("receipt")["phase"], "accepted");
    let sent = lane.send(McpTool::LaneVerify, &bare).await;
    assert_eq!(sent.expect("receipt")["phase"], "accepted");
    assert_eq!(lane.queued().await.0, lane.head, "not the linked PR's head");

    link(true, &pr_head).await;
    let sent = lane.send(McpTool::LaneVerify, &bare).await;
    assert_eq!(sent.expect("receipt")["phase"], "accepted");
    assert_eq!(lane.queued().await.0, pr_head);
}
