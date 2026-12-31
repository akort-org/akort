use std::collections::BTreeSet;
use std::sync::Arc;

use akort_daemon_plan_engine::plan_engine;
use akort_proto::v1;
use serde_json::{Value, json};

use crate::clock::ManualClock;
use crate::daemon::{Actor, AkortDaemon, DaemonConfig};
use crate::fixture::{at, ids};
use crate::mcp::McpError;
use crate::mcp::catalog::{Access, McpTool};
use crate::mcp::tools::handlers::action_table::{
    ActionSpec, classify_call, default_action, enforce_access, tool_actions, write_action,
};
use crate::mcp::tools::handlers::lane::attach_not_launched;
use crate::mcp::tools::handlers::{dispatch_mcp_tool, payload_is_error};
use crate::mcp::tools::labels::receipt_to_json;

pub(crate) fn open_daemon(label: &str) -> (Arc<AkortDaemon>, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "akort-mcp-dispatch-{label}-{}",
        uuid::Uuid::now_v7()
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    let daemon = crate::daemon::test_support::template::open(
        DaemonConfig::new(&dir)
            .with_clock(Arc::new(ManualClock::new(at(10, 50))))
            .with_atlas_seed(),
    )
    .expect("open seeded daemon");
    (daemon, dir)
}

fn classify(tool: McpTool, args: Value) -> Result<ActionSpec, McpError> {
    classify_call(tool, args.as_object().expect("object"))
}

#[test]
fn read_only_access_rejects_every_mutating_action() {
    for tool in McpTool::ALL {
        let Some(table) = tool_actions(tool) else {
            let spec = write_action(tool.name());
            assert!(enforce_access(tool, Access::ReadOnly, spec).is_err());
            continue;
        };
        for spec in table {
            let outcome = enforce_access(tool, Access::ReadOnly, *spec);
            let denied = spec.mutating || spec.full_only;
            assert_eq!(outcome.is_err(), denied, "{} {}", tool.name(), spec.name);
            if let Err(err) = outcome {
                assert_eq!(err.code(), "PERMISSION_DENIED");
            }
            assert_eq!(
                enforce_access(tool, Access::ReadOnlyGrantable, *spec).is_err(),
                denied
            );
        }
    }
}

