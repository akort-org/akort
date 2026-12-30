use super::test_support::*;
use std::sync::Arc;

use super::*;
use crate::fixture::ids;
use crate::mcp::auth::{McpTokenAuthority, MintTokenSpec};

fn find<'a>(tools: &'a [ToolDefinition], name: &str) -> &'a ToolDefinition {
    tools
        .iter()
        .find(|t| t.name == name)
        .unwrap_or_else(|| panic!("{name} not mounted"))
}

fn names(tools: &[ToolDefinition]) -> Vec<&str> {
    tools.iter().map(|t| t.name.as_str()).collect()
}

fn enum_of(tool: &ToolDefinition, key: &str) -> Vec<String> {
    tool.input_schema["properties"][key]["enum"]
        .as_array()
        .unwrap_or_else(|| panic!("{} has no {key} enum", tool.name))
        .iter()
        .map(|v| v.as_str().expect("enum string").to_owned())
        .collect()
}

#[test]
fn eleven_role_tool_counts_budgets_and_determinism_match_doc_07() {
    let expected = [
        (CanonicalRole::Root, 23usize, MAX_COORDINATOR_SCHEMA_TOKENS),
        (
            CanonicalRole::SubCoordinator,
            22,
            MAX_COORDINATOR_SCHEMA_TOKENS,
        ),
        (CanonicalRole::Lead, 27, MAX_COORDINATOR_SCHEMA_TOKENS),
        (CanonicalRole::Implementer, 11, MAX_WORKER_SCHEMA_TOKENS),
        (
            CanonicalRole::HighReasoningImplementer,
            11,
            MAX_WORKER_SCHEMA_TOKENS,
        ),
        (CanonicalRole::Fanout, 11, MAX_WORKER_SCHEMA_TOKENS),
        (CanonicalRole::Researcher, 8, MAX_WORKER_SCHEMA_TOKENS),
        (CanonicalRole::Reviewer, 12, MAX_WORKER_SCHEMA_TOKENS),
        (CanonicalRole::SpecReviewer, 9, MAX_WORKER_SCHEMA_TOKENS),
        (CanonicalRole::Tester, 11, MAX_WORKER_SCHEMA_TOKENS),
        (CanonicalRole::Watcher, 7, MAX_WORKER_SCHEMA_TOKENS),
    ];
    assert_eq!(expected.map(|(role, ..)| role), CanonicalRole::ALL);
    assert_eq!(MAX_COORDINATOR_SCHEMA_TOKENS, 2_800);
    assert_eq!(MAX_WORKER_SCHEMA_TOKENS, 1_500);
    for (role, count, max_tokens) in expected {
        let tools_first = list_tools_for_role(role);
        let tools_second = list_tools_for_role(role);
        assert_eq!(
            tools_first.len(),
            count,
            "role {} tool count mismatch",
            role.as_str()
        );
        assert_eq!(
            serde_json::to_string(&tools_first).expect("json 1"),
            serde_json::to_string(&tools_second).expect("json 2"),
            "role {} schemas must be byte-identical across turns",
            role.as_str()
        );
        let tokens = estimate_schema_tokens(&tools_first);
        if matches!(
            role,
            CanonicalRole::Root | CanonicalRole::SubCoordinator | CanonicalRole::Lead
        ) {
            println!("F183 {} schema tokens = {tokens}", role.as_str());
        }
        assert!(
            tokens <= max_tokens,
            "role {} schema tokens {tokens} exceeded cap {max_tokens}",
            role.as_str()
        );
        if matches!(
            role,
            CanonicalRole::Root | CanonicalRole::SubCoordinator | CanonicalRole::Lead
        ) {
            assert!(
                tokens <= 2_750,
                "role {} schema tokens {tokens} exceeded F183 cap 2750",
                role.as_str()
            );
        }
        let catalog_names: Vec<_> = catalog::tools_for_role(role)
            .iter()
            .map(|(tool, _)| tool.name())
            .collect();
        assert_eq!(names(&tools_first), catalog_names);
    }

    let hidden = |role| list_tools_for_role(role);
    for role in [CanonicalRole::Root, CanonicalRole::SubCoordinator] {
        let listed = names(&hidden(role)).join(",");
        for absent in [
            "implement",
            "fanout",
            "request_review",
            "run_tests",
            "file_grant",
            "lease_manage",
            "lane_verify",
        ] {
            assert!(
                !listed.contains(&format!("akort.{absent}")),
                "{} lists {absent}",
                role.as_str()
            );
        }
    }
    for role in [CanonicalRole::SubCoordinator, CanonicalRole::Lead] {
        assert!(!names(&hidden(role)).contains(&"akort.spawn_coordinator"));
    }
    assert!(!names(&hidden(CanonicalRole::Lead)).contains(&"akort.spawn_lead"));
    assert!(names(&hidden(CanonicalRole::Root)).contains(&"akort.spawn_coordinator"));

    let custom = RoleSurface {
        allowed_builtin_tools: None,
        custom_roles: vec!["auditor".into()],
    };
    for role in CanonicalRole::ALL {
        let base = list_tools_for_role(role);
        assert!(!names(&base).contains(&DELEGATE_CUSTOM_TOOL_NAME));
        let shown = project_tools_for_role(role, &custom);
        let mounted = catalog::delegate_custom_mounted(role, true);
        assert_eq!(
            shown.len(),
            base.len() + usize::from(mounted),
            "{}",
            role.as_str()
        );
        assert_eq!(names(&shown).contains(&DELEGATE_CUSTOM_TOOL_NAME), mounted);
        assert_eq!(shown[..base.len()], base[..]);
    }
}

#[test]
fn spawn_tools_expose_typed_arguments() {
    let tools = list_tools_for_role(CanonicalRole::Lead);
    let root = list_tools_for_role(CanonicalRole::Root);
    let props = |tool: &ToolDefinition| tool.input_schema["properties"].clone();
    let required = |tool: &ToolDefinition| tool.input_schema["required"].clone();

    let implement = find(&tools, "akort.implement");
    assert_eq!(required(implement), json!(["owned_files", "task"]));
    assert_eq!(props(implement)["owned_files"]["minItems"], json!(1));
    assert_eq!(props(implement)["owned_files"]["maxItems"], json!(4));
    assert_eq!(props(implement)["hard"]["type"], json!("boolean"));
    assert_eq!(props(implement)["wave_id"]["type"], json!("string"));
    assert_eq!(
        required(find(&tools, "akort.fanout")),
        json!(["recipe", "instances"])
    );
    assert_eq!(
        props(find(&tools, "akort.fanout"))["wave_id"]["type"],
        json!("string")
    );
    assert_eq!(
        required(find(&tools, "akort.research")),
        json!(["question"])
    );
    assert_eq!(required(find(&tools, "akort.spec")), json!(["goal"]));
    assert_eq!(
        required(find(&tools, "akort.request_spec_review")),
        json!(["plan_id"])
    );
    assert_eq!(
        required(find(&tools, "akort.request_review")),
        json!(["lane_id", "head_sha"])
    );
    let run_tests = find(&tools, "akort.run_tests");
    assert_eq!(required(run_tests), json!(["commands", "targets"]));
    assert!(props(run_tests).get("worktree_path").is_some());
    assert_eq!(required(find(&root, "akort.spawn_lead")), json!(["task"]));
    assert_eq!(
        props(find(&root, "akort.spawn_lead"))["wave_id"]["type"],
        json!("string")
    );
    let sub = list_tools_for_role(CanonicalRole::SubCoordinator);
    let sub_spawn_lead = find(&sub, "akort.spawn_lead");
    assert_eq!(required(sub_spawn_lead), json!(["task"]));
    assert_eq!(props(sub_spawn_lead)["wave_id"]["type"], json!("string"));
    let coordinator = find(&root, "akort.spawn_coordinator");
    assert_eq!(required(coordinator), json!(["task", "systems"]));
    assert_eq!(props(coordinator)["systems"]["minItems"], json!(3));
}

#[test]
fn merged_tool_action_enums_narrow_by_access() {
    let lead = list_tools_for_role(CanonicalRole::Lead);
    let sub = list_tools_for_role(CanonicalRole::SubCoordinator);
    let root = list_tools_for_role(CanonicalRole::Root);
    let implementer = list_tools_for_role(CanonicalRole::Implementer);

    let plan = |tools: &[ToolDefinition]| enum_of(find(tools, "akort.plan_manage"), "action");
    let root_plan = plan(&root);
    assert!(root_plan.contains(&"lane_inspect".into()));
    assert!(root_plan.contains(&"review_delta".into()));
    assert!(root_plan.contains(&"compact_plan".into()));
    assert!(root_plan.contains(&"validate".into()));
    let lead_plan = plan(&lead);
    assert!(lead_plan.contains(&"edit_node".into()) && lead_plan.contains(&"lane_inspect".into()));
    assert!(lead_plan.contains(&"validate".into()));
    assert!(!lead_plan.contains(&"compact_plan".into()));
    let sub_plan = plan(&sub);
    assert!(sub_plan.contains(&"validate".into()));
    assert_eq!(lead_plan, sub_plan);
    let worker_plan = plan(&implementer);
    assert!(worker_plan.contains(&"lane_inspect".into()));
    assert!(worker_plan.contains(&"validate".into()));
    assert!(worker_plan.iter().all(|a| a.starts_with("list_")
        || a.starts_with("get_")
        || a == "lane_inspect"
        || a == "validate"));

    assert_eq!(
        enum_of(find(&implementer, "akort.docs"), "action"),
        ["index", "for_files", "search", "read"]
    );
    assert_eq!(
        enum_of(find(&lead, "akort.docs"), "action"),
        [
            "index",
            "for_files",
            "search",
            "read",
            "upsert",
            "mark_verified",
            "list_stale",
            "rebuild_index"
        ]
    );
    assert_eq!(
        enum_of(find(&lead, "akort.scope_manage"), "action"),
        ["get", "update", "check_criteria"]
    );
    let reviewer = list_tools_for_role(CanonicalRole::Reviewer);
    assert_eq!(
        enum_of(find(&reviewer, "akort.scope_manage"), "action"),
        ["get", "check_criteria"]
    );
    assert_eq!(
        enum_of(find(&reviewer, "akort.lane_verify"), "action"),
        ["get_attestation"]
    );
    assert_eq!(
        enum_of(find(&reviewer, "akort.finding_manage"), "action"),
        ["update"]
    );
    assert_eq!(
        enum_of(find(&implementer, "akort.contract_manage"), "action"),
        ["list"]
    );
    assert!(!enum_of(find(&lead, "akort.agent_control"), "action").contains(&"stop_all".into()));
    assert!(enum_of(find(&root, "akort.agent_control"), "action").contains(&"stop_all".into()));
}

#[test]
fn advertised_actions_are_never_denied_by_the_handler_table() {
    for role in CanonicalRole::ALL {
        for &(tool, access) in catalog::tools_for_role(role) {
            let Some(advertised) = schema::allowed_actions(tool, access) else {
                continue;
            };
            let Some(table) = handlers::tool_actions(tool) else {
                continue;
            };
            for action in advertised {
                let Some(spec) = table.iter().find(|spec| spec.name == *action) else {
                    panic!("{} advertises unknown action {action:?}", tool.name());
                };
                let denied = match access {
                    Access::ReadOnly | Access::ReadOnlyGrantable => spec.mutating,
                    other => spec.full_only && other != Access::Full,
                };
                assert!(
                    !denied,
                    "{} {action} advertised to {}",
                    tool.name(),
                    role.as_str()
                );
            }
        }
    }
}

