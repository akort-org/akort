use akort_daemon_authz::authz::{ActorKind, CanonicalRole};
use akort_proto::v1;
use serde_json::{Value, json};

use super::access::open_daemon;
use crate::daemon::{Actor, AkortDaemon};
use crate::fixture::ids;
use crate::mcp::McpError;
use crate::mcp::catalog::{Access, McpTool};
use crate::mcp::tools::handlers::{dispatch_mcp_tool, payload_is_error};
use crate::mcp::tools::{RoleSurface, ToolCallResult, list_tools_for_role};

#[tokio::test]
async fn every_spawn_tool_carries_its_task_text_inline() {
    use super::super::actions::{Prepared, SpawnKind, prepare_spawn};
    let (daemon, dir) = open_daemon("task-ref");
    let owner = Actor::owner();
    let cases = [
        (
            McpTool::SpawnCoordinator,
            json!({ "task": "epic", "systems": ["a", "b", "c"] }),
        ),
        (McpTool::SpawnLead, json!({ "task": "feature" })),
        (
            McpTool::Implement,
            json!({ "owned_files": ["a.rs"], "task": "fix" }),
        ),
        (
            McpTool::Fanout,
            json!({ "recipe": "r", "instances": [{ "file": "a.rs" }] }),
        ),
        (McpTool::Research, json!({ "question": "why" })),
        (McpTool::Spec, json!({ "goal": "design" })),
        (McpTool::RequestSpecReview, json!({ "plan_id": "plan-1" })),
        (
            McpTool::RequestReview,
            json!({ "lane_id": ids::NODE_MAP_VIEW, "head_sha": ids::HEAD_248 }),
        ),
        (McpTool::RunTests, json!({ "commands": ["cargo test"] })),
    ];
    let mut kinds: Vec<_> = cases
        .into_iter()
        .map(|(tool, args)| (SpawnKind::Tool(tool), args))
        .collect();
    kinds.push((
        SpawnKind::Custom,
        json!({ "role_key": "auditor", "task": "audit", "owned_files": ["a.rs"] }),
    ));
    for (kind, mut args) in kinds {
        let map = args.as_object_mut().expect("object");
        map.insert("parent_id".into(), json!(ids::AGENT_COORDINATOR));
        map.insert("mission_id".into(), json!(ids::MISSION_LIVE));
        let Prepared::Ready(request) =
            prepare_spawn(&daemon, &owner, kind, map, &akort_proto::new_request_id())
                .await
                .unwrap_or_else(|err| panic!("{kind:?}: {err}"))
        else {
            panic!("{kind:?} was rejected");
        };
        assert!(request.task_ref.is_none(), "{kind:?}");
        assert!(
            request
                .task_text
                .as_deref()
                .is_some_and(|text| !text.is_empty()),
            "{kind:?}"
        );
        let expected = match kind {
            SpawnKind::Tool(tool) => tool.spawn_action(),
            SpawnKind::Custom => Some(v1::SpawnAction::DelegateCustom),
        };
        assert_eq!(request.action, expected.map(|a| a as i32), "{kind:?}");
    }
    for tool in [McpTool::SpawnLead, McpTool::Research, McpTool::Spec] {
        let args = json!({ "parent_id": ids::AGENT_COORDINATOR });
        let err = dispatch_mcp_tool(&daemon, &owner, tool, Access::Full, &args)
            .await
            .expect_err("missing task");
        assert_eq!(err.code(), "INVALID_ARGUMENT", "{}", tool.name());
    }
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn delegate_custom_routes_through_the_spawn_path_when_mounted() {
    use crate::mcp::auth::{McpTokenAuthority, MintTokenSpec};
    let (daemon, dir) = open_daemon("custom");
    let surface = RoleSurface {
        allowed_builtin_tools: None,
        custom_roles: vec!["auditor".into()],
    };
    let authority = McpTokenAuthority::new().expect("authority");
    let mut actors = Vec::new();
    for (agent, role) in [
        (ids::AGENT_LOCATION_STREAM, "lead"),
        (ids::AGENT_OFFLINE_SUITE, "worker"),
    ] {
        let minted = authority
            .mint_agent_token(
                &daemon,
                MintTokenSpec {
                    agent_id: agent.into(),
                    role_key: role.into(),
                    mission_id: ids::MISSION_LIVE.into(),
                    owner_epoch: 1,
                    pin_generation: daemon
                        .read(|state| state.get::<v1::Pin>(agent).map_or(0, |pin| pin.generation)),
                },
            )
            .await
            .expect("mint");
        actors.push(
            authority
                .verify_agent_token(&daemon, minted.bearer())
                .await
                .expect("verify"),
        );
    }
    async fn call(
        daemon: &AkortDaemon,
        actor: &Actor,
        surface: Option<&RoleSurface>,
        args: Value,
    ) -> Result<ToolCallResult, McpError> {
        let args = args.as_object().expect("object").clone();
        let ActorKind::Agent { role_key, .. } = &actor.kind else {
            unreachable!("agent actors only");
        };
        let role = CanonicalRole::parse(role_key).expect("canonical test actor");
        let agent = surface.map(|surface| (role, surface));
        super::super::dispatch_delegate_custom_call(daemon, actor, agent, args).await
    }
    let valid = json!({ "role_key": "auditor", "task": "audit the lane" });

    let hidden = call(&daemon, &actors[1], Some(&surface), valid.clone())
        .await
        .expect_err("role lacks it");
    assert_eq!(hidden.code(), "NOT_FOUND");
    let unconfigured = call(
        &daemon,
        &actors[0],
        Some(&RoleSurface::default()),
        valid.clone(),
    )
    .await
    .expect_err("no custom roles");
    assert_eq!(unconfigured.code(), "NOT_FOUND");
    let ghost = call(
        &daemon,
        &actors[0],
        Some(&surface),
        json!({ "role_key": "ghost", "task": "t" }),
    )
    .await
    .expect_err("unconfigured role key");
    assert_eq!(ghost.code(), "INVALID_ARGUMENT");
    let no_task = call(
        &daemon,
        &actors[0],
        Some(&surface),
        json!({ "role_key": "auditor" }),
    )
    .await
    .expect_err("task required");
    assert_eq!(no_task.code(), "INVALID_ARGUMENT");

    let owner = Actor::owner();
    let owner_meta = || {
        Some(v1::CommandMeta {
            client_request_id: akort_proto::new_request_id(),
            device_id: owner.device.clone(),
            target: Some(v1::Target {
                environment_id: daemon.environment_id().to_owned(),
                entity_id: Some("auditor".into()),
                ..Default::default()
            }),
            expected_revision: 0,
        })
    };
    let body = br#"{"label":"Auditor"}"#;
    let staged = daemon
        .submit(
            &owner,
            v1::StageBatchRequest {
                meta: owner_meta(),
                batch_id: "custom-auditor".into(),
                purpose: Some(v1::StagePurpose::Config as i32),
                ordinal: 0,
                chunk: body.to_vec(),
                final_chunk: true,
                digest: crate::staging::digest(body),
            },
        )
        .await
        .expect("stage role config");
    let created = daemon
        .submit(
            &owner,
            v1::UpdateRoleRequest {
                meta: owner_meta(),
                config_ref: staged.result,
            },
        )
        .await
        .expect("owner UpdateRole");
    assert_eq!(
        created.phase,
        Some(v1::ReceiptPhase::Completed as i32),
        "{created:?}"
    );

    let spawned = call(&daemon, &actors[0], Some(&surface), valid)
        .await
        .expect("mounted call reaches the service layer");
    assert!(!spawned.is_error, "{:?}", spawned.payload);
    assert_eq!(
        spawned.payload["phase"], "accepted",
        "{:?}",
        spawned.payload
    );
    assert_eq!(spawned.payload["result"]["kind"], "agents");
    let child_id = spawned.payload["result"]["id"]
        .as_str()
        .expect("child agent ref id")
        .to_owned();
    let child_role = daemon.read(|state| {
        state
            .get::<v1::Agent>(&child_id)
            .map(|agent| agent.role_key.clone())
    });
    assert_eq!(child_role.as_deref(), Some("auditor"));

    daemon.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn custom_role_child_can_hold_a_verified_mcp_token() {
    use crate::mcp::auth::{McpTokenAuthority, MintTokenSpec};
    let (daemon, dir) = open_daemon("custom-token");
    daemon
        .host(|tx| {
            crate::storage::set_meta(
                tx.sql,
                &format!(
                    "{}auditor",
                    akort_daemon_mission::harness::ROLE_CONFIG_META_PREFIX
                ),
                "{}",
            )
            .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
            Ok(())
        })
        .await
        .expect("host")
        .expect("configure custom role");
    let authority = McpTokenAuthority::new().expect("authority");
    let mint = |agent_id: String, role_key: &'static str| {
        let daemon = daemon.clone();
        let authority = &authority;
        async move {
            let pin_generation = daemon.read(|state| {
                state
                    .get::<v1::Pin>(&agent_id)
                    .map_or(0, |pin| pin.generation)
            });
            let minted = authority
                .mint_agent_token(
                    &daemon,
                    MintTokenSpec {
                        agent_id,
                        role_key: role_key.into(),
                        mission_id: ids::MISSION_LIVE.into(),
                        owner_epoch: 1,
                        pin_generation,
                    },
                )
                .await?;
            authority.verify_agent_token(&daemon, minted.bearer()).await
        }
    };
    let lead = mint(ids::AGENT_LOCATION_STREAM.into(), "lead")
        .await
        .expect("lead token");
    let surface = RoleSurface {
        allowed_builtin_tools: None,
        custom_roles: vec!["auditor".into()],
    };
    let spawned = super::super::dispatch_delegate_custom_call(
        &daemon,
        &lead,
        Some((CanonicalRole::Lead, &surface)),
        json!({ "role_key": "auditor", "task": "audit the lane" })
            .as_object()
            .expect("object")
            .clone(),
    )
    .await
    .expect("custom spawn");
    let child_id = spawned.payload["result"]["id"]
        .as_str()
        .expect("child agent ref id")
        .to_owned();
    crate::mcp::tools::test_support::install_live_pin(&daemon, &child_id).await;
    let child = mint(child_id.clone(), "auditor")
        .await
        .expect("custom child mints and verifies a token");
    assert!(matches!(
        &child.kind,
        ActorKind::Agent { agent_id, role_key, .. }
            if agent_id == &child_id && role_key == "auditor"
    ));
    let listed = super::super::list_configured_tools_for_actor(&daemon, &child)
        .await
        .expect("custom child lists tools");
    assert_eq!(listed, list_tools_for_role(CanonicalRole::Researcher));
    let implement = super::super::dispatch_builtin_tool(
        &daemon,
        &child,
        "akort.implement",
        json!({ "parent_id": child_id, "owned_files": ["src/a.rs"] }),
    )
    .await
    .expect_err("implement is outside the researcher class");
    assert_eq!(implement.code(), "PERMISSION_DENIED");

    let narrowed = serde_json::json!({ "allowed_builtin_tools": ["plan_read"] }).to_string();
    daemon
        .host(move |tx| {
            crate::storage::set_meta(
                tx.sql,
                &format!(
                    "{}auditor",
                    akort_daemon_mission::harness::ROLE_CONFIG_META_PREFIX
                ),
                &narrowed,
            )
            .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
            Ok(())
        })
        .await
        .expect("host")
        .expect("narrow custom role");
    let allow = vec!["plan_read".to_owned()];
    let expected = super::super::project_tools_for_role(
        CanonicalRole::Researcher,
        &RoleSurface {
            allowed_builtin_tools: Some(allow),
            custom_roles: vec!["auditor".into()],
        },
    );
    let narrowed_list = super::super::list_configured_tools_for_actor(&daemon, &child)
        .await
        .expect("narrowed list");
    assert_eq!(narrowed_list, expected);
    assert!(
        narrowed_list.len() < listed.len(),
        "the allowlist only narrows"
    );

    let ghost = mint(ids::AGENT_OFFLINE_SUITE.into(), "ghost")
        .await
        .expect_err("unconfigured custom key cannot mint");
    assert_eq!(ghost.code(), "INVALID_ARGUMENT");
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn staged_task_is_accepted_by_the_scheduler_for_a_real_spawn() {
    use crate::mcp::auth::{McpTokenAuthority, MintTokenSpec};
    let (daemon, dir) = open_daemon("real-spawn");
    let authority = McpTokenAuthority::new().expect("authority");
    crate::mcp::tools::test_support::install_live_pin(&daemon, ids::AGENT_CLIENT).await;
    let minted = authority
        .mint_agent_token(
            &daemon,
            MintTokenSpec {
                agent_id: ids::AGENT_CLIENT.into(),
                role_key: "lead".into(),
                mission_id: ids::MISSION_LIVE.into(),
                owner_epoch: 1,
                pin_generation: daemon.read(|state| {
                    state
                        .get::<v1::Pin>(ids::AGENT_CLIENT)
                        .map_or(0, |pin| pin.generation)
                }),
            },
        )
        .await
        .expect("mint");
    let lead = authority
        .verify_agent_token(&daemon, minted.bearer())
        .await
        .expect("verify");
    let payload = dispatch_mcp_tool(
        &daemon,
        &lead,
        McpTool::Research,
        Access::Full,
        &json!({
            "question": "what changed in the router?",
            "route_ref": { "kind": "pool", "id": ids::POOL_CLAUDE },
        }),
    )
    .await
    .expect("research spawn");
    assert_eq!(payload["phase"], "accepted", "{payload}");
    assert_eq!(payload["result"]["kind"], "agents", "{payload}");
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn retried_spawn_with_one_client_request_id_replays_one_child_and_one_queue_item() {
    use crate::mcp::auth::{McpTokenAuthority, MintTokenSpec};
    let (daemon, dir) = open_daemon("retry");
    let authority = McpTokenAuthority::new().expect("authority");
    crate::mcp::tools::test_support::install_live_pin(&daemon, ids::AGENT_CLIENT).await;
    let minted = authority
        .mint_agent_token(
            &daemon,
            MintTokenSpec {
                agent_id: ids::AGENT_CLIENT.into(),
                role_key: "lead".into(),
                mission_id: ids::MISSION_LIVE.into(),
                owner_epoch: 1,
                pin_generation: daemon.read(|state| {
                    state
                        .get::<v1::Pin>(ids::AGENT_CLIENT)
                        .map_or(0, |pin| pin.generation)
                }),
            },
        )
        .await
        .expect("mint");
    let lead = authority
        .verify_agent_token(&daemon, minted.bearer())
        .await
        .expect("verify");
    let counts =
        || daemon.read(|state| (state.tables.agents.len(), state.tables.queue_items.len()));
    let before = counts();
    let args = json!({
        "question": "what changed in the router?",
        "route_ref": { "kind": "pool", "id": ids::POOL_CLAUDE },
        "client_request_id": akort_proto::new_request_id(),
    });
    let first = dispatch_mcp_tool(&daemon, &lead, McpTool::Research, Access::Full, &args)
        .await
        .expect("first call");
    let after_first = counts();
    let second = dispatch_mcp_tool(&daemon, &lead, McpTool::Research, Access::Full, &args)
        .await
        .expect("retry");
    assert_eq!(first["phase"], "accepted", "{first}");
    assert_eq!(first, second, "a retry returns the same receipt");
    assert_eq!(after_first.0, before.0 + 1, "one child");
    assert_eq!(after_first.1, before.1 + 1, "one queue item");
    assert_eq!(counts(), after_first, "the retry creates nothing");
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn implement_precheck_rejects_oversized_slices_before_the_service() {
    let (daemon, dir) = open_daemon("slice");
    let lead = Actor::agent(
        "tok-lead",
        ids::AGENT_COORDINATOR,
        "lead",
        ids::MISSION_LIVE,
        1,
        0,
    );
    let call = |n: usize| {
        let paths: Vec<String> = (0..n).map(|i| format!("src/f{i}.rs")).collect();
        json!({ "parent_id": ids::AGENT_COORDINATOR, "owned_files": paths })
    };
    let zero = dispatch_mcp_tool(&daemon, &lead, McpTool::Implement, Access::Full, &call(0))
        .await
        .expect_err("zero files");
    assert_eq!(zero.code(), "INVALID_ARGUMENT");
    let rejected = dispatch_mcp_tool(&daemon, &lead, McpTool::Implement, Access::Full, &call(5))
        .await
        .expect("typed rejection is a payload");
    assert!(payload_is_error(&rejected));
    assert_eq!(rejected["issue"]["code"], "ISSUE_CODE_SLICE_TOO_LARGE");
    assert_eq!(rejected["next_call"], "akort.implement");
    assert_eq!(
        rejected["args"]["owned_files"]
            .as_array()
            .expect("files")
            .len(),
        4
    );
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}
