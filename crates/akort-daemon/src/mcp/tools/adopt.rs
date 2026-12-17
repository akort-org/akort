// SPDX-License-Identifier: AGPL-3.0-only
//! Extension point for `akort.plan_manage` action `adopt`; the adopt lane replaces `adopt_agent`.

use super::*;

#[allow(dead_code, reason = "read by the adopt lane")]
pub(super) struct AdoptArgs<'a> {
    pub agent_id: &'a str,
    pub node_id: &'a str,
    pub plan_id: &'a str,
    pub mission_id: Option<&'a str>,
    pub request_id: &'a str,
}

pub(super) async fn dispatch_adopt(
    daemon: &AkortDaemon,
    actor: &Actor,
    args: &Map<String, Value>,
    request_id: &str,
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
        request_id,
    };
    adopt_agent(daemon, actor, adopt).await
}

/// Resolves the agent's workspace and runs `plan_engine::collect_adopt_evidence` under an exclusive worktree fence.
async fn adopt_evidence(
    daemon: &AkortDaemon,
    agent_id: &str,
    node_id: &str,
) -> Result<
    (
        plan_engine::AdoptEvidence,
        plan_engine::AdoptWorkspaceFenceGuard,
    ),
    McpError,
> {
    if daemon.workspaces().is_none() {
        return Err(not_served());
    }
    plan_engine::collect_adopt_evidence(daemon, agent_id, Some(node_id))
        .await
        .map_err(|rejection| McpError::from_issue(rejection.issue()))
}

/// Binds a running agent to a PENDING or READY node through `plan_engine::adopt_agent`; a retry replays without git.
async fn adopt_agent(
    daemon: &AkortDaemon,
    actor: &Actor,
    args: AdoptArgs<'_>,
) -> Result<(Value, bool), McpError> {
    if args
        .mission_id
        .is_some_and(|mission| mission != args.plan_id)
    {
        return Err(McpError::InvalidArgument(
            "mission_id must match plan_id".into(),
        ));
    }
    let (agent_id, node_id, mission_id) = (
        args.agent_id.to_owned(),
        args.node_id.to_owned(),
        args.plan_id.to_owned(),
    );
    let replay = {
        let (actor, agent_id, node_id, mission_id) = (
            actor.clone(),
            agent_id.clone(),
            node_id.clone(),
            mission_id.clone(),
        );
        daemon
            .host(move |tx| {
                plan_engine::replay_adoption(
                    tx,
                    &actor,
                    &plan_engine::AdoptRequest {
                        agent_id: &agent_id,
                        node_id: &node_id,
                        mission_id: &mission_id,
                    },
                )
            })
            .await
            .map_err(McpError::from)?
            .map_err(|rejection| McpError::from_issue(rejection.issue()))?
    };
    let adoption = match replay {
        Some(adoption) => adoption,
        None => match adopt_evidence(daemon, args.agent_id, args.node_id).await {
            Ok((evidence, fence)) => {
                plan_engine::verify_adopt_evidence_off_lock(&evidence, &fence)
                    .await
                    .map_err(|rejection| McpError::from_issue(rejection.issue()))?;
                let actor = actor.clone();
                // Hold `fence` across the entire SQLite writer queue and commit; release only after commit returns.
                daemon
                    .host(move |tx| {
                        use crate::mesh::bundle::EditFence;
                        let _keep_fence = &fence;
                        fence.still_held().map_err(|_| {
                            crate::error::revision_conflict(
                                evidence.observed_node_revision.unwrap_or(0),
                            )
                        })?;
                        plan_engine::adopt_agent(
                            tx,
                            &actor,
                            &plan_engine::AdoptRequest {
                                agent_id: &agent_id,
                                node_id: &node_id,
                                mission_id: &mission_id,
                            },
                            &evidence,
                        )
                    })
                    .await
                    .map_err(McpError::from)?
                    .map_err(|rejection| McpError::from_issue(rejection.issue()))?
            }
            Err(evidence_err) => {
                let actor = actor.clone();
                let final_replay = daemon
                    .host(move |tx| {
                        plan_engine::replay_adoption(
                            tx,
                            &actor,
                            &plan_engine::AdoptRequest {
                                agent_id: &agent_id,
                                node_id: &node_id,
                                mission_id: &mission_id,
                            },
                        )
                    })
                    .await
                    .map_err(McpError::from)?
                    .map_err(|rejection| McpError::from_issue(rejection.issue()))?;
                match final_replay {
                    Some(adoption) => adoption,
                    None => return Err(evidence_err),
                }
            }
        },
    };
    let payload = json!({
        "node_id": adoption.node_id,
        "agent_id": adoption.agent_id,
        "adopted_at_sha": adoption.adopted_at_sha,
        "dirty_snapshot": adoption.dirty_snapshot,
    });
    Ok((payload, false))
}

