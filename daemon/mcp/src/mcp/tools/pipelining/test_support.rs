//! A lead's lane in a real repository, driven through the MCP tools.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use akort_daemon_plan_engine::plan_engine::pipelining::{CodeReady, Upstream, store};

use super::super::next_step::{RailView, rail};
use super::super::test_support::{TempDir, install_live_pin, live_agent, open_seeded};
use super::*;
use crate::fixture::ids;
use crate::state::{NodeDesignAdoption, NodeMeta};
use crate::storage::Tx;

#[doc(hidden)]
pub async fn reconcile_within(
    daemon: &AkortDaemon,
    actor: &Actor,
    args: &Map<String, Value>,
    request_id: &str,
    limit: Duration,
) -> Result<(Value, bool), McpError> {
    super::reconcile_within(daemon, actor, args, request_id, limit).await
}

pub(crate) const LEAD: &str = "agent-spec-lead";

pub(crate) const P: &str = "spec-p";

#[doc(hidden)]
pub const N: &str = "spec-n";

#[doc(hidden)]
pub fn git(dir: &Path, args: &[&str]) -> String {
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

pub(crate) fn commit(dir: &Path, name: &str, text: &str) -> String {
    std::fs::write(dir.join(name), text).expect("write");
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", name]);
    git(dir, &["rev-parse", "HEAD"])
}

pub(crate) fn put_node(tx: &mut Tx, id: &str, done: bool, worktree: Option<&Path>) {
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

pub(crate) fn put_adoption(tx: &mut Tx, adopted_at: &str) {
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
#[doc(hidden)]
pub struct Lane {
    pub(crate) _dir: TempDir,
    #[doc(hidden)]
    pub daemon: Arc<AkortDaemon>,
    #[doc(hidden)]
    pub lead: Actor,
    #[doc(hidden)]
    pub tree: PathBuf,
    /// The lane's own commit.
    #[doc(hidden)]
    pub head: String,
}

impl Drop for Lane {
    fn drop(&mut self) {
        self.daemon.shutdown();
    }
}

impl Lane {
    #[doc(hidden)]
    pub async fn new(label: &str, adopted: bool) -> Self {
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

    #[doc(hidden)]
    pub async fn send(&self, tool: McpTool, args: &Value) -> Result<Value, McpError> {
        dispatch_mcp_tool(&self.daemon, &self.lead, tool, Access::Full, args).await
    }

    #[doc(hidden)]
    pub async fn reconcile(&self) -> Value {
        let args = json!({ "action": "reconcile_upstream", "node_id": N });
        let answered = self.send(McpTool::LaneComplete, &args).await;
        answered.expect("answer")
    }

    #[doc(hidden)]
    pub fn rail(&self) -> NextStep {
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
    #[doc(hidden)]
    pub async fn queued(&self) -> (String, String) {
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