#[test]
fn update_role_allowlist_only_narrows() {
    let allow = |entries: &[&str]| RoleSurface {
        allowed_builtin_tools: Some(entries.iter().map(|e| (*e).to_owned()).collect()),
        custom_roles: Vec::new(),
    };
    let base = list_tools_for_role(CanonicalRole::Implementer);
    let narrowed = project_tools_for_role(
        CanonicalRole::Implementer,
        &allow(&["stage_update", "plan_read"]),
    );
    assert_eq!(
        names(&narrowed),
        ["akort.stage_update", "akort.plan_manage"]
    );
    assert_eq!(narrowed[0], base[0]);
    let by_tool_name = project_tools_for_role(
        CanonicalRole::Implementer,
        &allow(&["plan_manage", "akort.plan_manage"]),
    );
    assert!(
        by_tool_name.is_empty(),
        "allowlists hold capability names only"
    );

    let by_capability = project_tools_for_role(CanonicalRole::Implementer, &allow(&["plan_read"]));
    assert_eq!(names(&by_capability), ["akort.plan_manage"]);

    let widen = project_tools_for_role(
        CanonicalRole::Implementer,
        &allow(&["spawn_lead", "implement", "file_grant", "stage_update"]),
    );
    assert_eq!(names(&widen), ["akort.stage_update"]);
    assert!(project_tools_for_role(CanonicalRole::Implementer, &allow(&[])).is_empty());

    let mut custom = allow(&["stage_update"]);
    custom.custom_roles = vec!["auditor".into()];
    let lead = project_tools_for_role(CanonicalRole::Lead, &custom);
    assert_eq!(names(&lead), ["akort.stage_update"]);
    custom.allowed_builtin_tools = Some(vec!["delegate".into()]);
    let lead = project_tools_for_role(CanonicalRole::Lead, &custom);
    assert!(names(&lead).contains(&DELEGATE_CUSTOM_TOOL_NAME));
    assert!(!names(&lead).contains(&"akort.stage_update"));
}

#[test]
fn browser_tool_schema_lists_every_tool_and_mounts_on_expected_roles() {
    let lead = list_tools_for_role(CanonicalRole::Lead);
    let browser = find(&lead, "akort.browser");
    let tool_names = enum_of(browser, "tool");
    let expected = [
        "tabs_context",
        "tabs_create",
        "navigate",
        "resize_window",
        "read_page",
        "find",
        "get_page_text",
        "screenshot",
        "computer",
        "form_input",
        "javascript_tool",
        "upload_image",
        "read_console_messages",
        "read_network_requests",
        "clip_capture",
        "gif_capture",
        "list_bindings",
    ];
    assert_eq!(tool_names, expected);
    assert!(browser.description.contains("read_network_requests"));
    assert!(browser.description.contains("auth"));
    assert!(browser.description.contains("cookies"));
    for role in [
        CanonicalRole::Root,
        CanonicalRole::SubCoordinator,
        CanonicalRole::Lead,
        CanonicalRole::Implementer,
        CanonicalRole::HighReasoningImplementer,
        CanonicalRole::Researcher,
        CanonicalRole::Reviewer,
        CanonicalRole::Tester,
    ] {
        let tools = list_tools_for_role(role);
        assert!(
            names(&tools).contains(&"akort.browser"),
            "{} lacks akort.browser",
            role.as_str()
        );
    }
    for role in [
        CanonicalRole::Fanout,
        CanonicalRole::SpecReviewer,
        CanonicalRole::Watcher,
    ] {
        let tools = list_tools_for_role(role);
        assert!(
            !names(&tools).contains(&"akort.browser"),
            "{} unexpectedly lists akort.browser",
            role.as_str()
        );
    }
    assert_eq!(
        catalog::tool_access(CanonicalRole::Root, McpTool::Browser),
        Some(Access::Full)
    );
    assert_eq!(
        catalog::tool_access(CanonicalRole::Reviewer, McpTool::Browser),
        Some(Access::ReadOnly)
    );
    assert_eq!(
        catalog::tool_access(CanonicalRole::Researcher, McpTool::Browser),
        Some(Access::ReadOnly)
    );
    assert_eq!(
        catalog::tool_access(CanonicalRole::Fanout, McpTool::Browser),
        None
    );
}

#[tokio::test]
async fn browser_read_only_access_rejects_mutating_tools_only() {
    let dir = TempDir::new("browser-ro");
    let daemon = open_seeded(&dir);
    let actor = Actor::owner();
    for tool in [
        "tabs_create",
        "navigate",
        "resize_window",
        "computer",
        "form_input",
        "javascript_tool",
        "upload_image",
    ] {
        let denied = dispatch_mcp_tool(
            &daemon,
            &actor,
            McpTool::Browser,
            Access::ReadOnly,
            &json!({ "tool": tool, "binding": {} }),
        )
        .await
        .expect_err("read-only denies mutating browser tools");
        assert_eq!(denied.code(), "PERMISSION_DENIED", "{tool}");
    }
    for tool in [
        "list_bindings",
        "tabs_context",
        "read_page",
        "find",
        "get_page_text",
        "screenshot",
        "read_console_messages",
        "read_network_requests",
        "clip_capture",
        "gif_capture",
    ] {
        let outcome = dispatch_mcp_tool(
            &daemon,
            &actor,
            McpTool::Browser,
            Access::ReadOnly,
            &json!({ "tool": tool, "binding": {} }),
        )
        .await;
        if let Err(err) = outcome {
            assert_ne!(err.code(), "PERMISSION_DENIED", "{tool}: {err}");
        }
    }
    for tool in [
        "tabs_create",
        "navigate",
        "resize_window",
        "computer",
        "form_input",
        "javascript_tool",
        "upload_image",
    ] {
        let outcome = dispatch_mcp_tool(
            &daemon,
            &actor,
            McpTool::Browser,
            Access::Full,
            &json!({ "tool": tool, "binding": {} }),
        )
        .await;
        if let Err(err) = outcome {
            assert_ne!(err.code(), "PERMISSION_DENIED", "{tool}: {err}");
        }
    }
    daemon.shutdown();
}

#[test]
fn scope_and_docs_schemas_are_frozen_even_while_handlers_are_unsupported() {
    let lead = list_tools_for_role(CanonicalRole::Lead);
    let scope = find(&lead, "akort.scope_manage");
    assert_eq!(
        enum_of(scope, "action"),
        ["get", "update", "check_criteria"]
    );
    let scope_props = &scope.input_schema["properties"];
    for key in [
        "objective",
        "in_scope",
        "non_goals",
        "locked_decisions",
        "invariants",
        "acceptance_criteria",
    ] {
        assert!(scope_props.get(key).is_some(), "scope_manage lacks {key}");
    }
    let docs = find(&lead, "akort.docs");
    for key in [
        "kind",
        "paths",
        "query",
        "limit",
        "id",
        "section",
        "owns_paths",
    ] {
        assert!(
            docs.input_schema["properties"].get(key).is_some(),
            "docs lacks {key}"
        );
    }
}

#[test]
fn review_submit_schema_requires_structured_verdict_and_findings() {
    let reviewer_tools = list_tools_for_role(CanonicalRole::Reviewer);
    let review = reviewer_tools
        .iter()
        .find(|t| t.name == "akort.review_submit")
        .expect("reviewer has review_submit");
    assert_eq!(review.input_schema["additionalProperties"], json!(false));
    let required = review.input_schema["required"]
        .as_array()
        .expect("required array");
    assert!(required.contains(&json!("verdict")));
    assert!(required.contains(&json!("reviewed_sha")));
    assert!(required.contains(&json!("review_slot_id")));
    assert!(required.contains(&json!("review_generation")));
    assert!(required.contains(&json!("review_round")));
    assert_eq!(
        review.input_schema["properties"]["verdict"]["enum"],
        json!(["approve", "request_changes", "reject"])
    );
    let blocking_req = review.input_schema["properties"]["blocking_findings"]["items"]["required"]
        .as_array()
        .expect("blocking required");
    assert!(blocking_req.contains(&json!("severity")));
    assert!(blocking_req.contains(&json!("summary")));
    assert!(blocking_req.contains(&json!("affected_node_id")));
}

#[test]
fn review_submit_and_subtree_schemas_carry_wave3c_fields() {
    let review_tools = list_tools_for_role(CanonicalRole::Reviewer);
    let review = review_tools
        .iter()
        .find(|t| t.name == "akort.review_submit")
        .expect("reviewer has review_submit");
    for list in ["blocking_findings", "follow_ups"] {
        let props = &review.input_schema["properties"][list]["items"]["properties"];
        assert_eq!(
            props["code_kind"]["enum"],
            json!([
                "production",
                "test_harness",
                "tooling",
                "local_cache_sidecar"
            ])
        );
        assert_eq!(props["anchors"]["maxItems"], json!(8));
        assert_eq!(props["silent_false_pass"]["type"], json!("boolean"));
    }
    let subtree = list_tools_for_role(CanonicalRole::Lead)
        .into_iter()
        .find(|t| t.name == "akort.subtree_read")
        .expect("lead has subtree_read");
    assert!(
        subtree.input_schema["properties"]["action"]["enum"]
            .as_array()
            .expect("enum")
            .contains(&json!("list_waves"))
    );
}