#[cfg(test)]
mod tests {
    use super::super::handlers::dispatch_tests::open_daemon;
    use super::*;
    use crate::fixture::ids;

    #[tokio::test]
    async fn adopt_fails_closed_without_a_workspace_resolver_and_writes_nothing() {
        let (daemon, dir) = open_daemon("adopt-seam");
        let before = daemon.read(|s| s.get::<v1::PlanNode>(ids::NODE_MAP_VIEW).cloned());
        let args = AdoptArgs {
            agent_id: ids::AGENT_QUALITY,
            node_id: ids::NODE_MAP_VIEW,
            plan_id: ids::MISSION_LIVE,
            mission_id: None,
            request_id: "req-1",
        };
        let error = adopt_agent(&daemon, &Actor::owner(), args)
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
        daemon
            .plan_add_node(
                ids::MISSION_LIVE,
                "atlas-app",
                v1::PlanNode {
                    id: "adopt-replay".into(),
                    kind: Some(v1::PlanNodeKind::Lane as i32),
                    requires_pr: Some(false),
                    ..Default::default()
                },
            )
            .await
            .expect("add node");
        let sha = "b".repeat(40);
        let recorded = sha.clone();
        daemon
            .host(move |tx| {
                plan_engine::adopt_agent(
                    tx,
                    &Actor::owner(),
                    &plan_engine::AdoptRequest {
                        agent_id: ids::AGENT_QUALITY,
                        node_id: "adopt-replay",
                        mission_id: ids::MISSION_LIVE,
                    },
                    &plan_engine::AdoptEvidence {
                        head_sha: recorded,
                        dirty_paths: Vec::new(),
                        workspace_id: Some("atlas-app+atlas-api".into()),
                        workspace_path: None,
                        git_dir: None,
                        snapshot_fingerprint: None,
                        tree_fingerprint: None,
                        observed_node_revision: None,
                        observed_agent_stamp: None,
                        fence_token: None,
                    },
                )
            })
            .await
            .expect("host")
            .expect("adopt");
        let args = AdoptArgs {
            agent_id: ids::AGENT_QUALITY,
            node_id: "adopt-replay",
            plan_id: ids::MISSION_LIVE,
            mission_id: None,
            request_id: "req-2",
        };
        let (payload, _) = adopt_agent(&daemon, &Actor::owner(), args)
            .await
            .expect("replay needs no workspace");
        assert_eq!(payload["adopted_at_sha"], json!(sha));
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn adopt_reads_real_workspace_git_evidence_and_binds_node() {
        let dir = std::env::temp_dir().join(format!("akort-adopt-ws-{}", uuid::Uuid::now_v7()));
        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).expect("repo dir");
        let run_git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@t", "-C"])
                .arg(&repo)
                .args(args)
                .output()
                .expect("git");
            assert!(out.status.success(), "{args:?}: {out:?}");
            String::from_utf8(out.stdout)
                .expect("utf8")
                .trim()
                .to_owned()
        };
        run_git(&["init", "-q", "-b", "main"]);
        std::fs::write(repo.join("README.md"), "hi\n").expect("readme");
        run_git(&["add", "-A"]);
        run_git(&["commit", "-q", "-m", "init"]);
        let head = run_git(&["rev-parse", "HEAD"]);
        std::fs::write(repo.join("notes.txt"), "dirty\n").expect("dirty");

