// SPDX-License-Identifier: AGPL-3.0-only
//! `akort.plan_manage` action `adopt`: binds a running agent to a plan node.

use super::*;

pub(super) struct AdoptArgs<'a> {
    pub agent_id: &'a str,
    pub node_id: &'a str,
    pub plan_id: &'a str,
    pub mission_id: Option<&'a str>,
}

pub(super) async fn dispatch_adopt(
    daemon: &AkortDaemon,
    actor: &Actor,
    args: &Map<String, Value>,
) -> Result<(Value, bool), McpError> {
    reject_unknown_keys(
        args,
        &[
            "action",
            "agent_id",
            "node_id",
            "plan_id",
            "mission_id",
            "client_request_id",
        ],
    )?;
    let adopt = AdoptArgs {
        agent_id: req_str(args, "agent_id")?,
        node_id: req_str(args, "node_id")?,
        plan_id: req_str(args, "plan_id")?,
        mission_id: opt_str(args, "mission_id")?,
    };
    let request_id = resolve_request_id(args)?;
    adopt_agent(daemon, actor, adopt, &request_id).await
}

/// Submits `AdoptAgent` and answers with the commit that the ledger holds for the node.
async fn adopt_agent(
    daemon: &AkortDaemon,
    actor: &Actor,
    args: AdoptArgs<'_>,
    request_id: &str,
) -> Result<(Value, bool), McpError> {
    if args
        .mission_id
        .is_some_and(|mission| mission != args.plan_id)
    {
        return Err(McpError::InvalidArgument(
            "mission_id must match plan_id".into(),
        ));
    }
    let target = default_target(
        daemon,
        actor,
        Some(args.plan_id),
        Some(args.node_id),
        None,
        None,
        None,
    );
    let request = v1::AdoptAgentRequest {
        meta: build_meta(request_id, actor, target, 0),
        agent_id: args.agent_id.to_owned(),
    };
    let receipt = daemon.submit(actor, request).await?;
    if let Some(issue) = receipt.issue.as_ref() {
        return Err(refusal(issue));
    }
    let node_id = receipt
        .result
        .map(|result| result.id)
        .ok_or_else(|| McpError::Internal("the adoption receipt names no node".into()))?;
    let (adopted_at_sha, revision) = daemon.read(|state| {
        let sha = plan_engine::current_adoption(state, &node_id)
            .filter(|adoption| adoption.adopted_by.as_deref() == Some(args.agent_id))
            .and_then(|adoption| adoption.adopted_at_sha.clone());
        let revision = state
            .get::<v1::PlanNode>(&node_id)
            .map_or(0, |node| node.revision);
        (sha, revision)
    });
    // The adoption ended, or another agent took the node, after this receipt was written.
    let adopted_at_sha = adopted_at_sha
        .ok_or_else(|| McpError::from_issue(crate::error::revision_conflict(revision).issue()))?;
    let payload = json!({
        "node_id": node_id,
        "agent_id": args.agent_id,
        "adopted_at_sha": adopted_at_sha,
    });
    Ok((payload, false))
}

/// How many uncommitted files the message names; the receipt's issue lists more.
const NAMED_FILES: usize = 5;

/// The refusal for uncommitted files names them; every other issue maps as usual.
fn refusal(issue: &v1::Issue) -> McpError {
    let uncommitted = match plan_engine::uncommitted_paths(issue) {
        None => return McpError::from_issue(issue),
        Some(Err(error)) => {
            return McpError::GateBlocked(format!(
                "the agent's folder has uncommitted files, but their list is unreadable: {error}"
            ));
        }
        Some(Ok(uncommitted)) => uncommitted,
    };
    let shown: Vec<String> = uncommitted
        .listed
        .iter()
        .take(NAMED_FILES)
        .map(|path| format!("{path:?}"))
        .collect();
    let count = match uncommitted.total {
        Some(total) => total.to_string(),
        None => "very many".to_owned(),
    };
    let others = uncommitted
        .total
        .map(|total| total.saturating_sub(shown.len() as u64));
    let named = match (shown.is_empty(), others) {
        (true, _) => "their names are not text".to_owned(),
        (false, Some(0)) => shown.join(", "),
        (false, Some(others)) => format!("{} and {others} more", shown.join(", ")),
        (false, None) => format!("{} and more", shown.join(", ")),
    };
    McpError::GateBlocked(format!(
        "the agent's folder has {count} uncommitted file(s): {named}. Commit them, delete them, or add them to .gitignore and commit that; then adopt again with a new client_request_id. If git status does not show one, your own ignore rules hide it"
    ))
}