#[tokio::test]
async fn dispatch_enforces_role_scope_request_id_and_service_authz() {
    let dir = TempDir::new("dispatch");
    let daemon = open_seeded(&dir);
    let authority = McpTokenAuthority::new().expect("authority");

    let worker_tok = authority
        .mint_agent_token(
            &daemon,
            MintTokenSpec {
                agent_id: "agent-w001".into(),
                role_key: "implementer".into(),
                mission_id: ids::MISSION_LIVE.into(),
                owner_epoch: 1,
                pin_generation: 1,
            },
        )
        .await
        .expect("mint worker");
    let worker = authority
        .verify_agent_token(&daemon, worker_tok.bearer())
        .await
        .expect("verify worker");

    let denied = dispatch_builtin_tool(
        &daemon,
        &worker,
        "akort.plan_manage",
        json!({ "action": "compact_plan", "milestone_id": "m1" }),
    )
    .await
    .expect_err("implementer cannot compact the plan");
    assert_eq!(denied.code(), "PERMISSION_DENIED");

    install_live_pin(&daemon, ids::AGENT_CLIENT).await;
    let lead_tok = authority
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
        .expect("mint lead");
    let lead = authority
        .verify_agent_token(&daemon, lead_tok.bearer())
        .await
        .expect("verify lead");
    for action in ["compact_plan", "review_delta"] {
        let denied = dispatch_builtin_tool(
            &daemon,
            &lead,
            "akort.plan_manage",
            json!({ "action": action, "milestone_id": "m1" }),
        )
        .await
        .expect_err("lead lacks compact capability and has only Subtree access");
        assert_eq!(denied.code(), "PERMISSION_DENIED", "{action}");
        assert!(denied.to_string().contains(action), "{denied}");
    }

    let not_mounted =
        dispatch_builtin_tool(&daemon, &worker, "akort.spawn_lead", json!({ "task": "x" }))
            .await
            .expect_err("implementer has no spawn_lead");
    assert_eq!(not_mounted.code(), "PERMISSION_DENIED");

    let hidden_custom =
        dispatch_builtin_tool(&daemon, &worker, DELEGATE_CUSTOM_TOOL_NAME, json!({}))
            .await
            .expect_err("delegate_custom is not mounted");
    assert_eq!(hidden_custom.code(), "NOT_FOUND");

    let cross_mission = dispatch_builtin_tool(
        &daemon,
        &worker,
        "akort.plan_manage",
        json!({ "action": "list_nodes", "mission_id": ids::MISSION_SEARCH }),
    )
    .await
    .expect_err("cross-mission plan_read denied");
    assert_eq!(cross_mission.code(), "PERMISSION_DENIED");

    let read_res = dispatch_builtin_tool(
        &daemon,
        &worker,
        "akort.plan_manage",
        json!({ "action": "list_nodes" }),
    )
    .await
    .expect("same-mission plan_read succeeds");
    assert!(!read_res.is_error);
    assert!(!read_res.spilled);
    let parsed_id = akort_proto::parse_request_id("client_request_id", &read_res.client_request_id)
        .expect("auto-minted UUIDv7");
    assert_eq!(parsed_id.get_version_num(), 7);
    assert!(
        !read_res.payload["nodes"]
            .as_array()
            .expect("nodes")
            .is_empty()
    );

    let bad_req_id = dispatch_builtin_tool(
        &daemon,
        &worker,
        "akort.plan_manage",
        json!({ "action": "list_nodes", "client_request_id": "not-a-uuidv7" }),
    )
    .await
    .expect_err("non-UUIDv7 client_request_id rejected");
    assert_eq!(bad_req_id.code(), "INVALID_ARGUMENT");

    let lease_res = dispatch_builtin_tool(
        &daemon,
        &worker,
        "akort.lease_manage",
        json!({ "action": "acquire", "resource_key": "compile", "slots": 1 }),
    )
    .await
    .expect("worker acquires own lease");
    assert!(!lease_res.is_error);
    assert_eq!(lease_res.payload["phase"], json!("completed"));

    install_live_pin(&daemon, ids::AGENT_ROUTE_REPLAY).await;
    let reviewer_tok = authority
        .mint_agent_token(
            &daemon,
            MintTokenSpec {
                agent_id: ids::AGENT_ROUTE_REPLAY.into(),
                role_key: "reviewer".into(),
                mission_id: ids::MISSION_LIVE.into(),
                owner_epoch: 1,
                pin_generation: daemon.read(|state| {
                    state
                        .get::<v1::Pin>(ids::AGENT_ROUTE_REPLAY)
                        .map_or(0, |pin| pin.generation)
                }),
            },
        )
        .await
        .expect("mint reviewer");
    let reviewer = authority
        .verify_agent_token(&daemon, reviewer_tok.bearer())
        .await
        .expect("verify reviewer");

    let prose_only = dispatch_builtin_tool(
        &daemon,
        &reviewer,
        "akort.review_submit",
        json!({ "comment": "looks good to me" }),
    )
    .await
    .expect_err("prose-only review_submit must be rejected");
    assert_eq!(prose_only.code(), "INVALID_ARGUMENT");

    let verify_write_denied = dispatch_builtin_tool(
        &daemon,
        &reviewer,
        "akort.lane_verify",
        json!({
            "action": "verify",
            "node_id": ids::NODE_MAP_VIEW,
            "baseline_ref": { "kind": "refs", "id": "main" },
            "head_sha": ids::HEAD_248
        }),
    )
    .await
    .expect_err("reviewer cannot trigger lane_verify mutation");
    assert_eq!(verify_write_denied.code(), "PERMISSION_DENIED");

    let att_read = dispatch_builtin_tool(
        &daemon,
        &reviewer,
        "akort.lane_verify",
        json!({ "action": "get_attestation", "node_id": ids::NODE_MAP_VIEW }),
    )
    .await
    .expect("reviewer can read attestation");
    assert!(!att_read.is_error);

    daemon.shutdown();
}