        let resolver = crate::harness::workspace::WorkspaceResolver::new([(
            "atlas-app+atlas-api".to_owned(),
            repo.clone(),
        )])
        .expect("resolver");
        let state_dir = dir.join("state");
        std::fs::create_dir_all(&state_dir).expect("state dir");
        let daemon = AkortDaemon::open(
            crate::DaemonConfig::new(&state_dir)
                .with_atlas_seed()
                .with_workspaces(std::sync::Arc::new(resolver)),
        )
        .expect("open daemon");
        daemon
            .plan_add_node(
                ids::MISSION_LIVE,
                "atlas-app",
                v1::PlanNode {
                    id: "adopt-real-ws".into(),
                    kind: Some(v1::PlanNodeKind::Lane as i32),
                    requires_pr: Some(false),
                    ..Default::default()
                },
            )
            .await
            .expect("add node");
        let args = AdoptArgs {
            agent_id: ids::AGENT_QUALITY,
            node_id: "adopt-real-ws",
            plan_id: ids::MISSION_LIVE,
            mission_id: None,
            request_id: "req-ws",
        };
        let (payload, _) = adopt_agent(&daemon, &Actor::owner(), args)
            .await
            .expect("adopt with workspace");
        assert_eq!(payload["adopted_at_sha"], json!(head));
        assert_eq!(payload["dirty_snapshot"], json!(["notes.txt"]));
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn concurrent_adopt_retry_replays_even_when_git_evidence_fails() {
        let dir = std::env::temp_dir().join(format!("akort-adopt-f456-{}", uuid::Uuid::now_v7()));
        let bad_repo = dir.join("not-a-git-repo");
        std::fs::create_dir_all(&bad_repo).expect("bad repo dir");
        let resolver = crate::harness::workspace::WorkspaceResolver::new([(
            "atlas-app+atlas-api".to_owned(),
            bad_repo,
        )])
        .expect("resolver");
        let state_dir = dir.join("state");
        std::fs::create_dir_all(&state_dir).expect("state dir");
        let daemon = AkortDaemon::open(
            crate::DaemonConfig::new(&state_dir)
                .with_atlas_seed()
                .with_workspaces(std::sync::Arc::new(resolver)),
        )
        .expect("open daemon");
        daemon
            .plan_add_node(
                ids::MISSION_LIVE,
                "atlas-app",
                v1::PlanNode {
                    id: "adopt-f456".into(),
                    kind: Some(v1::PlanNodeKind::Lane as i32),
                    requires_pr: Some(false),
                    ..Default::default()
                },
            )
            .await
            .expect("add node");
        // Without a recorded adoption, non-git workspace fails closed on evidence error.
        let err = adopt_agent(
            &daemon,
            &Actor::owner(),
            AdoptArgs {
                agent_id: ids::AGENT_QUALITY,
                node_id: "adopt-f456",
                plan_id: ids::MISSION_LIVE,
                mission_id: None,
                request_id: "req-f456-1",
            },
        )
        .await
        .expect_err("non-git workspace fails closed");
        assert_eq!(err.code(), "UNSUPPORTED");

        // Once adopted, retry replays cleanly without hitting git failure.
        let sha = "c".repeat(40);
        let recorded = sha.clone();
        daemon
            .host(move |tx| {
                plan_engine::adopt_agent(
                    tx,
                    &Actor::owner(),
                    &plan_engine::AdoptRequest {
                        agent_id: ids::AGENT_QUALITY,
                        node_id: "adopt-f456",
                        mission_id: ids::MISSION_LIVE,
                    },
                    &plan_engine::AdoptEvidence {
                        head_sha: recorded,
                        dirty_paths: Vec::new(),
                        workspace_id: Some("atlas-app+atlas-api".into()),
                        workspace_path: None,
                        git_dir: None,
                        snapshot_fingerprint: None,
                        tree_fingerprint: None,
                        observed_node_revision: None,
                        observed_agent_stamp: None,
                        fence_token: None,
                    },
                )
            })
            .await
            .expect("host")
            .expect("adopt");
        let (payload, _) = adopt_agent(
            &daemon,
            &Actor::owner(),
            AdoptArgs {
                agent_id: ids::AGENT_QUALITY,
                node_id: "adopt-f456",
                plan_id: ids::MISSION_LIVE,
                mission_id: None,
                request_id: "req-f456-2",
            },
        )
        .await
        .expect("retry replays");
        assert_eq!(payload["adopted_at_sha"], json!(sha));
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }
}