#[test]
fn an_accepted_run_ready_names_the_nodes_it_did_not_launch() {
    let reply_of = |kind: &str, id: &str, count: u64| {
        let blockers = v1::Ref {
            kind: kind.into(),
            id: id.into(),
            ..Default::default()
        };
        let receipt = v1::Receipt {
            phase: Some(v1::ReceiptPhase::Accepted as i32),
            revision: 1,
            issue: Some(crate::error::gate_blocked(blockers, count).into_issue()),
            ..Default::default()
        };
        let (mut payload, is_error) = receipt_to_json(&receipt);
        assert!(!is_error);
        attach_not_launched(&receipt, &mut payload);
        payload
    };
    let reply = |id: &str, count| reply_of(plan_engine::DESIGN_VERIFICATION_BUDGET, id, count);
    let reason = "design verification budget reached; run these nodes again";
    assert_eq!(
        reply(r#"["n1","n2"]"#, 2)["not_launched"],
        json!([
            { "node_id": "n1", "reason": reason },
            { "node_id": "n2", "reason": reason },
        ])
    );
    assert_eq!(
        reply(r#"["a,b"]"#, 1)["not_launched"],
        json!([{ "node_id": "a,b", "reason": reason }])
    );
    let unreadable = reply("n1,n2", 2);
    assert_eq!(unreadable.get("not_launched"), None);
    let error = unreadable["not_launched_error"].as_str().expect("error");
    assert!(error.contains("n1,n2"), "{error}");
    assert!(error.contains("design verification budget"), "{error}");

    let owner = plan_engine::RUN_READY_OWNER_UNAVAILABLE;
    let left = reply_of(owner, r#"["n3"]"#, 1);
    assert_eq!(left["not_launched"][0]["node_id"], "n3");
    let reason = left["not_launched"][0]["reason"].as_str().expect("reason");
    assert!(reason.contains("once the owner is resumed"), "{reason}");
    let unreadable = reply_of(owner, "n3", 1);
    let error = unreadable["not_launched_error"].as_str().expect("error");
    assert!(
        error.contains("owners") && !error.contains("design"),
        "{error}"
    );
    let other = reply_of("another_kind", r#"["n4"]"#, 1);
    assert_eq!(other.get("not_launched"), None);

    let mut plain = json!({});
    attach_not_launched(&v1::Receipt::default(), &mut plain);
    assert_eq!(plain, json!({}));
}

#[test]
fn docs_list_stale_is_excluded_from_read_only_access() {
    let stale = classify(McpTool::Docs, json!({ "action": "list_stale" })).expect("stale");
    let read = classify(McpTool::Docs, json!({ "action": "search" })).expect("search");
    for access in [Access::ReadOnly, Access::ReadOnlyGrantable] {
        let denied = enforce_access(McpTool::Docs, access, stale).expect_err("stale denied");
        assert_eq!(denied.code(), "PERMISSION_DENIED");
        assert!(enforce_access(McpTool::Docs, access, read).is_ok());
    }
    assert!(enforce_access(McpTool::Docs, Access::Full, stale).is_ok());
}

#[test]
fn update_only_findings_reject_triage_but_allow_update() {
    let triage = classify(McpTool::FindingManage, json!({ "action": "triage" })).expect("triage");
    let update = classify(McpTool::FindingManage, json!({ "action": "update" })).expect("update");
    let denied = enforce_access(McpTool::FindingManage, Access::UpdateOnly, triage)
        .expect_err("triage denied");
    assert_eq!(denied.code(), "PERMISSION_DENIED");
    assert!(enforce_access(McpTool::FindingManage, Access::UpdateOnly, update).is_ok());
    assert!(enforce_access(McpTool::FindingManage, Access::Full, triage).is_ok());
}

#[test]
fn root_only_actions_are_denied_below_full_access() {
    for (tool, action) in [
        (McpTool::PlanManage, "review_delta"),
        (McpTool::PlanManage, "compact_plan"),
        (McpTool::AgentControl, "stop_all"),
    ] {
        let spec = classify(tool, json!({ "action": action })).expect("spec");
        assert!(enforce_access(tool, Access::Subtree, spec).is_err());
        assert!(enforce_access(tool, Access::DirectDescendants, spec).is_err());
        assert!(enforce_access(tool, Access::Full, spec).is_ok());
    }
    let edit = classify(McpTool::PlanManage, json!({ "action": "edit_node" })).expect("edit");
    assert!(enforce_access(McpTool::PlanManage, Access::Subtree, edit).is_ok());
    assert!(enforce_access(McpTool::PlanManage, Access::ReadOnly, edit).is_err());
}

#[test]
fn action_enum_is_validated_with_tool_defaults() {
    assert!(matches!(
        classify(McpTool::PlanManage, json!({})),
        Err(McpError::InvalidArgument(_))
    ));
    assert!(matches!(
        classify(McpTool::PlanManage, json!({ "action": "nope" })),
        Err(McpError::InvalidArgument(_))
    ));
    assert_eq!(
        classify(McpTool::SubtreeRead, json!({}))
            .expect("default")
            .name,
        "subtree"
    );
    let verify = classify(McpTool::LaneVerify, json!({})).expect("default verify");
    assert_eq!(verify.name, "verify");
    assert!(enforce_access(McpTool::LaneVerify, Access::ReadOnly, verify).is_err());
    let attest =
        classify(McpTool::LaneVerify, json!({ "action": "get_attestation" })).expect("attestation");
    assert!(enforce_access(McpTool::LaneVerify, Access::ReadOnly, attest).is_ok());
    assert!(
        !classify(McpTool::SubtreeRead, json!({}))
            .expect("read")
            .mutating
    );
    assert!(
        classify(McpTool::StageUpdate, json!({}))
            .expect("write")
            .mutating
    );
}

#[test]
fn every_merged_tool_has_a_unique_action_table() {
    for tool in McpTool::ALL {
        if let Some(table) = tool_actions(tool) {
            let names: BTreeSet<_> = table.iter().map(|spec| spec.name).collect();
            assert_eq!(names.len(), table.len(), "{}", tool.name());
            if let Some(default) = default_action(tool) {
                assert!(names.contains(default), "{}", tool.name());
            }
        }
    }
}

#[test]
fn payload_is_error_reads_rejected_and_failed_phases() {
    assert!(payload_is_error(&json!({ "phase": "rejected" })));
    assert!(payload_is_error(&json!({ "phase": "failed" })));
    assert!(!payload_is_error(&json!({ "phase": "completed" })));
    assert!(!payload_is_error(&json!({ "nodes": [] })));
}

#[tokio::test]
async fn wave_members_list_for_a_lead_narrowed_to_wave_manage_on_both_transports() {
    use crate::mcp::auth::{McpTokenAuthority, MintTokenSpec};
    use akort_rpc::v1::tree_service_server::TreeService;
    let (daemon, dir) = open_daemon("wave-members");
    let authority = McpTokenAuthority::new().expect("authority");
    let mut bearers = Vec::new();
    daemon
        .host(|tx| {
            let r#ref = Some(tx.make_ref("waves", "wave-lead", 1));
            tx.put(v1::Wave {
                r#ref,
                parent_id: ids::AGENT_LOCATION_STREAM.into(),
                ..Default::default()
            });
            let mut member = tx
                .get::<v1::Agent>(ids::AGENT_EVENTS)
                .cloned()
                .expect("seeded member");
            member.wave_id = Some("wave-lead".into());
            tx.put(member);
            Ok(())
        })
        .await
        .expect("host")
        .expect("put wave");
    for agent_id in [ids::AGENT_LOCATION_STREAM, ids::AGENT_CLIENT] {
        crate::mcp::tools::test_support::install_live_pin(&daemon, agent_id).await;
        let minted = authority
            .mint_agent_token(
                &daemon,
                MintTokenSpec {
                    agent_id: agent_id.into(),
                    role_key: "lead".into(),
                    mission_id: ids::MISSION_LIVE.into(),
                    owner_epoch: 1,
                    pin_generation: daemon.read(move |state| {
                        state
                            .get::<v1::Pin>(agent_id)
                            .map_or(0, |pin| pin.generation)
                    }),
                },
            )
            .await
            .expect("mint lead");
        bearers.push(minted.bearer().to_owned());
    }
    let narrowed = json!({ "allowed_builtin_tools": ["wave_manage"] }).to_string();
    daemon
        .host(move |tx| {
            crate::storage::set_meta(
                tx.sql,
                &format!(
                    "{}lead",
                    akort_daemon_mission::harness::ROLE_CONFIG_META_PREFIX
                ),
                &narrowed,
            )
            .map_err(|_| crate::error::issue(v1::IssueCode::Unsupported))?;
            Ok(())
        })
        .await
        .expect("host")
        .expect("narrow lead");
    let owner_members = 1;
    let args = json!({ "action": "list_members", "wave_id": "wave-lead" });
    let service = crate::server::AkortService::new(daemon.clone());
    let grpc = |bearer: &str| {
        let mut request = tonic::Request::new(v1::ListWaveMembersRequest {
            wave_id: "wave-lead".into(),
            ..Default::default()
        });
        request.metadata_mut().insert(
            crate::server::CREDENTIAL_HEADER,
            tonic::metadata::MetadataValue::try_from(bearer).expect("metadata"),
        );
        request
    };

    let own = authority
        .verify_agent_token(&daemon, &bearers[0])
        .await
        .expect("verify own-wave lead");
    let listed = dispatch_mcp_tool(&daemon, &own, McpTool::WaveManage, Access::Full, &args)
        .await
        .expect("lead lists its own wave");
    let members = listed["members"]
        .as_array()
        .or_else(|| listed["result"]["members"].as_array())
        .expect("members array");
    assert_eq!(members.len(), owner_members);
    let rows = service
        .list_wave_members(grpc(&bearers[0]))
        .await
        .expect("grpc lead lists its own wave")
        .into_inner()
        .rows;
    assert_eq!(rows.len(), owner_members);

    let foreign = authority
        .verify_agent_token(&daemon, &bearers[1])
        .await
        .expect("verify sibling lead");
    dispatch_mcp_tool(&daemon, &foreign, McpTool::WaveManage, Access::Full, &args)
        .await
        .expect_err("a lead cannot list a sibling's wave");
    assert_eq!(
        service
            .list_wave_members(grpc(&bearers[1]))
            .await
            .expect_err("grpc denies a sibling's wave")
            .code(),
        tonic::Code::PermissionDenied
    );
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn footnote2_ancestors_omit_agents_above_the_caller() {
    use crate::mcp::auth::{McpTokenAuthority, MintTokenSpec};
    let (daemon, dir) = open_daemon("ancestors");
    crate::mcp::tools::test_support::install_live_pin(&daemon, ids::AGENT_EVENTS).await;
    let authority = McpTokenAuthority::new().expect("authority");
    let minted = authority
        .mint_agent_token(
            &daemon,
            MintTokenSpec {
                agent_id: ids::AGENT_EVENTS.into(),
                role_key: "lead".into(),
                mission_id: ids::MISSION_LIVE.into(),
                owner_epoch: 1,
                pin_generation: daemon.read(|state| {
                    state
                        .get::<v1::Pin>(ids::AGENT_EVENTS)
                        .map_or(0, |pin| pin.generation)
                }),
            },
        )
        .await
        .expect("mint lead");
    let lead = authority
        .verify_agent_token(&daemon, minted.bearer())
        .await
        .expect("verify lead");
    let args = json!({ "action": "ancestors", "agent_id": ids::AGENT_REPLAY_TESTS });
    let ids_of = |payload: &Value| -> Vec<String> {
        payload["result"]["ancestors"]
            .as_array()
            .or_else(|| payload["ancestors"].as_array())
            .expect("ancestors array")
            .iter()
            .map(|a| a["agent_id"].as_str().expect("agent id").to_owned())
            .collect()
    };
    let owner_view = dispatch_mcp_tool(
        &daemon,
        &Actor::owner(),
        McpTool::SubtreeRead,
        Access::Full,
        &args,
    )
    .await
    .expect("owner ancestors");
    assert_eq!(
        ids_of(&owner_view),
        [
            ids::AGENT_EVENTS,
            ids::AGENT_LOCATION_STREAM,
            ids::AGENT_COORDINATOR
        ]
    );
    let lead_view = dispatch_mcp_tool(&daemon, &lead, McpTool::SubtreeRead, Access::Full, &args)
        .await
        .expect("lead ancestors of its direct child");
    assert_eq!(ids_of(&lead_view), [ids::AGENT_EVENTS]);
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn dispatch_enforces_access_before_touching_the_daemon() {
    let (daemon, dir) = open_daemon("access");
    let owner = Actor::owner();
    let denied = dispatch_mcp_tool(
        &daemon,
        &owner,
        McpTool::PlanManage,
        Access::ReadOnly,
        &json!({ "action": "edit_node", "node_id": ids::NODE_MAP_VIEW }),
    )
    .await
    .expect_err("read-only cannot edit");
    assert_eq!(denied.code(), "PERMISSION_DENIED");
    let denied = dispatch_mcp_tool(
        &daemon,
        &owner,
        McpTool::FindingManage,
        Access::UpdateOnly,
        &json!({ "action": "triage", "finding_id": "f", "expected_revision": 1, "disposition": "fix_now" }),
    )
    .await
    .expect_err("update-only cannot triage");
    assert_eq!(denied.code(), "PERMISSION_DENIED");
    let invalid = dispatch_mcp_tool(
        &daemon,
        &owner,
        McpTool::PlanManage,
        Access::Full,
        &json!({ "action": "explode" }),
    )
    .await
    .expect_err("unknown action");
    assert_eq!(invalid.code(), "INVALID_ARGUMENT");
    daemon.shutdown();
    let _ = std::fs::remove_dir_all(dir);
}