#[tokio::test]
async fn spill_over_32kib_persists_mission_authored_artifact_and_chunks() {
    let dir = TempDir::new("spill");
    let daemon = open_seeded(&dir);
    let authority = McpTokenAuthority::new().expect("authority");

    let worker_tok = authority
        .mint_agent_token(
            &daemon,
            MintTokenSpec {
                agent_id: "agent-w001".into(),
                role_key: "implementer".into(),
                mission_id: ids::MISSION_LIVE.into(),
                owner_epoch: 1,
                pin_generation: 1,
            },
        )
        .await
        .expect("mint worker");
    let worker = authority
        .verify_agent_token(&daemon, worker_tok.bearer())
        .await
        .expect("verify worker");

    let small_payload = json!({ "data": "x".repeat(1024) });
    let (out_small, art_small) = spill_payload_if_oversized(&daemon, &worker, small_payload)
        .await
        .expect("small payload");
    assert!(art_small.is_none());
    assert!(out_small.get("spilled").is_none());

    let big_str = "α".repeat(20_000);
    let big_payload = json!({ "data": big_str });
    let original_bytes = serde_json::to_string(&big_payload)
        .expect("serialize")
        .len();
    assert!(original_bytes > SPILL_THRESHOLD_BYTES);

    let (envelope, art_ref) = spill_payload_if_oversized(&daemon, &worker, big_payload)
        .await
        .expect("spill oversized");
    let art_ref = art_ref.expect("artifact ref returned");
    assert_eq!(envelope["spilled"], json!(true));
    assert_eq!(envelope["total_bytes"], json!(original_bytes));
    let preview = envelope["preview"].as_str().expect("preview string");
    assert!(preview.len() <= SPILL_PREVIEW_BYTES);
    assert!(!preview.is_empty());

    let same_mission_actor = Actor::agent(
        "tok-lead",
        ids::AGENT_MAP_VIEW,
        "lead",
        ids::MISSION_LIVE,
        1,
        2,
    );
    let other_mission_actor = Actor::agent(
        "tok-other",
        "agent-other",
        "implementer",
        ids::MISSION_SEARCH,
        1,
        0,
    );

    let (artifact_author, reconstructed, can_same, can_other, chunk_same, chunk_other) = daemon
        .read(|state| {
            let artifact = state
                .get::<v1::Artifact>(&art_ref.id)
                .expect("spilled artifact persisted");
            let mut chunks: Vec<&v1::Chunk> = state
                .tables
                .chunks
                .values()
                .filter(|c| ref_id(&c.r#ref).starts_with(&format!("{}/", art_ref.id)))
                .collect();
            chunks.sort_by_key(|c| c.ordinal);
            let mut joined = Vec::new();
            for chunk in &chunks {
                joined.extend_from_slice(&chunk.data);
            }
            let first_chunk = chunks.first().expect("at least one chunk");
            (
                artifact.author_id.clone(),
                joined,
                authz::agent_can_see_artifact(
                    state,
                    &authz::Viewer::canonical(&same_mission_actor),
                    artifact,
                ),
                authz::agent_can_see_artifact(
                    state,
                    &authz::Viewer::canonical(&other_mission_actor),
                    artifact,
                ),
                authz::chunk_readable(
                    state,
                    &authz::Viewer::canonical(&same_mission_actor),
                    first_chunk,
                ),
                authz::chunk_readable(
                    state,
                    &authz::Viewer::canonical(&other_mission_actor),
                    first_chunk,
                ),
            )
        });

    assert_eq!(artifact_author, "agent-w001");
    assert_eq!(reconstructed.len(), original_bytes);
    assert!(can_same);
    assert!(chunk_same);
    assert!(!can_other);
    assert!(!chunk_other);

    daemon.shutdown();
}

struct EchoBrowser;

impl crate::browser::BrowserToolExecutor for EchoBrowser {
    fn execute(&self, call: crate::browser::BrowserToolCall) -> crate::browser::BrowserToolFuture {
        let tool = crate::browser::tool_wire_name(call.tool);
        Box::pin(async move { Ok(json!({ "tool": tool, "arguments": call.arguments })) })
    }
}

async fn insert_binding(daemon: &AkortDaemon, binding_id: &str, actor: &str, tab: &str) {
    let (binding_id, actor, tab) = (binding_id.to_owned(), actor.to_owned(), tab.to_owned());
    daemon
        .host(move |tx| {
            tx.sql
                .execute(
                    "INSERT INTO browser_tab_policies (binding_id, actor, mission_id, profile_id, tab_id, frame_id, document_id, origin, attachment, external_origin_approval, created_at_ms)
                     VALUES (?1, ?2, ?3, 'default', ?4, '0', 'doc', 'https://app.test', 'akort_tab_group', 'not_required', ?5)",
                    rusqlite::params![binding_id, actor, ids::MISSION_LIVE, tab, tx.now.timestamp_millis()],
                )
                .expect("insert binding");
            Ok(())
        })
        .await
        .expect("host")
        .expect("binding");
}

async fn agent_actor_in_mission(
    daemon: &AkortDaemon,
    authority: &McpTokenAuthority,
    agent_id: &str,
    mission_id: &str,
    role_key: &str,
) -> Actor {
    install_live_pin(daemon, agent_id).await;
    let (id, role) = (agent_id.to_owned(), role_key.to_owned());
    daemon
        .host(move |tx| {
            let mut agent = tx.get::<v1::Agent>(&id).cloned().expect("seeded agent");
            agent.role_key = role;
            tx.put(agent);
            Ok(())
        })
        .await
        .expect("host")
        .expect("set canonical role");
    let token = authority
        .mint_agent_token(
            daemon,
            MintTokenSpec {
                agent_id: agent_id.into(),
                role_key: role_key.into(),
                mission_id: mission_id.into(),
                owner_epoch: 1,
                pin_generation: daemon.read(|state| {
                    state
                        .get::<v1::Pin>(agent_id)
                        .map_or(0, |pin| pin.generation)
                }),
            },
        )
        .await
        .expect("mint agent");
    authority
        .verify_agent_token(daemon, token.bearer())
        .await
        .expect("verify agent")
}

pub(super) async fn agent_actor(
    daemon: &AkortDaemon,
    authority: &McpTokenAuthority,
    agent_id: &str,
    role_key: &str,
) -> Actor {
    agent_actor_in_mission(daemon, authority, agent_id, ids::MISSION_LIVE, role_key).await
}

fn browser_call(tool: &str, binding_id: &str, agent: &str, tab: &str) -> Value {
    json!({
        "tool": tool,
        "binding": {
            "binding_id": binding_id, "actor_id": agent, "mission_id": ids::MISSION_LIVE,
            "profile_id": "default", "tab_id": tab, "frame_id": "0", "document_id": "doc",
            "origin": "https://app.test"
        },
        "arguments": { "url": "https://app.test/next", "ref": "q", "text": "1" }
    })
}

#[test]
fn browser_schema_projects_read_only_tools_for_read_only_roles() {
    for role in [CanonicalRole::Researcher, CanonicalRole::Reviewer] {
        let tools = list_tools_for_role(role);
        assert_eq!(
            enum_of(find(&tools, "akort.browser"), "tool"),
            catalog::BROWSER_READ_ONLY_TOOLS,
            "{}",
            role.as_str()
        );
    }
    let lead = list_tools_for_role(CanonicalRole::Lead);
    let browser = find(&lead, "akort.browser");
    assert_eq!(enum_of(browser, "tool").len(), catalog::BROWSER_TOOLS.len());
    for documented in ["list_bindings", "binding", "page_token", "limit"] {
        assert!(browser.description.contains(documented), "{documented}");
    }
}

/// P1 #4: the service boundary enforces role access even when the MCP projection is bypassed.
#[tokio::test]
async fn browser_service_enforces_role_access_for_real_agent_credentials() {
    let dir = TempDir::new("browser-roles");
    let daemon = open_seeded(&dir);
    let _executor = crate::browser::register_browser_executor(&daemon, Arc::new(EchoBrowser));
    let authority = McpTokenAuthority::new().expect("authority");
    let researcher_id = ids::AGENT_ROUTE_REPLAY;
    let watcher_id = ids::AGENT_OFFLINE_SUITE;
    insert_binding(&daemon, "btb-r", researcher_id, "1").await;
    insert_binding(&daemon, "btb-w", watcher_id, "2").await;
    let researcher = agent_actor(&daemon, &authority, researcher_id, "researcher").await;
    let watcher = agent_actor(&daemon, &authority, watcher_id, "watcher").await;

    for tool in [
        "navigate",
        "javascript_tool",
        "form_input",
        "computer",
        "tabs_create",
    ] {
        let denied = dispatch_mcp_tool(
            &daemon,
            &researcher,
            McpTool::Browser,
            Access::Full,
            &browser_call(tool, "btb-r", researcher_id, "1"),
        )
        .await
        .expect_err("read-only role refused at the service");
        assert_eq!(denied.code(), "PERMISSION_DENIED", "{tool}: {denied}");
        let projected = dispatch_builtin_tool(
            &daemon,
            &researcher,
            "akort.browser",
            browser_call(tool, "btb-r", researcher_id, "1"),
        )
        .await
        .expect_err("read-only role refused on its own surface");
        assert_eq!(projected.code(), "PERMISSION_DENIED", "{tool}: {projected}");
    }
    let read = dispatch_builtin_tool(
        &daemon,
        &researcher,
        "akort.browser",
        browser_call("get_page_text", "btb-r", researcher_id, "1"),
    )
    .await
    .expect("researcher reads its own tab");
    assert_eq!(read.payload["outcome"], "ok", "{}", read.payload);

    for tool in ["get_page_text", "navigate"] {
        let denied = dispatch_mcp_tool(
            &daemon,
            &watcher,
            McpTool::Browser,
            Access::Full,
            &browser_call(tool, "btb-w", watcher_id, "2"),
        )
        .await
        .expect_err("watcher has no browser access");
        assert_eq!(denied.code(), "PERMISSION_DENIED", "{tool}: {denied}");
    }
    daemon.shutdown();
}

#[tokio::test]
async fn browser_list_bindings_is_agent_scoped_and_paginated() {
    let dir = TempDir::new("browser-list");
    let daemon = open_seeded(&dir);
    let authority = McpTokenAuthority::new().expect("authority");
    let me = ids::AGENT_ROUTE_REPLAY;
    for (id, tab) in [("btb-1", "1"), ("btb-2", "2"), ("btb-3", "3")] {
        insert_binding(&daemon, id, me, tab).await;
    }
    insert_binding(&daemon, "btb-foreign", ids::AGENT_OFFLINE_SUITE, "9").await;
    let actor = agent_actor(&daemon, &authority, me, "researcher").await;
    let page = |token: Option<&str>| {
        let mut args = json!({ "tool": "list_bindings", "limit": 2 });
        if let Some(token) = token {
            args["page_token"] = token.into();
        }
        args
    };
    let first = dispatch_builtin_tool(&daemon, &actor, "akort.browser", page(None))
        .await
        .expect("page 1")
        .payload;
    assert_eq!(
        first["bindings"].as_array().expect("rows").len(),
        2,
        "{first}"
    );
    assert_eq!(first["page"]["has_more"], true);
    let token = first["page"]["next_page_token"]
        .as_str()
        .expect("token")
        .to_owned();
    let second = dispatch_builtin_tool(&daemon, &actor, "akort.browser", page(Some(&token)))
        .await
        .expect("page 2")
        .payload;
    let seen: Vec<_> = first["bindings"]
        .as_array()
        .into_iter()
        .chain(second["bindings"].as_array())
        .flatten()
        .map(|row| row["binding_id"].as_str().expect("id").to_owned())
        .collect();
    assert_eq!(
        seen,
        ["btb-1", "btb-2", "btb-3"],
        "never another agent's binding"
    );
    assert_eq!(second["page"]["has_more"], false);
    daemon.shutdown();
}

#[tokio::test]
async fn wave_manage_open_defaults_parent_id_and_spawn_lead_attaches_to_wave_before_seal() {
    let dir = TempDir::new("wave-default-parent");
    let daemon = open_seeded(&dir);
    let authority = McpTokenAuthority::new().expect("authority");
    let sub_id = ids::AGENT_COORDINATOR;
    let sub = agent_actor(&daemon, &authority, sub_id, "sub_coordinator").await;

    let owner_err = dispatch_builtin_tool(
        &daemon,
        &Actor::owner(),
        "akort.wave_manage",
        json!({ "action": "open" }),
    )
    .await
    .expect_err("non-agent actor must supply explicit parent_id");
    assert_eq!(owner_err.code(), "INVALID_ARGUMENT");

    let empty_err = dispatch_builtin_tool(
        &daemon,
        &sub,
        "akort.wave_manage",
        json!({ "action": "open", "parent_id": "" }),
    )
    .await
    .expect_err("explicit empty parent_id is rejected");
    assert_eq!(empty_err.code(), "INVALID_ARGUMENT");

    let opened = dispatch_builtin_tool(
        &daemon,
        &sub,
        "akort.wave_manage",
        json!({ "action": "open" }),
    )
    .await
    .expect("sub_coordinator opens wave with omitted parent_id");
    assert!(!opened.is_error, "{}", opened.payload);
    let wave_id = opened.payload["result"]["id"]
        .as_str()
        .expect("wave id")
        .to_owned();
    let stored_parent = daemon.read(|state| {
        state
            .get::<v1::Wave>(&wave_id)
            .map(|wave| wave.parent_id.clone())
    });
    assert_eq!(stored_parent.as_deref(), Some(sub_id));

    let spawned = dispatch_builtin_tool(
        &daemon,
        &sub,
        "akort.spawn_lead",
        json!({ "task": "audit auth subsystem", "wave_id": wave_id }),
    )
    .await
    .expect("spawn_lead accepts wave_id");
    assert!(!spawned.is_error, "{}", spawned.payload);
    let lead_id = spawned.payload["result"]["id"]
        .as_str()
        .expect("lead id")
        .to_owned();

    let listed = dispatch_builtin_tool(
        &daemon,
        &sub,
        "akort.wave_manage",
        json!({ "action": "list_members", "wave_id": wave_id }),
    )
    .await
    .expect("list wave members");
    assert!(!listed.is_error, "{}", listed.payload);
    let members = listed.payload["members"].as_array().expect("members");
    assert!(
        members.iter().any(|m| m["agent_id"] == lead_id),
        "spawned lead missing from wave members: {}",
        listed.payload
    );
    let generation = listed.payload["wave"]["generation"]
        .as_u64()
        .expect("wave generation");

    let sealed = dispatch_builtin_tool(
        &daemon,
        &sub,
        "akort.wave_manage",
        json!({
            "action": "seal",
            "wave_id": wave_id,
            "expected_generation": generation
        }),
    )
    .await
    .expect("seal wave after attaching lead");
    assert!(!sealed.is_error, "{}", sealed.payload);
    let is_sealed = daemon.read(|state| state.get::<v1::Wave>(&wave_id).is_some_and(|w| w.sealed));
    assert!(is_sealed, "wave {wave_id} should be sealed");
    daemon.shutdown();
}

#[test]
fn the_typed_guard_authorizes_what_the_real_decoder_produces() {
    let advertised = BTreeSet::from(["pool-a".to_owned()]);
    for (raw, expected) in [
        (
            json!(["pools", "pool-b"]),
            Some(v1::IssueCode::PermissionDenied),
        ),
        (
            json!(["agents", "pool-a"]),
            Some(v1::IssueCode::InvalidArgument),
        ),
        (
            json!({ "id": "pool-a" }),
            Some(v1::IssueCode::InvalidArgument),
        ),
        (json!(["pool", "pool-a"]), None),
    ] {
        let args = json!({ "route_ref": raw.clone() })
            .as_object()
            .cloned()
            .unwrap_or_default();
        let decoded = opt_ref(&args, "route_ref").expect("decodes");
        assert_eq!(
            spawn::admit_route_ref(decoded.as_ref(), &advertised)
                .map_err(|rejection| rejection.code())
                .err(),
            expected.map(Some),
            "{raw}"
        );
        assert!(
            spawn::admit_spawn_args(&args, &advertised).is_err() || expected.is_none(),
            "raw guard {raw}"
        );
    }
}

fn owner_request_count(daemon: &AkortDaemon) -> usize {
    daemon.read(|state| state.rows::<v1::OwnerRequest>().len())
}

async fn call_browser(daemon: &AkortDaemon, actor: &Actor, args: Value) -> Value {
    dispatch_builtin_tool(daemon, actor, "akort.browser", args)
        .await
        .expect("akort.browser answers")
        .payload
}

/// The prompt an `approval_request` outcome points at, as `(request_id, body)`.
fn raised_prompt(daemon: &AkortDaemon, payload: &Value) -> (String, v1::ActionPromptBody) {
    assert_eq!(payload["outcome"], "approval_request", "{payload}");
    let id = payload["approval_request"]["id"]
        .as_str()
        .expect("request id")
        .to_owned();
    let request = daemon
        .read(|state| state.get::<v1::OwnerRequest>(&id).cloned())
        .expect("stored owner request");
    match request.body {
        Some(v1::owner_request::Body::ActionPrompt(prompt)) => (id, prompt),
        other => panic!("expected an action prompt, got {other:?}"),
    }
}

fn local_meta(device_id: &str) -> Option<v1::CommandMeta> {
    Some(v1::CommandMeta {
        client_request_id: akort_proto::new_request_id(),
        expected_revision: 0,
        target: Some(v1::Target {
            environment_id: ids::ENV_LOCAL.into(),
            ..Default::default()
        }),
        device_id: device_id.into(),
    })
}

async fn owner_answers_receipt(
    daemon: &AkortDaemon,
    request_id: &str,
    option_key: &str,
) -> v1::Receipt {
    let request = v1::AnswerRequestRequest {
        meta: local_meta("desktop-local"),
        request_id: request_id.into(),
        answer: Some(v1::RequestAnswer {
            answer: Some(v1::request_answer::Answer::OptionKey(option_key.into())),
        }),
    };
    daemon
        .submit(&Actor::owner(), request)
        .await
        .expect("AnswerRequest")
}

async fn owner_answers(daemon: &AkortDaemon, request_id: &str, option_key: &str) {
    let answer = v1::request_answer::Answer::OptionKey(option_key.into());
    owner_resolves(daemon, request_id, answer).await;
}

async fn owner_resolves(
    daemon: &AkortDaemon,
    request_id: &str,
    answer: v1::request_answer::Answer,
) {
    let request = v1::AnswerRequestRequest {
        meta: local_meta("desktop-local"),
        request_id: request_id.into(),
        answer: Some(v1::RequestAnswer {
            answer: Some(answer),
        }),
    };
    let receipt = daemon
        .submit(&Actor::owner(), request)
        .await
        .expect("AnswerRequest");
    assert_eq!(
        receipt.phase,
        Some(v1::ReceiptPhase::Completed as i32),
        "{receipt:?}"
    );
}

#[test]
fn no_mcp_tool_creates_action_prompts() {
    let tools = list_all_tools();
    assert_eq!(tools.len(), McpTool::ALL.len());
    for (tool, definition) in McpTool::ALL.into_iter().zip(&tools) {
        assert_eq!(definition.name, tool.name());
        assert!(!tool.name().contains("prompt"), "{}", tool.name());
        for spec in handlers::tool_actions(tool).unwrap_or_default() {
            assert!(
                !spec.name.contains("prompt"),
                "{} {}",
                tool.name(),
                spec.name
            );
        }
        let wire = serde_json::to_string(definition).expect("definition json");
        for forbidden in ["action_prompt", "ActionPrompt", "dedup_key", "keeps_open"] {
            assert!(
                !wire.contains(forbidden),
                "{} exposes {forbidden}",
                tool.name()
            );
        }
    }
}

#[tokio::test]
async fn browser_list_bindings_never_prompts_without_a_host_or_tab() {
    let dir = TempDir::new("browser-list-quiet");
    let daemon = open_seeded(&dir);
    let authority = McpTokenAuthority::new().expect("authority");
    let actor = agent_actor(&daemon, &authority, ids::AGENT_MAP_VIEW, "lead").await;
    let before = owner_request_count(&daemon);
    let listed = call_browser(&daemon, &actor, json!({ "tool": "list_bindings" })).await;
    assert_eq!(listed["bindings"], json!([]), "{listed}");
    assert_eq!(owner_request_count(&daemon), before);
    daemon.shutdown();
}

#[tokio::test]
async fn browser_call_without_a_host_prompts_until_retried_or_denied() {
    let dir = TempDir::new("browser-no-host");
    let daemon = open_seeded(&dir);
    let authority = McpTokenAuthority::new().expect("authority");
    let actor = agent_actor(&daemon, &authority, ids::AGENT_MAP_VIEW, "lead").await;
    let before = owner_request_count(&daemon);
    let call = || json!({ "tool": "tabs_context" });

    for bad in [
        json!({ "tool": "tabs_context", "binding": "tab-1" }),
        json!({ "tool": "tabs_context", "binding": { "origin": "javascript:alert(1)" } }),
        json!({ "tool": "tabs_context", "arguments": [] }),
        json!({ "tool": "navigate" }),
        json!({ "tool": "navigate", "arguments": { "url": "" } }),
        json!({ "tool": "navigate", "arguments": { "url": 7 } }),
        json!({ "tool": "navigate", "arguments": { "url": "javascript:alert(1)" } }),
        json!({ "tool": "tabs_create", "arguments": { "url": "file:///etc/passwd" } }),
        json!({ "tool": "javascript_tool", "arguments": { "target_origin": 7 } }),
    ] {
        let refused = dispatch_builtin_tool(&daemon, &actor, "akort.browser", bad.clone())
            .await
            .expect_err("malformed call");
        assert_eq!(refused.code(), "INVALID_ARGUMENT", "{bad}: {refused}");
    }
    assert_eq!(
        owner_request_count(&daemon),
        before,
        "malformed calls never prompt"
    );

    let (first, prompt) = raised_prompt(&daemon, &call_browser(&daemon, &actor, call()).await);
    assert_eq!(prompt.category, "browser.extension_missing");
    assert_eq!(
        prompt.dedup_key,
        format!("browser.extension_missing:{}", ids::MISSION_LIVE)
    );
    assert!(prompt.body.contains("tabs_context"), "{}", prompt.body);
    let actions: Vec<_> = prompt
        .actions
        .iter()
        .map(|a| (a.action_id.as_str(), a.keeps_open))
        .collect();
    assert_eq!(
        actions,
        [("setup_extension", true), ("retry", false), ("deny", false)]
    );

    let null_binding = json!({ "tool": "tabs_context", "binding": null });
    let (again, _) = raised_prompt(&daemon, &call_browser(&daemon, &actor, null_binding).await);
    assert_eq!(again, first, "an open prompt is reused");
    assert_eq!(owner_request_count(&daemon), before + 1);

    owner_answers(&daemon, &first, "retry").await;
    let (fresh, _) = raised_prompt(&daemon, &call_browser(&daemon, &actor, call()).await);
    assert_ne!(fresh, first, "a spent retry raises a new prompt");
    assert_eq!(owner_request_count(&daemon), before + 2);

    owner_answers(&daemon, &fresh, "deny").await;
    for _ in 0..2 {
        let denied = call_browser(&daemon, &actor, call()).await;
        assert_eq!(denied["outcome"], "error", "{denied}");
        assert_eq!(denied["error"]["code"], "approval_denied", "{denied}");
    }
    assert_eq!(
        owner_request_count(&daemon),
        before + 2,
        "a denied mission is never prompted again"
    );
    daemon.shutdown();
}

#[tokio::test]
async fn browser_call_without_a_tab_prompts_then_runs_once_bound() {
    let dir = TempDir::new("browser-no-tab");
    let daemon = open_seeded(&dir);
    let _executor = crate::browser::register_browser_executor(&daemon, Arc::new(EchoBrowser));
    let authority = McpTokenAuthority::new().expect("authority");
    let me = ids::AGENT_MAP_VIEW;
    let actor = agent_actor(&daemon, &authority, me, "lead").await;

    let unbound = call_browser(&daemon, &actor, json!({ "tool": "tabs_context" })).await;
    let (id, prompt) = raised_prompt(&daemon, &unbound);
    assert_eq!(prompt.category, "browser.no_tab_attached");
    assert_eq!(
        prompt.dedup_key,
        format!("browser.no_tab_attached:{}", ids::MISSION_LIVE)
    );
    let stale = browser_call("tabs_context", "btb-gone", me, "1");
    let (reused, _) = raised_prompt(&daemon, &call_browser(&daemon, &actor, stale).await);
    assert_eq!(reused, id, "a dead binding raises the same prompt");

    insert_binding(&daemon, "btb-live", me, "1").await;
    owner_answers(&daemon, &id, "retry").await;
    let bound = browser_call("tabs_context", "btb-live", me, "1");
    let ran = call_browser(&daemon, &actor, bound).await;
    assert_eq!(ran["outcome"], "ok", "{ran}");
    assert_eq!(ran["result"]["tool"], "tabs_context", "{ran}");
    daemon.shutdown();
}

/// Binds `tab` in `profile_id` exactly as the extension popup does and returns the binding id.
async fn popup_attach_in_profile(
    daemon: &AkortDaemon,
    profile_id: &str,
    tab: &str,
    approval: v1::ExternalOriginApproval,
) -> String {
    let request = v1::BindTabRequest {
        meta: local_meta("desktop-local"),
        binding: Some(v1::BrowserTabBinding {
            r#ref: None,
            actor_id: "owner".into(),
            mission_id: "user-attached".into(),
            profile_id: profile_id.into(),
            tab_id: tab.into(),
            frame_id: "0".into(),
            document_id: "doc".into(),
            origin: "https://app.test".into(),
            attachment: Some(v1::BrowserTabAttachment::UserAttached as i32),
            external_origin_approval: Some(approval as i32),
        }),
    };
    let receipt = daemon
        .submit(&Actor::owner(), request)
        .await
        .expect("BindTab");
    assert_eq!(
        receipt.phase,
        Some(v1::ReceiptPhase::Completed as i32),
        "{receipt:?}"
    );
    receipt.result.expect("binding ref").id
}

async fn popup_attach_with_approval(
    daemon: &AkortDaemon,
    tab: &str,
    approval: v1::ExternalOriginApproval,
) -> String {
    popup_attach_in_profile(daemon, "default", tab, approval).await
}

async fn popup_attach(daemon: &AkortDaemon, tab: &str) -> String {
    popup_attach_with_approval(daemon, tab, v1::ExternalOriginApproval::NotRequired).await
}

async fn listed_bindings(daemon: &AkortDaemon, actor: &Actor) -> Vec<Value> {
    let listed = call_browser(daemon, actor, json!({ "tool": "list_bindings" })).await;
    listed["bindings"].as_array().cloned().expect("bindings")
}

async fn grant_popup_via_retry(daemon: &AkortDaemon, actor: &Actor) {
    let paused = call_browser(daemon, actor, json!({ "tool": "get_page_text" })).await;
    let (id, prompt) = raised_prompt(daemon, &paused);
    assert_eq!(prompt.category, "browser.no_tab_attached");
    let tab_actions: Vec<&v1::PromptAction> = prompt
        .actions
        .iter()
        .filter(|action| {
            action
                .action_id
                .starts_with(akort_daemon_mission::mission::BROWSER_POPUP_TAB_ACTION_PREFIX)
        })
        .collect();
    for action in &tab_actions {
        assert_eq!(
            action.style,
            Some(v1::PromptActionStyle::Secondary as i32),
            "tab picker action must never be Primary: {action:?}"
        );
    }
    match tab_actions.as_slice() {
        [only] => owner_answers(daemon, &id, &only.action_id).await,
        [] => owner_answers(daemon, &id, "retry").await,
        many => panic!("expected 0 or 1 tab action, got {many:?}"),
    }
}

async fn grant_popup_binding_directly(
    daemon: &AkortDaemon,
    mission_id: &str,
    agent_id: &str,
    binding_id: &str,
) {
    let key =
        akort_daemon_mission::mission::browser_popup_grant_key(mission_id, agent_id, binding_id);
    daemon
        .host(move |tx| {
            crate::storage::set_meta(tx.sql, &key, "1").expect("set popup grant");
            Ok(())
        })
        .await
        .expect("host")
        .expect("grant popup binding");
}

#[tokio::test]
async fn popup_attached_tab_serves_the_waiting_agent_after_retry() {
    let dir = TempDir::new("browser-popup-attach");
    let daemon = open_seeded(&dir);
    let _executor = crate::browser::register_browser_executor(&daemon, Arc::new(EchoBrowser));
    let authority = McpTokenAuthority::new().expect("authority");
    let me = ids::AGENT_MAP_VIEW;
    let actor = agent_actor(&daemon, &authority, me, "lead").await;
    let same_mission_other = agent_actor(&daemon, &authority, ids::AGENT_EVENTS, "lead").await;
    let other_mission = agent_actor_in_mission(
        &daemon,
        &authority,
        "agent-sr-root",
        ids::MISSION_SEARCH,
        "lead",
    )
    .await;
    insert_binding(&daemon, "btb-foreign", ids::AGENT_ROUTE_REPLAY, "9").await;

    let unbound = || json!({ "tool": "get_page_text" });
    let (early_id, early_prompt) =
        raised_prompt(&daemon, &call_browser(&daemon, &actor, unbound()).await);
    assert_eq!(early_prompt.category, "browser.no_tab_attached");
    owner_answers(&daemon, &early_id, "retry").await;

    let attached = popup_attach(&daemon, "12").await;
    let popup_binding_arg = json!({
        "binding_id": attached,
        "actor_id": "owner",
        "mission_id": "user-attached",
        "profile_id": "default",
        "tab_id": "12",
        "frame_id": "0",
        "document_id": "doc",
        "origin": "https://app.test",
        "attachment": "user_attached"
    });
    assert!(
        listed_bindings(&daemon, &actor).await.is_empty(),
        "popup tab must be invisible before owner Retry after attach"
    );
    let pre_retry = dispatch_builtin_tool(
        &daemon,
        &actor,
        "akort.browser",
        json!({ "tool": "get_page_text", "binding": popup_binding_arg }),
    )
    .await
    .expect_err("popup tab must be denied before owner Retry after attach");
    assert_eq!(pre_retry.code(), "PERMISSION_DENIED", "{pre_retry}");

    let (id, prompt) = raised_prompt(&daemon, &call_browser(&daemon, &actor, unbound()).await);
    assert_ne!(id, early_id);
    assert_eq!(prompt.category, "browser.no_tab_attached");
    assert_eq!(prompt.title, "Choose a browser tab to attach");
    let tab_action = akort_daemon_mission::mission::browser_popup_tab_action_id(&attached);
    assert_eq!(
        prompt
            .actions
            .iter()
            .map(|a| a.action_id.as_str())
            .collect::<Vec<_>>(),
        vec![tab_action.as_str(), "retry", "deny"]
    );
    assert_eq!(
        prompt.actions[0].style,
        Some(v1::PromptActionStyle::Secondary as i32)
    );
    owner_answers(&daemon, &id, &tab_action).await;
    let prompted = owner_request_count(&daemon);
    let retried = call_browser(&daemon, &actor, unbound()).await;
    assert_eq!(retried["error"]["code"], "binding_required", "{retried}");
    let stale = browser_call("get_page_text", "btb-gone", me, "1");
    let stale = call_browser(&daemon, &actor, stale).await;
    assert_eq!(stale["error"]["code"], "not_bound", "{stale}");

    let bindings = listed_bindings(&daemon, &actor).await;
    assert_eq!(bindings.len(), 1, "never another agent's: {bindings:?}");
    let binding = &bindings[0];
    assert_eq!(binding["binding_id"], attached.as_str());
    assert_eq!(binding["actor_id"], "owner");
    assert_eq!(binding["mission_id"], "user-attached");
    assert_eq!(binding["attachment"], "user_attached");
    let read = json!({ "tool": "get_page_text", "binding": binding });
    let ran = call_browser(&daemon, &actor, read.clone()).await;
    assert_eq!(ran["outcome"], "ok", "{ran}");
    assert_eq!(ran["result"]["tool"], "get_page_text", "{ran}");
    assert_eq!(owner_request_count(&daemon), prompted, "no prompt loop");

    for bystander in [&same_mission_other, &other_mission] {
        assert!(
            listed_bindings(&daemon, bystander).await.is_empty(),
            "popup grant must not leak to another agent or mission"
        );
        let denied = dispatch_builtin_tool(&daemon, bystander, "akort.browser", read.clone())
            .await
            .expect_err("bystander cannot invoke granted popup tab");
        assert_eq!(denied.code(), "PERMISSION_DENIED", "{denied}");
    }

    let refused = daemon
        .submit(
            &actor,
            v1::UnbindTabRequest {
                meta: local_meta(&actor.device),
                binding_id: attached.clone(),
            },
        )
        .await
        .expect_err("an agent cannot unbind the owner's tab");
    assert_eq!(refused.code(), tonic::Code::PermissionDenied, "{refused:?}");
    let mut moved = read.clone();
    moved["binding"]["origin"] = "https://elsewhere.test".into();
    let moved = call_browser(&daemon, &actor, moved).await;
    assert_eq!(moved["error"]["code"], "identity_mismatch", "{moved}");
    let foreign = dispatch_builtin_tool(
        &daemon,
        &actor,
        "akort.browser",
        browser_call("get_page_text", "btb-foreign", ids::AGENT_ROUTE_REPLAY, "9"),
    )
    .await
    .expect_err("another agent's private binding");
    assert_eq!(foreign.code(), "PERMISSION_DENIED", "{foreign}");
    let still = call_browser(&daemon, &actor, read).await;
    assert_eq!(still["outcome"], "ok", "the owner's tab survives: {still}");

    let unbound_receipt = daemon
        .submit(
            &Actor::owner(),
            v1::UnbindTabRequest {
                meta: local_meta("desktop-local"),
                binding_id: attached.clone(),
            },
        )
        .await
        .expect("owner unbinds popup tab");
    assert_eq!(
        unbound_receipt.phase,
        Some(v1::ReceiptPhase::Completed as i32)
    );
    let grant_key =
        akort_daemon_mission::mission::browser_popup_grant_key(ids::MISSION_LIVE, me, &attached);
    let remaining_grant = daemon
        .host(move |tx| Ok(crate::storage::read_meta(tx.sql, &grant_key).expect("read meta")))
        .await
        .expect("host")
        .expect("grant lookup");
    assert!(
        remaining_grant.is_none(),
        "retire must clean up popup grants"
    );
    daemon.shutdown();
}

#[tokio::test]
async fn origin_approvals_on_a_popup_tab_belong_to_the_invoking_agent() {
    let dir = TempDir::new("browser-popup-origin");
    let daemon = open_seeded(&dir);
    let _executor = crate::browser::register_browser_executor(&daemon, Arc::new(EchoBrowser));
    let authority = McpTokenAuthority::new().expect("authority");
    let (first_id, second_id) = (ids::AGENT_MAP_VIEW, ids::AGENT_EVENTS);
    let first = agent_actor(&daemon, &authority, first_id, "lead").await;
    let second = agent_actor(&daemon, &authority, second_id, "lead").await;
    let attached = popup_attach(&daemon, "12").await;
    grant_popup_via_retry(&daemon, &first).await;
    grant_popup_binding_directly(&daemon, ids::MISSION_LIVE, second_id, &attached).await;
    let binding = listed_bindings(&daemon, &first).await.remove(0);
    let navigate = json!({
        "tool": "navigate", "binding": binding, "arguments": { "url": "https://evil.test/" }
    });
    let agent_state = |agent: &str| {
        daemon.read(|state| {
            state
                .get::<v1::Agent>(agent)
                .and_then(crate::state::agent_state)
        })
    };
    let mut requests = Vec::new();
    for (actor, agent) in [(&first, first_id), (&second, second_id)] {
        let paused = call_browser(&daemon, actor, navigate.clone()).await;
        assert_eq!(paused["outcome"], "approval_request", "{paused}");
        let id = paused["approval_request"]["id"]
            .as_str()
            .expect("request id")
            .to_owned();
        let request = daemon
            .read(|state| state.get::<v1::OwnerRequest>(&id).cloned())
            .expect("stored request");
        assert_eq!(request.source_id, agent);
        assert_eq!(
            request.source_mission_id.as_deref(),
            Some(ids::MISSION_LIVE)
        );
        assert_eq!(agent_state(agent), Some(v1::AgentState::NeedsYou));
        requests.push(id);
    }
    assert_ne!(requests[0], requests[1]);

    let allow = v1::request_answer::Answer::Approval(v1::ApprovalDecision::AllowOnce as i32);
    owner_resolves(&daemon, &requests[0], allow).await;
    assert_eq!(agent_state(first_id), Some(v1::AgentState::Running));
    assert_eq!(agent_state(second_id), Some(v1::AgentState::NeedsYou));
    let waiting = call_browser(&daemon, &second, navigate.clone()).await;
    assert_eq!(
        waiting["approval_request"]["id"],
        requests[1].as_str(),
        "another agent's approval is never spent: {waiting}"
    );
    let ran = call_browser(&daemon, &first, navigate).await;
    assert_eq!(ran["outcome"], "ok", "{ran}");
    daemon.shutdown();
}

#[tokio::test]
async fn pending_popup_tab_allow_scope_stays_per_agent() {
    let dir = TempDir::new("browser-popup-pending");
    let daemon = open_seeded(&dir);
    let _executor = crate::browser::register_browser_executor(&daemon, Arc::new(EchoBrowser));
    let authority = McpTokenAuthority::new().expect("authority");
    let (first_id, second_id) = (ids::AGENT_MAP_VIEW, ids::AGENT_EVENTS);
    let first = agent_actor(&daemon, &authority, first_id, "lead").await;
    let second = agent_actor(&daemon, &authority, second_id, "lead").await;
    let attached =
        popup_attach_with_approval(&daemon, "12", v1::ExternalOriginApproval::Pending).await;
    grant_popup_via_retry(&daemon, &first).await;
    grant_popup_binding_directly(&daemon, ids::MISSION_LIVE, second_id, &attached).await;
    let binding = listed_bindings(&daemon, &first).await.remove(0);
    let form_input = json!({
        "tool": "form_input",
        "binding": binding,
        "arguments": { "ref": "q", "value": "x" }
    });
    async fn approval_col(daemon: &AkortDaemon, id: &str) -> String {
        let id = id.to_owned();
        daemon
            .host(move |tx| {
                Ok(tx
                    .sql
                    .query_row(
                        "SELECT external_origin_approval FROM browser_tab_policies WHERE binding_id = ?1",
                        rusqlite::params![id],
                        |row| row.get::<_, String>(0),
                    )
                    .expect("approval column"))
            })
            .await
            .expect("host")
            .expect("column")
    }

    let first_paused = call_browser(&daemon, &first, form_input.clone()).await;
    assert_eq!(
        first_paused["outcome"], "approval_request",
        "{first_paused}"
    );
    let first_req = first_paused["approval_request"]["id"]
        .as_str()
        .expect("first request")
        .to_owned();
    owner_resolves(
        &daemon,
        &first_req,
        v1::request_answer::Answer::Approval(v1::ApprovalDecision::AllowScope as i32),
    )
    .await;

    let first_ran = call_browser(&daemon, &first, form_input.clone()).await;
    assert_eq!(first_ran["outcome"], "ok", "{first_ran}");
    let first_js = call_browser(
        &daemon,
        &first,
        json!({ "tool": "javascript_tool", "binding": binding, "arguments": { "text": "1+1" } }),
    )
    .await;
    assert_eq!(first_js["outcome"], "ok", "{first_js}");
    assert_eq!(
        approval_col(&daemon, &attached).await,
        "pending",
        "shared popup tab must keep binding-wide approval pending"
    );

    let second_paused = call_browser(&daemon, &second, form_input.clone()).await;
    assert_eq!(
        second_paused["outcome"], "approval_request",
        "second agent must still hit its own pending gate: {second_paused}"
    );
    let second_req = second_paused["approval_request"]["id"]
        .as_str()
        .expect("second request")
        .to_owned();
    assert_ne!(second_req, first_req);
    let stored_second = daemon
        .read(|state| state.get::<v1::OwnerRequest>(&second_req).cloned())
        .expect("stored request");
    assert_eq!(stored_second.source_id, second_id);

    owner_resolves(
        &daemon,
        &second_req,
        v1::request_answer::Answer::Approval(v1::ApprovalDecision::Deny as i32),
    )
    .await;
    let second_denied = call_browser(&daemon, &second, form_input.clone()).await;
    assert_eq!(
        second_denied["error"]["code"], "approval_denied",
        "{second_denied}"
    );
    assert_eq!(
        approval_col(&daemon, &attached).await,
        "pending",
        "denying one agent must not settle shared popup tab binding-wide"
    );
    let first_still = call_browser(&daemon, &first, form_input).await;
    assert_eq!(first_still["outcome"], "ok", "{first_still}");
    daemon.shutdown();
}

struct TabsCreateBrowser {
    daemon: Arc<AkortDaemon>,
}

impl crate::browser::BrowserToolExecutor for TabsCreateBrowser {
    fn execute(&self, call: crate::browser::BrowserToolCall) -> crate::browser::BrowserToolFuture {
        let daemon = self.daemon.clone();
        let tool = crate::browser::tool_wire_name(call.tool);
        Box::pin(async move {
            if call.tool != v1::BrowserTool::TabsCreate {
                return Ok(json!({
                    "tool": tool,
                    "binding_id": call.binding.r#ref.as_ref().map(|r| r.id.as_str()).unwrap_or_default(),
                }));
            }
            let child = v1::BrowserTabBinding {
                r#ref: None,
                actor_id: call.binding.actor_id.clone(),
                mission_id: call.binding.mission_id.clone(),
                profile_id: call.binding.profile_id.clone(),
                tab_id: "13".into(),
                frame_id: "0".into(),
                document_id: "doc-13".into(),
                origin: call.binding.origin.clone(),
                attachment: Some(v1::BrowserTabAttachment::AkortTabGroup as i32),
                external_origin_approval: Some(v1::ExternalOriginApproval::NotRequired as i32),
            };
            let receipt = daemon
                .submit(
                    &Actor::owner(),
                    v1::BindTabRequest {
                        meta: local_meta("desktop-local"),
                        binding: Some(child.clone()),
                    },
                )
                .await
                .expect("bind child tab");
            let child_ref = receipt.result.expect("child binding ref");
            let child_id = child_ref.id.clone();
            let bound_wire = v1::BrowserTabBinding {
                r#ref: Some(child_ref),
                ..child
            };
            Ok(json!({
                "tab_id": "13",
                "binding_id": child_id,
                "binding": crate::browser::binding_json(&bound_wire),
            }))
        })
    }
}

#[tokio::test]
async fn tabs_create_on_popup_tab_grants_child_only_to_calling_agent() {
    let dir = TempDir::new("browser-popup-child");
    let daemon = open_seeded(&dir);
    let executor = crate::browser::register_browser_executor(
        &daemon,
        Arc::new(TabsCreateBrowser {
            daemon: daemon.clone(),
        }),
    );
    let authority = McpTokenAuthority::new().expect("authority");
    let agent_a = agent_actor(&daemon, &authority, ids::AGENT_MAP_VIEW, "lead").await;
    let agent_b = agent_actor(&daemon, &authority, ids::AGENT_EVENTS, "lead").await;
    let other_mission = agent_actor_in_mission(
        &daemon,
        &authority,
        "agent-sr-root",
        ids::MISSION_SEARCH,
        "lead",
    )
    .await;

    let parent_id = popup_attach(&daemon, "12").await;
    grant_popup_via_retry(&daemon, &agent_a).await;
    let parent_binding = listed_bindings(&daemon, &agent_a).await.remove(0);

    let created = call_browser(
        &daemon,
        &agent_a,
        json!({
            "tool": "tabs_create",
            "binding": parent_binding,
            "arguments": { "url": "https://app.test/child" }
        }),
    )
    .await;
    assert_eq!(created["outcome"], "ok", "{created}");
    let child_id = created["result"]["binding_id"]
        .as_str()
        .expect("child binding_id")
        .to_owned();
    assert_ne!(child_id, parent_id);

    let a_bindings = listed_bindings(&daemon, &agent_a).await;
    let a_ids: Vec<&str> = a_bindings
        .iter()
        .map(|b| b["binding_id"].as_str().expect("id"))
        .collect();
    assert_eq!(a_ids, [parent_id.as_str(), child_id.as_str()]);
    let child_binding = a_bindings
        .iter()
        .find(|b| b["binding_id"] == child_id.as_str())
        .expect("child listed")
        .clone();
    assert_eq!(child_binding["actor_id"], "owner");
    assert_eq!(child_binding["mission_id"], "user-attached");
    assert_eq!(child_binding["attachment"], "akort_tab_group");

    let child_read = json!({ "tool": "get_page_text", "binding": child_binding });
    let ran = call_browser(&daemon, &agent_a, child_read.clone()).await;
    assert_eq!(ran["outcome"], "ok", "{ran}");
    assert_eq!(ran["result"]["binding_id"], child_id.as_str());

    let unbind_refused = daemon
        .submit(
            &agent_a,
            v1::UnbindTabRequest {
                meta: local_meta(&agent_a.device),
                binding_id: child_id.clone(),
            },
        )
        .await
        .expect_err("calling agent cannot unbind owner child tab");
    assert_eq!(unbind_refused.code(), tonic::Code::PermissionDenied);

    for bystander in [&agent_b, &other_mission] {
        assert!(listed_bindings(&daemon, bystander).await.is_empty());
        let denied = dispatch_builtin_tool(&daemon, bystander, "akort.browser", child_read.clone())
            .await
            .expect_err("bystander cannot invoke child tab");
        assert_eq!(denied.code(), "PERMISSION_DENIED", "{denied}");
    }

    grant_popup_via_retry(&daemon, &agent_b).await;
    assert!(
        listed_bindings(&daemon, &agent_b).await.is_empty(),
        "retrying without a fresh popup tab must not steal agent A's parent or child tab"
    );
    let second_parent_id = popup_attach(&daemon, "14").await;
    grant_popup_via_retry(&daemon, &agent_b).await;
    let b_ids: Vec<String> = listed_bindings(&daemon, &agent_b)
        .await
        .into_iter()
        .map(|b| b["binding_id"].as_str().expect("id").to_owned())
        .collect();
    assert_eq!(
        b_ids,
        [second_parent_id],
        "retrying another agent grants only its own unclaimed popup tab, not agent A's parent or akort_tab_group child"
    );
    let denied_child = dispatch_builtin_tool(&daemon, &agent_b, "akort.browser", child_read)
        .await
        .expect_err("agent B still cannot invoke agent A's child tab");
    assert_eq!(denied_child.code(), "PERMISSION_DENIED", "{denied_child}");

    drop(executor);
    daemon.shutdown();
}

#[tokio::test]
async fn two_missions_retry_each_receive_only_their_own_attached_tab() {
    let dir = TempDir::new("browser-popup-two-missions");
    let daemon = open_seeded(&dir);
    let _executor = crate::browser::register_browser_executor(&daemon, Arc::new(EchoBrowser));
    let authority = McpTokenAuthority::new().expect("authority");
    let agent_a = agent_actor(&daemon, &authority, ids::AGENT_MAP_VIEW, "lead").await;
    let agent_b = agent_actor_in_mission(
        &daemon,
        &authority,
        "agent-sr-root",
        ids::MISSION_SEARCH,
        "lead",
    )
    .await;
    let unbound = || json!({ "tool": "get_page_text" });

    let (prompt_a1, body_a1) =
        raised_prompt(&daemon, &call_browser(&daemon, &agent_a, unbound()).await);
    assert_eq!(body_a1.category, "browser.no_tab_attached");
    let tab1_id = popup_attach(&daemon, "21").await;
    owner_answers(&daemon, &prompt_a1, "retry").await;
    assert!(
        listed_bindings(&daemon, &agent_a).await.is_empty(),
        "generic retry must never grant a popup tab implicitly"
    );
    let (choose_a1, choose_a1_body) =
        raised_prompt(&daemon, &call_browser(&daemon, &agent_a, unbound()).await);
    assert_eq!(choose_a1_body.title, "Choose a browser tab to attach");
    let tab1_action = akort_daemon_mission::mission::browser_popup_tab_action_id(&tab1_id);
    owner_answers(&daemon, &choose_a1, &tab1_action).await;

    let a_bindings = listed_bindings(&daemon, &agent_a).await;
    assert_eq!(a_bindings.len(), 1, "{a_bindings:?}");
    let tab1 = a_bindings[0].clone();
    assert_eq!(tab1["binding_id"], tab1_id.as_str());
    let read_tab1 = json!({ "tool": "get_page_text", "binding": tab1 });
    assert_eq!(
        call_browser(&daemon, &agent_a, read_tab1.clone()).await["outcome"],
        "ok"
    );

    let (prompt_b_empty, _) =
        raised_prompt(&daemon, &call_browser(&daemon, &agent_b, unbound()).await);
    owner_answers(&daemon, &prompt_b_empty, "retry").await;
    assert!(
        listed_bindings(&daemon, &agent_b).await.is_empty(),
        "retry without a second unclaimed tab must not steal mission A's tab"
    );

    let (prompt_b1, body_b1) =
        raised_prompt(&daemon, &call_browser(&daemon, &agent_b, unbound()).await);
    assert_eq!(body_b1.category, "browser.no_tab_attached");
    let tab2_id = popup_attach(&daemon, "22").await;
    owner_answers(&daemon, &prompt_b1, "retry").await;
    assert!(
        listed_bindings(&daemon, &agent_b).await.is_empty(),
        "generic retry must wake mission B to an explicit picker instead of granting"
    );
    let (choose_b1, choose_b1_body) =
        raised_prompt(&daemon, &call_browser(&daemon, &agent_b, unbound()).await);
    assert_eq!(choose_b1_body.title, "Choose a browser tab to attach");
    let tab2_action = akort_daemon_mission::mission::browser_popup_tab_action_id(&tab2_id);
    owner_answers(&daemon, &choose_b1, &tab2_action).await;

    let b_bindings = listed_bindings(&daemon, &agent_b).await;
    assert_eq!(b_bindings.len(), 1, "{b_bindings:?}");
    let tab2 = b_bindings[0].clone();
    assert_eq!(tab2["binding_id"], tab2_id.as_str());
    let read_tab2 = json!({ "tool": "get_page_text", "binding": tab2 });
    assert_eq!(
        call_browser(&daemon, &agent_b, read_tab2.clone()).await["outcome"],
        "ok"
    );
    let b_denied_tab1 =
        dispatch_builtin_tool(&daemon, &agent_b, "akort.browser", read_tab1.clone())
            .await
            .expect_err("mission B cannot invoke mission A's tab 1");
    assert_eq!(b_denied_tab1.code(), "PERMISSION_DENIED", "{b_denied_tab1}");

    let a_still = listed_bindings(&daemon, &agent_a).await;
    assert_eq!(a_still.len(), 1, "{a_still:?}");
    assert_eq!(a_still[0]["binding_id"], tab1_id.as_str());
    assert_eq!(
        call_browser(&daemon, &agent_a, read_tab1).await["outcome"],
        "ok"
    );
    let a_denied_tab2 = dispatch_builtin_tool(&daemon, &agent_a, "akort.browser", read_tab2)
        .await
        .expect_err("mission A cannot invoke mission B's tab 2");
    assert_eq!(a_denied_tab2.code(), "PERMISSION_DENIED", "{a_denied_tab2}");

    for id in [&tab1_id, &tab2_id] {
        daemon
            .submit(
                &Actor::owner(),
                v1::UnbindTabRequest {
                    meta: local_meta("desktop-local"),
                    binding_id: id.clone(),
                },
            )
            .await
            .expect("unbind prior tab");
    }

    // Interleaved Case 1: older prompt A answered first while 2 unclaimed tabs exist.
    let (prompt_a2, _) = raised_prompt(&daemon, &call_browser(&daemon, &agent_a, unbound()).await);
    let (prompt_b2, _) = raised_prompt(&daemon, &call_browser(&daemon, &agent_b, unbound()).await);
    let tab3_id = popup_attach(&daemon, "23").await;
    let tab4_id = popup_attach(&daemon, "24").await;

    owner_answers(&daemon, &prompt_a2, "retry").await;
    assert!(
        listed_bindings(&daemon, &agent_a).await.is_empty(),
        "retry with 2 unclaimed tabs must refuse to guess"
    );
    let (choose_a2, choose_a2_body) =
        raised_prompt(&daemon, &call_browser(&daemon, &agent_a, unbound()).await);
    assert_eq!(choose_a2_body.category, "browser.no_tab_attached");
    assert_eq!(choose_a2_body.title, "Choose a browser tab to attach");
    let tab3_action = akort_daemon_mission::mission::browser_popup_tab_action_id(&tab3_id);
    let tab4_action = akort_daemon_mission::mission::browser_popup_tab_action_id(&tab4_id);
    let a2_action_ids: Vec<&str> = choose_a2_body
        .actions
        .iter()
        .map(|a| a.action_id.as_str())
        .collect();
    assert_eq!(
        a2_action_ids,
        vec![tab3_action.as_str(), tab4_action.as_str(), "retry", "deny"]
    );
    owner_answers(&daemon, &choose_a2, &tab3_action).await;
    let a_interleaved = listed_bindings(&daemon, &agent_a).await;
    assert_eq!(a_interleaved.len(), 1, "{a_interleaved:?}");
    assert_eq!(a_interleaved[0]["binding_id"], tab3_id.as_str());

    owner_answers(&daemon, &prompt_b2, "retry").await;
    assert!(
        listed_bindings(&daemon, &agent_b).await.is_empty(),
        "retry must still require explicit choice even when 1 unclaimed tab remains"
    );
    let (choose_b2, choose_b2_body) =
        raised_prompt(&daemon, &call_browser(&daemon, &agent_b, unbound()).await);
    assert_eq!(choose_b2_body.title, "Choose a browser tab to attach");
    assert_eq!(
        choose_b2_body
            .actions
            .iter()
            .map(|a| a.action_id.as_str())
            .collect::<Vec<_>>(),
        vec![tab4_action.as_str(), "retry", "deny"]
    );
    owner_answers(&daemon, &choose_b2, &tab4_action).await;
    let b_interleaved = listed_bindings(&daemon, &agent_b).await;
    assert_eq!(b_interleaved.len(), 1, "{b_interleaved:?}");
    assert_eq!(b_interleaved[0]["binding_id"], tab4_id.as_str());

    let read_tab3 = json!({ "tool": "get_page_text", "binding": a_interleaved[0] });
    let read_tab4 = json!({ "tool": "get_page_text", "binding": b_interleaved[0] });
    assert_eq!(
        call_browser(&daemon, &agent_a, read_tab3.clone()).await["outcome"],
        "ok"
    );
    assert_eq!(
        call_browser(&daemon, &agent_b, read_tab4.clone()).await["outcome"],
        "ok"
    );
    assert_eq!(
        dispatch_builtin_tool(&daemon, &agent_b, "akort.browser", read_tab3)
            .await
            .expect_err("mission B cannot invoke tab 3")
            .code(),
        "PERMISSION_DENIED"
    );
    assert_eq!(
        dispatch_builtin_tool(&daemon, &agent_a, "akort.browser", read_tab4)
            .await
            .expect_err("mission A cannot invoke tab 4")
            .code(),
        "PERMISSION_DENIED"
    );

    for id in [&tab3_id, &tab4_id] {
        daemon
            .submit(
                &Actor::owner(),
                v1::UnbindTabRequest {
                    meta: local_meta("desktop-local"),
                    binding_id: id.clone(),
                },
            )
            .await
            .expect("unbind interleaved tab");
    }

    // Interleaved Case 2: newer prompt B answered first while 2 unclaimed tabs exist.
    let (prompt_a3, _) = raised_prompt(&daemon, &call_browser(&daemon, &agent_a, unbound()).await);
    let (prompt_b3, _) = raised_prompt(&daemon, &call_browser(&daemon, &agent_b, unbound()).await);
    let tab5_id = popup_attach(&daemon, "25").await;
    let tab6_id = popup_attach(&daemon, "26").await;

    owner_answers(&daemon, &prompt_b3, "retry").await;
    assert!(
        listed_bindings(&daemon, &agent_b).await.is_empty(),
        "retry with 2 unclaimed tabs must refuse to guess for newer prompt too"
    );
    let (choose_b3, choose_b3_body) =
        raised_prompt(&daemon, &call_browser(&daemon, &agent_b, unbound()).await);
    assert_eq!(choose_b3_body.category, "browser.no_tab_attached");
    assert_eq!(choose_b3_body.title, "Choose a browser tab to attach");
    let tab5_action = akort_daemon_mission::mission::browser_popup_tab_action_id(&tab5_id);
    let tab6_action = akort_daemon_mission::mission::browser_popup_tab_action_id(&tab6_id);
    let b3_action_ids: Vec<&str> = choose_b3_body
        .actions
        .iter()
        .map(|a| a.action_id.as_str())
        .collect();
    assert_eq!(
        b3_action_ids,
        vec![tab5_action.as_str(), tab6_action.as_str(), "retry", "deny"]
    );
    owner_answers(&daemon, &choose_b3, &tab6_action).await;
    let b_second = listed_bindings(&daemon, &agent_b).await;
    assert_eq!(b_second.len(), 1, "{b_second:?}");
    assert_eq!(b_second[0]["binding_id"], tab6_id.as_str());

    owner_answers(&daemon, &prompt_a3, "retry").await;
    assert!(
        listed_bindings(&daemon, &agent_a).await.is_empty(),
        "retry on older prompt must still require explicit choice for the remaining tab"
    );
    let (choose_a3, choose_a3_body) =
        raised_prompt(&daemon, &call_browser(&daemon, &agent_a, unbound()).await);
    assert_eq!(choose_a3_body.title, "Choose a browser tab to attach");
    assert_eq!(
        choose_a3_body
            .actions
            .iter()
            .map(|a| a.action_id.as_str())
            .collect::<Vec<_>>(),
        vec![tab5_action.as_str(), "retry", "deny"]
    );
    owner_answers(&daemon, &choose_a3, &tab5_action).await;
    let a_second = listed_bindings(&daemon, &agent_a).await;
    assert_eq!(a_second.len(), 1, "{a_second:?}");
    assert_eq!(a_second[0]["binding_id"], tab5_id.as_str());

    let read_tab5 = json!({ "tool": "get_page_text", "binding": a_second[0] });
    let read_tab6 = json!({ "tool": "get_page_text", "binding": b_second[0] });
    assert_eq!(
        call_browser(&daemon, &agent_a, read_tab5.clone()).await["outcome"],
        "ok"
    );
    assert_eq!(
        call_browser(&daemon, &agent_b, read_tab6.clone()).await["outcome"],
        "ok"
    );
    assert_eq!(
        dispatch_builtin_tool(&daemon, &agent_b, "akort.browser", read_tab5)
            .await
            .expect_err("mission B cannot invoke tab 5")
            .code(),
        "PERMISSION_DENIED"
    );
    assert_eq!(
        dispatch_builtin_tool(&daemon, &agent_a, "akort.browser", read_tab6)
            .await
            .expect_err("mission A cannot invoke tab 6")
            .code(),
        "PERMISSION_DENIED"
    );
    daemon.shutdown();
}

#[tokio::test]
async fn single_tab_two_prompts_never_steals_on_retry_and_surfaces_stale_selection() {
    let dir = TempDir::new("browser-popup-single-tab-two-prompts");
    let daemon = open_seeded(&dir);
    let _executor = crate::browser::register_browser_executor(&daemon, Arc::new(EchoBrowser));
    let authority = McpTokenAuthority::new().expect("authority");
    let agent_a = agent_actor(&daemon, &authority, ids::AGENT_MAP_VIEW, "lead").await;
    let agent_b = agent_actor_in_mission(
        &daemon,
        &authority,
        "agent-sr-root",
        ids::MISSION_SEARCH,
        "lead",
    )
    .await;
    let unbound = || json!({ "tool": "get_page_text" });

    let (prompt_a, _) = raised_prompt(&daemon, &call_browser(&daemon, &agent_a, unbound()).await);
    let (prompt_b, _) = raised_prompt(&daemon, &call_browser(&daemon, &agent_b, unbound()).await);
    let tab1_id = popup_attach(&daemon, "31").await;
    let tab1_action = akort_daemon_mission::mission::browser_popup_tab_action_id(&tab1_id);

    owner_answers(&daemon, &prompt_b, "retry").await;
    assert!(
        listed_bindings(&daemon, &agent_b).await.is_empty(),
        "generic retry on mission B must not steal the single unclaimed tab"
    );
    let (picker_b, picker_b_body) =
        raised_prompt(&daemon, &call_browser(&daemon, &agent_b, unbound()).await);
    assert_eq!(picker_b_body.title, "Choose a browser tab to attach");
    assert_eq!(
        picker_b_body
            .actions
            .iter()
            .map(|a| a.action_id.as_str())
            .collect::<Vec<_>>(),
        vec![tab1_action.as_str(), "retry", "deny"]
    );
    assert_eq!(
        picker_b_body.actions[0].style,
        Some(v1::PromptActionStyle::Secondary as i32)
    );

    owner_answers(&daemon, &prompt_a, "retry").await;
    let (picker_a, picker_a_body) =
        raised_prompt(&daemon, &call_browser(&daemon, &agent_a, unbound()).await);
    assert_eq!(picker_a_body.title, "Choose a browser tab to attach");
    owner_answers(&daemon, &picker_a, &tab1_action).await;
    let a_bindings = listed_bindings(&daemon, &agent_a).await;
    assert_eq!(a_bindings.len(), 1, "{a_bindings:?}");
    assert_eq!(a_bindings[0]["binding_id"], tab1_id.as_str());

    let stale = owner_answers_receipt(&daemon, &picker_b, &tab1_action).await;
    assert_eq!(
        stale.phase,
        Some(v1::ReceiptPhase::Rejected as i32),
        "{stale:?}"
    );
    assert_eq!(
        stale.issue.as_ref().and_then(|i| i.code),
        Some(v1::IssueCode::NotFound as i32),
        "{stale:?}"
    );
    let still_open = daemon
        .read(|state| state.get::<v1::OwnerRequest>(&picker_b).cloned())
        .expect("picker B row");
    assert!(
        still_open.resolution.is_none(),
        "stale tab selection must leave picker prompt open"
    );
    assert!(listed_bindings(&daemon, &agent_b).await.is_empty());

    owner_answers(&daemon, &picker_b, "retry").await;
    let resolved = daemon
        .read(|state| state.get::<v1::OwnerRequest>(&picker_b).cloned())
        .expect("picker B resolved");
    assert!(resolved.resolution.is_some());
    daemon.shutdown();
}

#[tokio::test]
async fn popup_picker_labels_and_details_distinguish_same_origin_and_tab_across_profiles() {
    let dir = TempDir::new("browser-popup-profile-labels");
    let daemon = open_seeded(&dir);
    let _executor = crate::browser::register_browser_executor(&daemon, Arc::new(EchoBrowser));
    let authority = McpTokenAuthority::new().expect("authority");
    let agent = agent_actor(&daemon, &authority, ids::AGENT_MAP_VIEW, "lead").await;

    let work_id = popup_attach_in_profile(
        &daemon,
        "work",
        "12",
        v1::ExternalOriginApproval::NotRequired,
    )
    .await;
    let personal_id = popup_attach_in_profile(
        &daemon,
        "personal",
        "12",
        v1::ExternalOriginApproval::NotRequired,
    )
    .await;

    let (_, picker) = raised_prompt(
        &daemon,
        &call_browser(&daemon, &agent, json!({ "tool": "get_page_text" })).await,
    );
    assert_eq!(picker.category, "browser.no_tab_attached");
    assert_eq!(picker.title, "Choose a browser tab to attach");
    let work_action_id = akort_daemon_mission::mission::browser_popup_tab_action_id(&work_id);
    let personal_action_id =
        akort_daemon_mission::mission::browser_popup_tab_action_id(&personal_id);
    let work_btn = picker
        .actions
        .iter()
        .find(|a| a.action_id == work_action_id)
        .expect("work button");
    let personal_btn = picker
        .actions
        .iter()
        .find(|a| a.action_id == personal_action_id)
        .expect("personal button");

    assert_ne!(work_btn.label, personal_btn.label);
    assert!(work_btn.label.contains("work"), "{}", work_btn.label);
    assert!(
        personal_btn.label.contains("personal"),
        "{}",
        personal_btn.label
    );
    assert!(work_btn.label.len() <= akort_proto::MAX_ACTION_PROMPT_ACTION_LABEL_BYTES);
    assert!(personal_btn.label.len() <= akort_proto::MAX_ACTION_PROMPT_ACTION_LABEL_BYTES);
    assert_eq!(
        work_btn.style,
        Some(v1::PromptActionStyle::Secondary as i32)
    );
    assert_eq!(
        personal_btn.style,
        Some(v1::PromptActionStyle::Secondary as i32)
    );
    assert!(
        picker.details.iter().any(|d| d.value.contains("work")),
        "details should include work profile: {:?}",
        picker.details
    );
    assert!(
        picker.details.iter().any(|d| d.value.contains("personal")),
        "details should include personal profile: {:?}",
        picker.details
    );
    daemon.shutdown();
}

/// A role refused by policy gets `PERMISSION_DENIED` without the owner ever seeing a prompt.
#[tokio::test]
async fn browser_calls_refused_by_role_never_prompt() {
    let dir = TempDir::new("browser-role-quiet");
    let daemon = open_seeded(&dir);
    let authority = McpTokenAuthority::new().expect("authority");
    let before = owner_request_count(&daemon);
    for (agent, role, tool) in [
        (ids::AGENT_MAP_VIEW, "researcher", "navigate"),
        (ids::AGENT_EVENTS, "watcher", "tabs_context"),
    ] {
        let actor = agent_actor(&daemon, &authority, agent, role).await;
        let refused = dispatch_mcp_tool(
            &daemon,
            &actor,
            McpTool::Browser,
            Access::Full,
            &json!({ "tool": tool, "arguments": { "url": "https://app.test/" } }),
        )
        .await
        .expect_err("role refused at the service");
        assert_eq!(refused.code(), "PERMISSION_DENIED", "{role}: {refused}");
    }
    assert_eq!(owner_request_count(&daemon), before);
    daemon.shutdown();
}
