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

/// Evidence seam: resolves the agent's workspace and runs `plan_engine::read_adopt_evidence` before the tx.
fn adopt_evidence(
    _daemon: &AkortDaemon,
    _agent_id: &str,
) -> Result<plan_engine::AdoptEvidence, McpError> {
    Err(not_served())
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
        None => {
            let evidence = adopt_evidence(daemon, args.agent_id)?;
            let actor = actor.clone();
            daemon
                .host(move |tx| {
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
}
