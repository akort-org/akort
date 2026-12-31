use akort_daemon_authz::authz::CanonicalRole;
use akort_proto::v1;
use serde_json::{Value, json};

use super::{LEAD, agent, lane, meta, open, rail_for, seed, view};
use crate::daemon::Actor;
use crate::fixture::ids;
use crate::mcp::McpError;
use crate::mcp::advisories::{DirectWorkThreshold, LeadDelegationNudge};
use crate::mcp::catalog::{McpTool, NextStep, tool_access};
use crate::mcp::preamble::{DocHint, DocKind};
use crate::mcp::tools::next_step::{
    MAX_HINT_BYTES, RailView, rail, with_invariant_docs, with_nudge,
};
use crate::storage::Tx;

type Phase = (&'static str, fn(&mut Tx));

fn role_agent(role: CanonicalRole) -> String {
    match role {
        CanonicalRole::Root => ids::AGENT_COORDINATOR.into(),
        other => format!("agent-rt-{}", other.as_str()),
    }
}

/// A recommendation that dispatch rejects as invalid (including a missing required argument), unsupported or denied is a rail defect.
fn rail_defect(outcome: &Result<Value, McpError>) -> Option<String> {
    match outcome {
        Err(err)
            if matches!(
                err.code(),
                "INVALID_ARGUMENT" | "PERMISSION_DENIED" | "UNSUPPORTED"
            ) =>
        {
            Some(err.to_string())
        }
        Ok(payload) if super::super::handlers::payload_is_error(payload) => {
            match payload.pointer("/issue/code").and_then(Value::as_str) {
                Some(
                    "ISSUE_CODE_INVALID_ARGUMENT"
                    | "ISSUE_CODE_PERMISSION_DENIED"
                    | "ISSUE_CODE_UNSUPPORTED",
                ) => Some(payload.to_string()),
                _ => None,
            }
        }
        _ => None,
    }
}

#[tokio::test]
async fn every_recommended_call_round_trips_through_dispatch_for_every_role() {
    use super::super::handlers::dispatch_mcp_tool;
    use crate::mcp::auth::{McpTokenAuthority, MintTokenSpec};

    let (_dir, daemon) = open();
    let idle = "agent-rt-idle";
    daemon
        .host(move |tx| {
            for role in CanonicalRole::ALL {
                let id = role_agent(role);
                let parent = match role {
                    CanonicalRole::Root => None,
                    CanonicalRole::SubCoordinator | CanonicalRole::Lead => {
                        Some(ids::AGENT_COORDINATOR.to_owned())
                    }
                    _ => Some(role_agent(CanonicalRole::Lead)),
                };
                if role != CanonicalRole::Root {
                    let mut row = agent(
                        &id,
                        parent.as_deref().unwrap_or_default(),
                        role.as_str(),
                        v1::AgentState::Running,
                    );
                    row.parent_id = parent;
                    tx.internal()
                        .agents
                        .entry(id.clone())
                        .or_default()
                        .mission_id = ids::MISSION_LIVE.into();
                    tx.put(row);
                }
                super::super::test_support::install_pin(tx, &id);
                let lane_id = format!("lane-rt-{}", role.as_str());
                tx.internal()
                    .nodes
                    .insert(lane_id.clone(), meta(false, true, None));
                tx.put(lane(&lane_id, &id));
            }
            let row = agent(
                idle,
                &role_agent(CanonicalRole::Lead),
                "implementer",
                v1::AgentState::Queued,
            );
            tx.internal()
                .agents
                .entry(idle.into())
                .or_default()
                .mission_id = ids::MISSION_LIVE.into();
            tx.put(row);
            super::super::test_support::install_pin(tx, idle);
            tx.internal()
                .nodes
                .insert("lane-rt-idle".into(), meta(false, false, None));
            tx.put(lane("lane-rt-idle", idle));
            Ok(())
        })
        .await
        .expect("host")
        .expect("seed roles");

    let authority = McpTokenAuthority::new().expect("authority");
    let mut actors = Vec::new();
    for role in CanonicalRole::ALL {
        let id = role_agent(role);
        let minted = authority
            .mint_agent_token(
                &daemon,
                MintTokenSpec {
                    agent_id: id.clone(),
                    role_key: role.as_str().into(),
                    mission_id: ids::MISSION_LIVE.into(),
                    owner_epoch: 1,
                    pin_generation: daemon
                        .read(|state| state.get::<v1::Pin>(&id).map_or(0, |pin| pin.generation)),
                },
            )
            .await
            .expect("mint");
        actors.push((
            role,
            id,
            authority
                .verify_agent_token(&daemon, minted.bearer())
                .await
                .expect("verify"),
        ));
    }

    let phases: [Phase; 5] = [
        ("unverified lanes", |_| {}),
        ("verified lanes", |tx| {
            tx.internal().nodes.for_each_mut(|_, node| {
                node.attestation = meta(false, true, Some("sha1")).attestation;
            });
        }),
        ("approved lanes", |tx| {
            for id in tx.internal().nodes.keys().cloned().collect::<Vec<_>>() {
                if let Some(mut node) = tx.get::<v1::PlanNode>(&id).cloned() {
                    node.verdict = Some(v1::Verdict::Approve as i32);
                    node.reviewed_sha = Some("sha1".into());
                    tx.put(node);
                }
            }
        }),
        ("ready node", |tx| {
            tx.internal().nodes.for_each_mut(|id, node| {
                node.done = id != "lane-rt-idle";
                if id == "lane-rt-idle" {
                    // Unattested and idle, so coordinators reach `run_ready` rather than `mark_done`.
                    node.attestation = None;
                }
            });
        }),
        ("untriaged finding", |tx| {
            tx.put(v1::Finding {
                r#ref: Some(tx.make_ref("findings", "finding-rt-1", 1)),
                lane_id: "lane-rt-idle".into(),
                kind: Some(v1::FollowUpKind::default() as i32),
                summary: "x".into(),
                ..Default::default()
            });
        }),
    ];

    let files: Vec<String> = (0..6).map(|i| format!("src/f{i}.rs")).collect();
    let errors = [
        McpError::InvalidArgument("x".into()),
        McpError::PermissionDenied("x".into()),
        McpError::GateBlocked("x".into()),
        McpError::from(tonic::Status::failed_precondition(
            v1::IssueCode::PlanUnreviewed.as_str_name(),
        )),
    ];

    let narrowed = super::super::RoleSurface {
        allowed_builtin_tools: Some(vec!["plan_read".to_owned()]),
        custom_roles: Vec::new(),
    };
    let mut views: Vec<(CanonicalRole, &str, Option<&[String]>)> = actors
        .iter()
        .map(|(role, id, _)| (*role, id.as_str(), None))
        .collect();
    let lead_id = role_agent(CanonicalRole::Lead);
    views.push((
        CanonicalRole::Lead,
        &lead_id,
        narrowed.allowed_builtin_tools.as_deref(),
    ));

    let mut emitted = 0;
    let mut narrowed_emitted = 0;
    let mut ran_ready = 0;
    let mut seen = std::collections::BTreeSet::new();
    for (label, apply) in phases {
        daemon
            .host(move |tx| {
                apply(tx);
                Ok(())
            })
            .await
            .expect("host")
            .expect("apply phase");
        let mut steps = Vec::new();
        for &(role, id, allow) in &views {
            let rail_view = RailView {
                allow,
                ..view(id, role)
            };
            let role = (role, allow.is_some());
            daemon.read(|state| {
                steps.push((role, rail(state, &rail_view, None, Ok(&json!({})))));
                for err in &errors {
                    steps.push((
                        role,
                        rail(state, &rail_view, Some(McpTool::Implement), Err(err)),
                    ));
                }
                let slice_rejection = super::super::actions::check_slice(
                    json!({ "parent_id": id, "task": "t" }).as_object().unwrap(),
                    &files,
                )
                .expect("check")
                .expect("typed rejection payload");
                steps.push((
                    role,
                    rail(
                        state,
                        &rail_view,
                        Some(McpTool::Implement),
                        Ok(&slice_rejection),
                    ),
                ));
            });
        }
        for ((role, is_narrowed), step) in steps {
            let Some(name) = step.recommended_tool.as_deref() else {
                continue;
            };
            let tool = McpTool::from_name(name).expect("recommended tool exists");
            let args = step.recommended_args.clone().unwrap_or_else(|| json!({}));
            let key = (
                role.as_str(),
                is_narrowed,
                label,
                name.to_owned(),
                args.to_string(),
            );
            if !seen.insert(key) {
                continue;
            }
            let (_, _, actor) = actors.iter().find(|(r, ..)| *r == role).unwrap();
            let access = if is_narrowed {
                let action = args.get("action").and_then(Value::as_str);
                super::super::authorize_call(Some((role, &narrowed)), tool, action).unwrap_or_else(
                    |err| {
                        panic!("{label}: narrowed lead recommended denied {name} {args}: {err:?}")
                    },
                )
            } else {
                tool_access(role, tool).expect("rail recommends only visible tools")
            };
            let outcome = dispatch_mcp_tool(&daemon, actor, tool, access, &args).await;
            assert_eq!(
                rail_defect(&outcome),
                None,
                "{label}: {} recommended {name} {args}: {outcome:?}",
                role.as_str()
            );
            if args.get("action").and_then(Value::as_str) == Some("run_ready") {
                let payload = outcome.as_ref().expect("run_ready dispatches");
                assert!(
                    !super::super::handlers::payload_is_error(payload),
                    "{label}: {} run_ready {args}: {payload}",
                    role.as_str()
                );
                ran_ready += 1;
            }
            emitted += 1;
            narrowed_emitted += usize::from(is_narrowed);
        }
    }
    assert!(emitted > 20, "the rail exercised too few calls: {emitted}");
    assert!(ran_ready > 0, "no coordinator was steered to run_ready");
    assert!(narrowed_emitted > 0, "the narrowed lead was never steered");
    daemon.shutdown();
}

#[tokio::test]
async fn nudge_and_invariant_docs_decorate_the_rail_compactly() {
    let (_dir, daemon) = open();
    let lead = Actor::agent("tok-lead", LEAD, "lead", ids::MISSION_LIVE, 1, 0);
    let base = NextStep {
        hint: "no pending plan obligations".into(),
        ..Default::default()
    };
    let nudge = LeadDelegationNudge {
        agent_id: LEAD.into(),
        threshold: DirectWorkThreshold::FileEdits,
    };
    let step = with_nudge(&daemon, &lead, base.clone(), &nudge).await;
    assert!(step.hint.starts_with("lead_delegation_nudge:"));
    assert_eq!(step.recommended_tool.as_deref(), Some("akort.implement"));
    assert!(step.hint.len() <= MAX_HINT_BYTES);

    let narrowed = json!({ "allowed_builtin_tools": ["plan_read"] }).to_string();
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
    let gated = with_nudge(&daemon, &lead, base.clone(), &nudge).await;
    assert!(gated.hint.starts_with("lead_delegation_nudge:"));
    assert_eq!(
        gated.recommended_tool, None,
        "narrowed lead cannot implement"
    );
    daemon.shutdown();

    let hints = [
        DocHint {
            id: "doc-b".into(),
            summary: "bg".into(),
            kind: DocKind::Background,
        },
        DocHint {
            id: "doc-inv".into(),
            summary: "never block".into(),
            kind: DocKind::Invariant,
        },
    ];
    let step = with_invariant_docs(base.clone(), &hints);
    assert_eq!(
        step.hint,
        "no pending plan obligations | kind=invariant docs: doc-inv"
    );
    assert_eq!(with_invariant_docs(base.clone(), &hints[..1]), base);
}

#[tokio::test]
async fn open_stage_check_outranks_unverified_owned_lane() {
    let (_dir, daemon) = open();
    seed(
        &daemon,
        v1::AgentState::Running,
        vec![(lane("lane-ns-owned", LEAD), meta(false, true, None))],
    )
    .await;
    daemon
        .host(|tx| {
            tx.put(v1::Stage {
                r#ref: Some(tx.make_ref("stages", "stage-ns-1", 1)),
                owner: Some(tx.make_ref("agents", LEAD, 1)),
                ordinal: 0,
                name: "Pre-delegate".into(),
                ..Default::default()
            });
            tx.put(v1::StageCheck {
                r#ref: Some(tx.make_ref("stage_checks", "check-ns-1", 1)),
                stage_id: "stage-ns-1".into(),
                ordinal: 0,
                name: "stage_gate".into(),
                expected_kind: "artifact".into(),
                required: true,
                satisfied: false,
                ..Default::default()
            });
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();

    let lead = rail_for(&daemon, LEAD, CanonicalRole::Lead, None);
    assert_eq!(lead.recommended_tool.as_deref(), Some("akort.stage_update"));
    assert_eq!(
        lead.recommended_args,
        Some(json!({ "check_id": "check-ns-1" }))
    );

    daemon
        .host(|tx| {
            let mut check = tx.get::<v1::StageCheck>("check-ns-1").cloned().unwrap();
            check.satisfied = true;
            tx.put(check);
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();
    let lead = rail_for(&daemon, LEAD, CanonicalRole::Lead, None);
    assert!(
        lead.hint.contains("lane-ns-owned") && lead.hint.contains("akort.run_tests"),
        "{lead:?}"
    );
    daemon.shutdown();
}

#[tokio::test]
async fn stage_check_unmet_nudge_directs_stage_update_and_mark_done_retry() {
    let (_dir, daemon) = open();
    seed(
        &daemon,
        v1::AgentState::Running,
        vec![(lane("lane-ns-nudge", LEAD), meta(false, true, None))],
    )
    .await;
    daemon
        .host(|tx| {
            tx.put(v1::Stage {
                r#ref: Some(tx.make_ref("stages", "stage-ns-n", 1)),
                owner: Some(tx.make_ref("agents", LEAD, 1)),
                ordinal: 0,
                name: "Complete".into(),
                ..Default::default()
            });
            tx.put(v1::StageCheck {
                r#ref: Some(tx.make_ref("stage_checks", "check-ns-n", 4)),
                stage_id: "stage-ns-n".into(),
                ordinal: 0,
                name: "Lane completion ready".into(),
                expected_kind: "artifact".into(),
                required: true,
                satisfied: false,
                ..Default::default()
            });
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();

    let nudge_payload = json!({
        "phase": "completed",
        "result": { "kind": akort_daemon_mission::mission::control::STAGE_CHECK_UNMET, "id": "lane-ns-nudge" },
    });
    let view = RailView {
        agent_id: LEAD,
        role: CanonicalRole::Lead,
        allow: None,
        mission_id: ids::MISSION_LIVE,
    };
    let step = daemon.read(|state| {
        rail(
            state,
            &view,
            Some(McpTool::LaneComplete),
            Ok(&nudge_payload),
        )
    });
    assert!(step.hint.contains("ACTION REQUIRED (nudge"), "{step:?}");
    assert!(
        step.hint.contains("retry akort.lane_complete(mark_done)"),
        "{step:?}"
    );
    assert_eq!(step.recommended_tool.as_deref(), Some("akort.stage_update"));
    assert_eq!(
        step.recommended_args,
        Some(json!({ "check_id": "check-ns-n", "expected_revision": 4 }))
    );
    daemon.shutdown();
}