#[cfg(test)]
mod tests {
    use super::super::handlers::dispatch_tests::open_daemon;
    use super::*;
    use crate::fixture::ids;

    const WORKSPACE: &str = "atlas-app+atlas-api";

    fn args(node_id: &str) -> AdoptArgs<'_> {
        AdoptArgs {
            agent_id: ids::AGENT_QUALITY,
            node_id,
            plan_id: ids::MISSION_LIVE,
            mission_id: None,
        }
    }

    async fn adopt(daemon: &AkortDaemon, args: AdoptArgs<'_>) -> Result<Value, McpError> {
        let request_id = akort_proto::new_request_id();
        let (payload, _) = adopt_agent(daemon, &Actor::owner(), args, &request_id).await?;
        Ok(payload)
    }

    async fn add_lane(daemon: &AkortDaemon, id: &str) {
        let node = v1::PlanNode {
            id: id.into(),
            kind: Some(v1::PlanNodeKind::Lane as i32),
            requires_pr: Some(false),
            ..Default::default()
        };
        daemon
            .plan_add_node(ids::MISSION_LIVE, "atlas-app", node)
            .await
            .expect("add node");
    }

    /// Writes an adoption at `sha` without reading a folder.
    async fn record(daemon: &AkortDaemon, node_id: &str, sha: &str) {
        let (node_id, head_sha) = (node_id.to_owned(), sha.to_owned());
        daemon
            .host(move |tx| {
                plan_engine::adopt_agent(
                    tx,
                    &Actor::owner(),
                    &plan_engine::AdoptRequest {
                        agent_id: ids::AGENT_QUALITY,
                        node_id: &node_id,
                        mission_id: ids::MISSION_LIVE,
                    },
                    &plan_engine::AdoptEvidence {
                        head_sha,
                        workspace_id: Some(WORKSPACE.into()),
                        workspace_path: None,
                        git_dir: None,
                        observed_node_revision: None,
                        observed_agent_stamp: None,
                    },
                )
            })
            .await
            .expect("host")
            .expect("adopt");
    }

    fn temp_dir(label: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("akort-{label}-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(dir.join("repo")).expect("repo dir");
        std::fs::create_dir_all(dir.join("state")).expect("state dir");
        dir
    }

    fn open_with_folder(dir: &std::path::Path) -> std::sync::Arc<AkortDaemon> {
        let resolver = akort_daemon_mission::harness::workspace::WorkspaceResolver::new([(
            WORKSPACE.to_owned(),
            dir.join("repo"),
        )])
        .expect("resolver");
        AkortDaemon::open(
            crate::DaemonConfig::new(dir.join("state"))
                .with_atlas_seed()
                .with_workspaces(std::sync::Arc::new(resolver)),
        )
        .expect("open daemon")
    }

    fn git(repo: &std::path::Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t", "-C"])
            .arg(repo)
            .args(args)
            .output()
            .expect("git");
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout)
            .expect("utf8")
            .trim()
            .to_owned()
    }

    #[tokio::test]
    async fn adopt_fails_closed_without_a_workspace_resolver_and_writes_nothing() {
        let (daemon, dir) = open_daemon("adopt-seam");
        let before = daemon.read(|s| s.get::<v1::PlanNode>(ids::NODE_MAP_VIEW).cloned());
        let error = adopt(&daemon, args(ids::NODE_MAP_VIEW))
            .await
            .expect_err("no resolver");
        assert_eq!(error.code(), "UNSUPPORTED");
        let after = daemon.read(|s| s.get::<v1::PlanNode>(ids::NODE_MAP_VIEW).cloned());
        assert_eq!(before, after);
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn an_adopt_retry_replays_the_recorded_adoption_without_git() {
        let (daemon, dir) = open_daemon("adopt-replay");
        add_lane(&daemon, "adopt-replay").await;
        let sha = "b".repeat(40);
        record(&daemon, "adopt-replay", &sha).await;
        let payload = adopt(&daemon, args("adopt-replay"))
            .await
            .expect("replay needs no workspace");
        assert_eq!(payload["adopted_at_sha"], json!(sha));
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_plan_of_another_mission_is_refused() {
        let (daemon, dir) = open_daemon("adopt-foreign-plan");
        add_lane(&daemon, "foreign-plan").await;
        let mismatch = AdoptArgs {
            mission_id: Some("mission-other"),
            ..args("foreign-plan")
        };
        let error = adopt(&daemon, mismatch).await.expect_err("two missions");
        assert_eq!(error.code(), "INVALID_ARGUMENT");

        record(&daemon, "foreign-plan", &"b".repeat(40)).await;
        let foreign = AdoptArgs {
            plan_id: "mission-other",
            ..args("foreign-plan")
        };
        let error = adopt(&daemon, foreign)
            .await
            .expect_err("the node is in another mission, even for a replay");
        assert_eq!(error.code(), "NOT_FOUND");
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn mcp_answers_with_the_stored_sha() {
        let dir = temp_dir("adopt-mcp-sha");
        let repo = dir.join("repo");
        git(&repo, &["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("README.md"), "hi\n").expect("readme");
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "-m", "init"]);
        let head = git(&repo, &["rev-parse", "HEAD"]);
        let daemon = open_with_folder(&dir);
        add_lane(&daemon, "mcp-sha").await;

        std::fs::write(repo.join("notes.txt"), "not committed\n").expect("untracked");
        let error = adopt(&daemon, args("mcp-sha"))
            .await
            .expect_err("uncommitted file");
        assert_eq!(error.code(), "GATE_BLOCKED");
        let said = error.to_string();
        assert!(
            said.contains("1 uncommitted file(s): \"notes.txt\". Commit"),
            "{said}"
        );
        assert!(said.contains(".gitignore and commit that"), "{said}");
        std::fs::remove_file(repo.join("notes.txt")).expect("remove");

        let expected = json!({
            "node_id": "mcp-sha",
            "agent_id": ids::AGENT_QUALITY,
            "adopted_at_sha": head,
        });
        let payload = adopt(&daemon, args("mcp-sha")).await.expect("adopt");
        assert_eq!(payload, expected);
        let stored = daemon.read(|s| {
            plan_engine::current_adoption(s, "mcp-sha").and_then(|a| a.adopted_at_sha.clone())
        });
        assert_eq!(stored.as_deref(), Some(head.as_str()));

        git(&repo, &["commit", "-q", "--allow-empty", "-m", "later"]);
        let payload = adopt(&daemon, args("mcp-sha")).await.expect("replay");
        assert_eq!(payload, expected, "a later commit is not the adopted one");
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_refusal_names_five_files_and_counts_the_rest() {
        let refused = |files: usize, is_cut: bool| {
            let status: String = (0..files).map(|n| format!("?? f{n}\0")).collect();
            let rejection = plan_engine::refuse_uncommitted(status.as_bytes(), is_cut);
            refusal(rejection.expect_err("uncommitted").issue()).to_string()
        };
        let many = refused(7, false);
        assert!(many.contains("has 7 uncommitted file(s)"), "{many}");
        assert!(many.contains("\"f4\" and 2 more"), "{many}");
        assert!(refused(7, true).contains("\"f4\" and more"));
    }

    #[tokio::test]
    async fn a_receipt_whose_adoption_ended_is_a_revision_conflict() {
        let (daemon, dir) = open_daemon("adopt-ended");
        add_lane(&daemon, "ended").await;
        record(&daemon, "ended", &"b".repeat(40)).await;
        let (owner, request_id) = (Actor::owner(), akort_proto::new_request_id());
        adopt_agent(&daemon, &owner, args("ended"), &request_id)
            .await
            .expect("replay");
        daemon
            .host(|tx| {
                let mut node = tx.get::<v1::PlanNode>("ended").cloned().expect("node");
                node.owner = ids::AGENT_CLIENT.into();
                tx.put(node);
                Ok(())
            })
            .await
            .expect("host")
            .expect("reassign");
        let error = adopt_agent(&daemon, &owner, args("ended"), &request_id)
            .await
            .expect_err("the same receipt, but the node has another owner");
        assert_eq!(error.code(), "REVISION_CONFLICT");
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn concurrent_adopt_retry_replays_even_when_git_evidence_fails() {
        let dir = temp_dir("adopt-not-git");
        let daemon = open_with_folder(&dir);
        add_lane(&daemon, "not-git").await;
        let error = adopt(&daemon, args("not-git"))
            .await
            .expect_err("a folder without git fails closed");
        assert_eq!(error.code(), "UNSUPPORTED");

        let sha = "c".repeat(40);
        record(&daemon, "not-git", &sha).await;
        let payload = adopt(&daemon, args("not-git"))
            .await
            .expect("retry replays");
        assert_eq!(payload["adopted_at_sha"], json!(sha));
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }
}
