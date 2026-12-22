//! Wave 3C lead scope tools: the scope ledger and lane inspection.

use super::super::*;

const SCOPE_UPDATE_KEYS: &[&str] = &[
    "objective",
    "in_scope",
    "non_goals",
    "locked_decisions",
    "invariants",
    "wave_entry",
    "acceptance_criteria",
];

fn opt_strings(args: &Map<String, Value>, key: &str) -> Result<Option<Vec<String>>, McpError> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => serde_json::from_value(value.clone())
            .map(Some)
            .map_err(|_| McpError::InvalidArgument(format!("{key} must be an array of strings"))),
    }
}

fn parse_criterion_state(raw: &str) -> Result<v1::ScopeCriterionState, McpError> {
    match raw {
        "open" => Ok(v1::ScopeCriterionState::Open),
        "verified" => Ok(v1::ScopeCriterionState::Verified),
        "waived" => Ok(v1::ScopeCriterionState::Waived),
        other => Err(McpError::InvalidArgument(format!(
            "unknown criterion status {other:?}"
        ))),
    }
}

fn criterion_state_label(criterion: &v1::ScopeCriterion) -> &'static str {
    match criterion.state() {
        v1::ScopeCriterionState::Open => "open",
        v1::ScopeCriterionState::Verified => "verified",
        v1::ScopeCriterionState::Waived => "waived",
    }
}

fn parse_criteria(
    args: &Map<String, Value>,
    actor: &Actor,
) -> Result<Vec<v1::ScopeCriterion>, McpError> {
    let Some(raw) = args.get("acceptance_criteria").filter(|v| !v.is_null()) else {
        return Ok(Vec::new());
    };
    let items = raw
        .as_array()
        .ok_or_else(|| McpError::InvalidArgument("acceptance_criteria must be an array".into()))?;
    items
        .iter()
        .map(|item| {
            let item = item.as_object().ok_or_else(|| {
                McpError::InvalidArgument("acceptance_criteria items must be objects".into())
            })?;
            reject_unknown_keys(
                item,
                &[
                    "id",
                    "description",
                    "status",
                    "evidence_ref",
                    "waived_by",
                    "reason",
                ],
            )?;
            let state = opt_str(item, "status")?
                .map(parse_criterion_state)
                .transpose()?
                .unwrap_or(v1::ScopeCriterionState::Open);
            let waived_by = opt_str(item, "waived_by")?
                .or((state == v1::ScopeCriterionState::Waived).then_some(actor.principal.as_str()));
            Ok(v1::ScopeCriterion {
                id: req_str(item, "id")?.to_owned(),
                description: opt_str(item, "description")?.unwrap_or_default().to_owned(),
                state: Some(state as i32),
                evidence_ref: opt_ref(item, "evidence_ref")?,
                waived_by: waived_by.map(str::to_owned),
                reason: opt_str(item, "reason")?.map(str::to_owned),
            })
        })
        .collect()
}

fn scope_patch(args: &Map<String, Value>, actor: &Actor) -> Result<v1::LeadScopePatch, McpError> {
    let list = |key| {
        Ok::<_, McpError>(opt_strings(args, key)?.map(|values| v1::ScopeStringList { values }))
    };
    Ok(v1::LeadScopePatch {
        objective: opt_str(args, "objective")?.map(str::to_owned),
        in_scope: list("in_scope")?,
        non_goals: list("non_goals")?,
        locked_decisions: opt_strings(args, "locked_decisions")?.map(|values| {
            v1::LockedDecisionList {
                values: values
                    .into_iter()
                    .map(|text| v1::LockedDecision {
                        text,
                        adr_ref: None,
                    })
                    .collect(),
            }
        }),
        invariants: list("invariants")?,
        criteria: parse_criteria(args, actor)?,
        wave_journal: opt_str(args, "wave_entry")?
            .map(|summary| v1::WaveJournalEntry {
                wave_id: String::new(),
                summary: summary.to_owned(),
            })
            .into_iter()
            .collect(),
        ..Default::default()
    })
}

fn criterion_json(criterion: &v1::ScopeCriterion) -> Value {
    json!({
        "id": criterion.id,
        "description": criterion.description,
        "status": criterion_state_label(criterion),
        "evidence_ref": criterion.evidence_ref.as_ref().map(JsonRef::from),
        "waived_by": criterion.waived_by,
        "reason": criterion.reason,
    })
}

fn scope_json(scope: &v1::LeadScope) -> Value {
    json!({
        "mission_id": scope.mission_id,
        "agent_id": scope.agent_id,
        "revision": scope.r#ref.as_ref().map_or(0, |r| r.revision),
        "plan_node_id": scope.plan_node_id,
        "objective": scope.objective,
        "in_scope": scope.in_scope,
        "non_goals": scope.non_goals,
        "locked_decisions": scope.locked_decisions.iter().map(|d| &d.text).collect::<Vec<_>>(),
        "invariants": scope.invariants,
        "acceptance_criteria": scope.criteria.iter().map(criterion_json).collect::<Vec<_>>(),
        "wave_journal": scope.wave_journal.iter().map(|e| json!({ "wave_id": e.wave_id, "summary": e.summary })).collect::<Vec<_>>(),
    })
}

/// `akort.scope_manage`: the ledger of `agent_id` (default: the caller) in the caller's mission (or `mission_id`).
pub(in crate::mcp::tools) async fn dispatch_scope_manage(
    daemon: &AkortDaemon,
    actor: &Actor,
    action: &str,
    args: &Map<String, Value>,
    request_id: &str,
) -> Result<(Value, bool), McpError> {
    let mut allowed = vec!["action", "mission_id", "agent_id", "client_request_id"];
    if action == "update" {
        allowed.push("expected_revision");
        allowed.extend_from_slice(SCOPE_UPDATE_KEYS);
    }
    reject_unknown_keys(args, &allowed)?;
    let self_agent = match &actor.kind {
        ActorKind::Agent { agent_id, .. } => Some(agent_id.as_str()),
        ActorKind::Owner | ActorKind::Device => None,
        ActorKind::Bridge { .. } => None,
    };
    let mission_id = opt_str(args, "mission_id")?;
    let ledger_agent = opt_str(args, "agent_id")?.filter(|id| !id.is_empty());
    let target = default_target(
        daemon,
        actor,
        mission_id,
        None,
        None,
        None,
        ledger_agent.or(self_agent),
    );
    match action {
        "update" => {
            let expected_revision = req_u64(args, "expected_revision")?;
            let patch = scope_patch(args, actor)?;
            let receipt = daemon
                .submit(
                    actor,
                    v1::UpdateScopeRequest {
                        meta: build_meta(request_id, actor, target, expected_revision),
                        expected_revision,
                        patch: Some(patch),
                    },
                )
                .await?;
            Ok(receipt_to_json(&receipt))
        }
        "get" | "check_criteria" => {
            let scope = ReadScope::Scope {
                mission_id: target.mission_id.clone(),
                agent_id: target.entity_id.clone(),
            };
            let payload = if action == "get" {
                daemon
                    .read_sql_authorized(actor, scope, move |sql| {
                        plan_engine::scope::get_scope(sql, &target)
                    })
                    .await
                    .map(|scope| scope_json(&scope))?
            } else {
                daemon
                    .read_sql_authorized(actor, scope, move |sql| {
                        plan_engine::scope::check_scope_criteria(sql, &target)
                    })
                    .await
                    .map(|report| {
                        let list = |rows: &[v1::ScopeCriterion]| {
                            rows.iter().map(criterion_json).collect::<Vec<_>>()
                        };
                        json!({
                            "open": list(&report.open),
                            "verified": list(&report.verified),
                            "waived": list(&report.waived),
                            "complete": report.complete,
                        })
                    })?
            };
            Ok((payload, false))
        }
        other => Err(McpError::InvalidArgument(format!(
            "unknown scope_manage action {other:?}"
        ))),
    }
}

fn verification_entry_json(entry: &v1::VerificationEntry) -> Value {
    json!({
        "path": entry.path,
        "change_kind": entry.change_kind,
        "status": entry
            .status
            .and_then(|s| v1::VerificationEntryStatus::try_from(s).ok())
            .map(|s| s.as_str_name()),
        "reason": entry.reason,
    })
}

/// MCP view of the typed `plan_engine::scope::lane_inspect`, plus lane title, findings and PR.
fn lane_inspection_json(
    state: &DaemonState,
    node: &v1::PlanNode,
    inspection: &v1::LaneInspection,
    blockers: Vec<v1::Blocker>,
) -> Value {
    let node_id = node.id.as_str();
    let meta = state.internal.nodes.get(node_id);
    let gate = inspection.gate.as_ref();
    let mut reasons: Vec<String> = blockers.into_iter().map(|b| b.reason_code).collect();
    reasons.sort();
    reasons.dedup();
    let (mut open, mut resolved, mut deferred, mut p0_open) = (0u32, 0u32, 0u32, 0u32);
    for finding in state
        .tables
        .findings
        .values()
        .filter(|f| f.lane_id == node_id)
    {
        match finding_state_label(finding.state) {
            Some("resolved") => resolved += 1,
            Some("deferred") => deferred += 1,
            _ => {
                open += 1;
                p0_open += u32::from(severity_label(finding.severity) == Some("p0"));
            }
        }
    }
    let stage_ids: BTreeSet<String> = if node.owner.is_empty() {
        BTreeSet::new()
    } else {
        state
            .tables
            .stages
            .values()
            .filter(|stage| {
                stage
                    .owner
                    .as_ref()
                    .is_some_and(|owner| owner.id == node.owner)
            })
            .map(|stage| ref_id(&stage.r#ref))
            .collect()
    };
    let mut checks: Vec<&v1::StageCheck> = state
        .tables
        .stage_checks
        .values()
        .filter(|check| stage_ids.contains(&check.stage_id))
        .collect();
    checks.sort_by(|a, b| {
        (&a.stage_id, a.ordinal, ref_id(&a.r#ref)).cmp(&(&b.stage_id, b.ordinal, ref_id(&b.r#ref)))
    });
    let stage_checks: Vec<Value> = checks
        .into_iter()
        .map(|c| {
            json!({
                "check_id": ref_id(&c.r#ref),
                "stage_id": c.stage_id,
                "name": c.name,
                "ordinal": c.ordinal,
                "expected_kind": c.expected_kind,
                "required": c.required,
                "satisfied": c.satisfied,
                "waived": c.waiver.is_some(),
                "expected_revision": mission::revision(&c.r#ref),
            })
        })
        .collect();
    let mut file_locks: Vec<&str> = state
        .tables
        .file_locks
        .values()
        .filter(|lock| lock.holder_lane_id == node_id)
        .map(|lock| lock.canonical_path.as_str())
        .collect();
    file_locks.sort_unstable();
    file_locks.dedup();
    let mut payload = json!({
        "node_id": node_id,
        "revision": node.revision,
        "title": node.title,
        "done": meta.is_some_and(|m| m.done),
        "running": meta.is_some_and(|m| m.running),
        "diffstat": inspection
            .diffstat
            .map(|d| json!({ "files": d.files, "added": d.added, "removed": d.removed })),
        "verification": inspection.verification.as_ref().map(|v| json!({
            "attempt_id": v.attempt_id,
            "head_sha": meta.and_then(|m| m.attestation.as_ref()).map(|a| a.head_sha.as_str()),
            "passed": v.passed,
            "evidence_revision": v.evidence_revision,
            "failed_entries": v.failed_entries.iter().map(verification_entry_json).collect::<Vec<_>>(),
            "failed_entries_total": v.failed_entries_total,
        })),
        "review": {
            "verdict": verdict_label(inspection.verdict),
            "reviewed_sha": inspection.reviewed_sha,
            "review_rounds": inspection.review_rounds,
            "review_count": node.review_count,
            "review_slot_id": node.review_slot_id,
        },
        "gate": {
            "eligible": gate.is_some_and(|g| g.eligible),
            "head_sha": gate.map(|g| g.head_sha.as_str()),
            "blocker_count": gate.map_or(0, |g| g.blocker_count),
            "blocker_reasons": reasons,
        },
        "findings": {
            "open": open,
            "p0_open": p0_open,
            "blocking_open": inspection.blocking_open_count,
            "untriaged": inspection.untriaged_count,
            "deferred": deferred,
            "resolved": resolved,
        },
        "stage_checks": stage_checks,
        "file_locks": file_locks,
        "pr": plan_engine::lane_pr(state, node_id).map(|pr| json!({
            "pr_id": ref_id(&pr.r#ref),
            "head_sha": pr.head_sha,
            "unresolved_count": pr.unresolved_count,
        })),
    });
    if let Some(speculative) = pipelining::node_json(state, node_id) {
        payload["pipelining"] = speculative;
    }
    payload
}

/// Compact lane state for leads: gate, review, verification, diffstat and finding counts.
pub(in crate::mcp::tools) async fn plan_lane_inspect(
    daemon: &AkortDaemon,
    actor: &Actor,
    args: &Map<String, Value>,
) -> Result<(Value, bool), McpError> {
    reject_unknown_keys(
        args,
        &["action", "node_id", "mission_id", "client_request_id"],
    )?;
    let node_id = req_str(args, "node_id")?.to_owned();
    let mission_id = opt_str(args, "mission_id")?.map(str::to_owned);
    let env_id = daemon.environment_id().to_owned();
    let target = default_target(
        daemon,
        actor,
        mission_id.as_deref(),
        Some(&node_id),
        None,
        None,
        None,
    );
    let scope = ReadScope::Plan {
        mission_id,
        node_id: Some(node_id.clone()),
    };
    let visible_id = node_id.clone();
    let visible = daemon
        .read_visible(actor, scope, move |state, viewer| {
            authz::agent_can_see_node(state, viewer, &visible_id)
        })
        .await?;
    if !visible {
        return Err(McpError::NotFound("lane not found".into()));
    }
    let state = daemon.store.state.clone();
    let payload = daemon
        .query_ledger(move |sql| {
            let state = state.read();
            let Some((inspection, blockers)) =
                plan_engine::scope::lane_inspect_with_blockers(&state, sql, &env_id, &target)?
            else {
                return Ok(None);
            };
            Ok(state
                .get::<v1::PlanNode>(&node_id)
                .map(|node| lane_inspection_json(&state, node, &inspection, blockers)))
        })
        .await?
        .ok_or_else(|| McpError::NotFound("lane not found".into()))?;
    Ok((payload, false))
}

#[cfg(test)]
pub(in crate::mcp::tools) mod tests {
    mod pipelining;

    use super::super::super::handlers::dispatch_tests::open_daemon;
    use super::super::super::*;
    use crate::fixture::ids;
    use crate::mcp::catalog::{Access, McpTool};

    /// A seeded agent with a minted token and its live pin, so `submit` and reads pass the actor fences.
    pub(in crate::mcp::tools) async fn live_agent(
        daemon: &AkortDaemon,
        agent_id: &str,
        role_key: &str,
    ) -> Actor {
        let pin = daemon
            .read(|state| state.get::<v1::Pin>(agent_id).map(|pin| pin.generation))
            .expect("seeded agent has a live pin");
        let minted = crate::mcp::McpTokenAuthority::new()
            .expect("authority")
            .mint_agent_token(
                daemon,
                crate::mcp::MintTokenSpec {
                    agent_id: agent_id.into(),
                    role_key: role_key.into(),
                    mission_id: ids::MISSION_LIVE.into(),
                    owner_epoch: 1,
                    pin_generation: pin,
                },
            )
            .await
            .expect("mint");
        Actor::agent(
            minted.token_id,
            agent_id,
            role_key,
            ids::MISSION_LIVE,
            1,
            pin,
        )
    }

    async fn scope_call(
        daemon: &AkortDaemon,
        actor: &Actor,
        access: Access,
        args: Value,
    ) -> Result<Value, McpError> {
        dispatch_mcp_tool(daemon, actor, McpTool::ScopeManage, access, &args).await
    }

    #[tokio::test]
    async fn scope_manage_agent_id_reaches_child_ledgers_and_denies_non_ancestors() {
        let (daemon, dir) = open_daemon("scope-agent-id");
        let coordinator = live_agent(&daemon, ids::AGENT_COORDINATOR, "coordinator").await;
        let parent = live_agent(&daemon, ids::AGENT_LOCATION_STREAM, "lead").await;
        crate::mcp::tools::tests::install_live_pin(&daemon, ids::AGENT_CLIENT).await;
        let sibling = live_agent(&daemon, ids::AGENT_CLIENT, "lead").await;
        let child = ids::AGENT_EVENTS;

        let update = scope_call(
            &daemon,
            &coordinator,
            Access::Full,
            json!({ "action": "update", "agent_id": child, "expected_revision": 0, "objective": "coordinator set" }),
        )
        .await
        .expect("coordinator updates child ledger");
        assert_eq!(update["phase"], "completed", "{update}");
        let read = |actor: &Actor, action: &'static str| {
            let (daemon, actor) = (daemon.clone(), actor.clone());
            async move {
                scope_call(
                    &daemon,
                    &actor,
                    Access::Subtree,
                    json!({ "action": action, "agent_id": child }),
                )
                .await
            }
        };
        assert_eq!(
            read(&coordinator, "get").await.expect("coordinator get")["objective"],
            "coordinator set"
        );
        assert_eq!(
            read(&parent, "get").await.expect("ancestor lead get")["agent_id"],
            child
        );
        assert_eq!(
            read(&parent, "check_criteria")
                .await
                .expect("ancestor check")["complete"],
            true
        );
        let parent_update = scope_call(
            &daemon,
            &parent,
            Access::Subtree,
            json!({ "action": "update", "agent_id": child, "expected_revision": 1, "objective": "lead set" }),
        )
        .await
        .expect("ancestor lead updates descendant ledger");
        assert_eq!(parent_update["phase"], "completed", "{parent_update}");

        for action in ["get", "check_criteria"] {
            let denied = read(&sibling, action).await.expect_err("sibling read");
            assert_eq!(denied.code(), "PERMISSION_DENIED", "{action}");
        }
        let denied = scope_call(
            &daemon,
            &sibling,
            Access::Subtree,
            json!({ "action": "update", "agent_id": child, "expected_revision": 2, "objective": "x" }),
        )
        .await
        .expect_err("sibling update");
        assert_eq!(denied.code(), "PERMISSION_DENIED");

        let own = scope_call(
            &daemon,
            &sibling,
            Access::Subtree,
            json!({ "action": "get" }),
        )
        .await;
        assert_eq!(own.expect_err("own ledger absent").code(), "NOT_FOUND");
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn scope_read_allows_descendant_reading_its_ancestor_line_over_grpc_path() {
        let (daemon, dir) = open_daemon("scope-ancestor-read");
        let coordinator = live_agent(&daemon, ids::AGENT_COORDINATOR, "coordinator").await;
        crate::mcp::tools::tests::install_live_pin(&daemon, ids::AGENT_ROUTE_REPLAY).await;
        let reviewer = live_agent(&daemon, ids::AGENT_ROUTE_REPLAY, "reviewer").await;
        let sibling = live_agent(&daemon, ids::AGENT_LOCATION_STREAM, "lead").await;
        let parent = ids::AGENT_MAP_VIEW;
        let set = scope_call(
            &daemon,
            &coordinator,
            Access::Full,
            json!({ "action": "update", "agent_id": parent, "expected_revision": 0, "objective": "parent scope" }),
        )
        .await
        .expect("seed");
        assert_eq!(set["phase"], "completed", "{set}");

        let reviewer_read = scope_call(
            &daemon,
            &reviewer,
            Access::ReadOnly,
            json!({ "action": "get", "agent_id": parent }),
        )
        .await
        .expect("child reviewer reads its parent lead's ledger");
        assert_eq!(reviewer_read["objective"], "parent scope");

        let target = default_target(&daemon, &sibling, None, None, None, None, Some(parent));
        for actor in [&reviewer, &sibling] {
            let scope = ReadScope::Scope {
                mission_id: target.mission_id.clone(),
                agent_id: target.entity_id.clone(),
            };
            let target = target.clone();
            let result = daemon
                .read_sql_authorized(actor, scope, move |sql| {
                    plan_engine::scope::get_scope(sql, &target)
                })
                .await;
            if std::ptr::eq(actor, &reviewer) {
                assert!(result.is_ok(), "{result:?}");
            } else {
                assert_eq!(
                    result.expect_err("sibling").code(),
                    tonic::Code::PermissionDenied
                );
            }
        }
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[derive(Debug, PartialEq, Clone, Copy)]
    enum Outcome {
        Completed,
        Denied,
        Invalid,
    }

    fn issue_outcome(code: &str) -> Outcome {
        match code {
            c if c.contains("PERMISSION_DENIED") || c == "PermissionDenied" => Outcome::Denied,
            c if c.contains("INVALID_ARGUMENT") || c == "InvalidArgument" => Outcome::Invalid,
            other => panic!("unexpected code {other}"),
        }
    }

    /// One criterion write over the gRPC `submit` path or the MCP tool, normalized to its outcome.
    async fn write_criterion(
        daemon: &AkortDaemon,
        actor: &Actor,
        over_mcp: bool,
        criterion: Value,
    ) -> Outcome {
        let lead = ids::AGENT_LOCATION_STREAM;
        let target = default_target(
            daemon,
            actor,
            Some(ids::MISSION_LIVE),
            None,
            None,
            None,
            Some(lead),
        );
        let read_target = target.clone();
        let revision = daemon
            .query_ledger(move |sql| {
                Ok(plan_engine::scope::get_scope(sql, &read_target)
                    .ok()
                    .and_then(|scope| scope.r#ref)
                    .map_or(0, |r| r.revision))
            })
            .await
            .expect("revision");
        if over_mcp {
            let access = match actor.kind {
                ActorKind::Agent { .. } => Access::Subtree,
                ActorKind::Owner | ActorKind::Device => Access::Full,
                ActorKind::Bridge { .. } => {
                    unreachable!("bridge actors cannot use MCP scope tests")
                }
            };
            let args = json!({
                "action": "update",
                "mission_id": ids::MISSION_LIVE,
                "agent_id": lead,
                "expected_revision": revision,
                "acceptance_criteria": [criterion],
            });
            return match scope_call(daemon, actor, access, args).await {
                Ok(receipt) if receipt["phase"] == "completed" => Outcome::Completed,
                Ok(receipt) => issue_outcome(receipt["issue"]["code"].as_str().unwrap_or_default()),
                Err(err) => issue_outcome(err.code()),
            };
        }
        let str_field = |key: &str| criterion[key].as_str().map(str::to_owned);
        let state = match criterion["status"].as_str() {
            Some("waived") => v1::ScopeCriterionState::Waived,
            _ => v1::ScopeCriterionState::Open,
        };
        let request = v1::UpdateScopeRequest {
            meta: build_meta(&akort_proto::new_request_id(), actor, target, revision),
            expected_revision: revision,
            patch: Some(v1::LeadScopePatch {
                criteria: vec![v1::ScopeCriterion {
                    id: str_field("id").expect("id"),
                    state: Some(state as i32),
                    waived_by: str_field("waived_by"),
                    reason: str_field("reason"),
                    ..Default::default()
                }],
                ..Default::default()
            }),
        };
        match daemon.submit(actor, request).await {
            Ok(receipt) if receipt.phase == Some(v1::ReceiptPhase::Completed as i32) => {
                Outcome::Completed
            }
            Ok(receipt) => issue_outcome(
                receipt
                    .issue
                    .and_then(|issue| issue.code)
                    .and_then(|raw| v1::IssueCode::try_from(raw).ok())
                    .map_or("", |code| code.as_str_name()),
            ),
            Err(status) => issue_outcome(&format!("{:?}", status.code())),
        }
    }

    #[tokio::test]
    async fn waiver_authz_and_validation_match_over_submit_and_mcp() {
        let (daemon, dir) = open_daemon("scope-waive");
        let root = live_agent(&daemon, ids::AGENT_COORDINATOR, "coordinator").await;
        let lead = live_agent(&daemon, ids::AGENT_LOCATION_STREAM, "lead").await;
        let owner = Actor::owner();
        let device = Actor::device("owner", ids::DEVICE_PHONE);
        let waive = |id: &str, by: &str, reason: &str| json!({ "id": id, "status": "waived", "waived_by": by, "reason": reason });
        for over_mcp in [false, true] {
            let id = |case: &str| format!("{case}-{}", if over_mcp { "mcp" } else { "grpc" });
            let root_id = root.principal.as_str();
            let cases = [
                (
                    "spoofed waived_by",
                    &root,
                    waive(&id("spoof"), "someone-else", "r"),
                    Outcome::Invalid,
                ),
                (
                    "blank reason",
                    &root,
                    waive(&id("blank"), root_id, "   "),
                    Outcome::Invalid,
                ),
                (
                    "lead",
                    &lead,
                    waive(&id("lead"), lead.principal.as_str(), "r"),
                    Outcome::Denied,
                ),
                (
                    "owner-principal device",
                    &device,
                    waive(&id("device"), "owner", "r"),
                    Outcome::Denied,
                ),
                (
                    "owner",
                    &owner,
                    waive(&id("owner"), "owner", "superseded"),
                    Outcome::Completed,
                ),
                (
                    "root agent",
                    &root,
                    waive(&id("root"), root_id, "superseded"),
                    Outcome::Completed,
                ),
                (
                    "device edits",
                    &device,
                    json!({ "id": id("edit"), "status": "open" }),
                    Outcome::Completed,
                ),
                (
                    "device unwaives",
                    &device,
                    json!({ "id": id("root"), "status": "open" }),
                    Outcome::Denied,
                ),
                (
                    "lead unwaives",
                    &lead,
                    json!({ "id": id("owner"), "status": "open" }),
                    Outcome::Denied,
                ),
            ];
            for (name, actor, criterion, expected) in cases {
                let outcome = write_criterion(&daemon, actor, over_mcp, criterion).await;
                assert_eq!(outcome, expected, "{name} over_mcp={over_mcp}");
            }
        }
        let report = scope_call(
            &daemon,
            &owner,
            Access::Full,
            json!({ "action": "check_criteria", "mission_id": ids::MISSION_LIVE, "agent_id": ids::AGENT_LOCATION_STREAM }),
        )
        .await
        .expect("check");
        let waived = report["waived"].as_array().expect("waived");
        assert_eq!(waived.len(), 4, "{report}");
        assert!(
            waived
                .iter()
                .any(|c| c["waived_by"] == json!(root.principal))
        );
        assert!(
            waived
                .iter()
                .any(|c| c["waived_by"] == "owner" && c["reason"] == "superseded")
        );
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn scope_manage_update_get_and_check_criteria_round_trip() {
        let (daemon, dir) = open_daemon("scope-round-trip");
        let lead = live_agent(&daemon, ids::AGENT_LOCATION_STREAM, "lead").await;
        let call = |args: Value| {
            let (daemon, lead) = (daemon.clone(), lead.clone());
            async move {
                dispatch_mcp_tool(&daemon, &lead, McpTool::ScopeManage, Access::Subtree, &args)
                    .await
            }
        };
        let missing = call(json!({ "action": "get" }))
            .await
            .expect_err("no ledger");
        assert_eq!(missing.code(), "NOT_FOUND");
        let update = json!({
            "action": "update",
            "expected_revision": 0,
            "objective": "ship batching",
            "non_goals": ["replay"],
            "locked_decisions": ["one stream per courier"],
            "wave_entry": "wave 1 opened",
            "acceptance_criteria": [{ "id": "c1", "description": "batches flush" }],
        });
        let first = call(update.clone()).await.expect("update");
        assert_eq!(first["phase"], "completed", "{first}");
        assert_eq!(first["revision"], 1);
        let stale = call(update).await.expect("typed rejection");
        assert_eq!(stale["phase"], "rejected", "{stale}");
        assert_eq!(stale["issue"]["current_revision"], 1);

        let scope = call(json!({ "action": "get" })).await.expect("get");
        assert_eq!(scope["objective"], "ship batching");
        assert_eq!(scope["revision"], 1);
        assert_eq!(scope["agent_id"], ids::AGENT_LOCATION_STREAM);
        assert_eq!(scope["locked_decisions"], json!(["one stream per courier"]));
        assert_eq!(scope["wave_journal"][0]["summary"], "wave 1 opened");
        assert_eq!(scope["acceptance_criteria"][0]["status"], "open");

        let report = call(json!({ "action": "check_criteria" }))
            .await
            .expect("check");
        assert_eq!(report["complete"], false);
        assert_eq!(report["open"][0]["id"], "c1");
        assert_eq!(report["verified"], json!([]));

        let bad = call(json!({ "action": "update", "expected_revision": 1, "acceptance_criteria": [{ "id": "c1", "status": "done" }] }))
            .await
            .expect_err("bad status");
        assert_eq!(bad.code(), "INVALID_ARGUMENT");
        let unknown = call(json!({ "action": "get", "objective": "x" }))
            .await
            .expect_err("write keys are not read keys");
        assert_eq!(unknown.code(), "INVALID_ARGUMENT");
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn scope_update_without_plan_edit_is_denied_via_mcp_and_submit() {
        let (daemon, dir) = open_daemon("scope-denied");
        let worker = live_agent(&daemon, ids::AGENT_OFFLINE_SUITE, "worker").await;
        let denied = dispatch_mcp_tool(
            &daemon,
            &worker,
            McpTool::ScopeManage,
            Access::ReadOnly,
            &json!({ "action": "update", "expected_revision": 0, "objective": "x" }),
        )
        .await
        .expect_err("read-only tier");
        assert_eq!(denied.code(), "PERMISSION_DENIED");
        let target = default_target(
            &daemon,
            &worker,
            None,
            None,
            None,
            None,
            Some(ids::AGENT_OFFLINE_SUITE),
        );
        let status = daemon
            .submit(
                &worker,
                v1::UpdateScopeRequest {
                    meta: build_meta(&akort_proto::new_request_id(), &worker, target, 0),
                    expected_revision: 0,
                    patch: Some(v1::LeadScopePatch {
                        objective: Some("x".into()),
                        ..Default::default()
                    }),
                },
            )
            .await
            .expect_err("gRPC path authorizes like MCP");
        assert_eq!(status.code(), tonic::Code::PermissionDenied, "{status:?}");
        assert!(status.message().contains("plan_edit"), "{status:?}");
        let read = dispatch_mcp_tool(
            &daemon,
            &worker,
            McpTool::ScopeManage,
            Access::ReadOnly,
            &json!({ "action": "get" }),
        )
        .await
        .expect_err("no plan_read for workers");
        assert_eq!(read.code(), "PERMISSION_DENIED");
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn plan_lane_inspect_reports_lane_state_with_diffstat_field() {
        let (daemon, dir) = open_daemon("lane-inspect");
        let payload = dispatch_mcp_tool(
            &daemon,
            &Actor::owner(),
            McpTool::PlanManage,
            Access::Full,
            &json!({ "action": "lane_inspect", "node_id": ids::NODE_LOCATION_STREAM }),
        )
        .await
        .expect("inspect");
        assert_eq!(payload["node_id"], ids::NODE_LOCATION_STREAM);
        assert!(payload.get("diffstat").is_some(), "{payload}");
        assert!(payload["gate"].get("eligible").is_some());
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn plan_lane_inspect_over_mcp_caps_failed_entries_like_grpc() {
        let (daemon, dir) = open_daemon("lane-inspect-cap");
        let node = ids::NODE_LOCATION_STREAM;
        daemon
            .host(move |tx| {
                let mut meta = tx.internal().nodes.entry(node.to_owned()).or_default();
                meta.attestation = Some(crate::state::Attestation {
                    head_sha: "abc".into(),
                    attempt_id: format!("{node}@abc"),
                    passed: Some(false),
                    failed_entries: (0..25)
                        .map(|i| crate::state::FailedEntry {
                            path: format!("f{i}.rs"),
                            status: v1::VerificationEntryStatus::Failed as i32,
                            ..Default::default()
                        })
                        .collect(),
                    failed_entries_total: 31,
                    ..Default::default()
                });
                Ok(())
            })
            .await
            .expect("host")
            .expect("seed attestation");
        let payload = dispatch_mcp_tool(
            &daemon,
            &Actor::owner(),
            McpTool::PlanManage,
            Access::Full,
            &json!({ "action": "lane_inspect", "node_id": node }),
        )
        .await
        .expect("inspect");
        let verification = &payload["verification"];
        let entries = verification["failed_entries"].as_array().expect("entries");
        assert_eq!(
            entries.len(),
            plan_engine::scope::MAX_INSPECT_FAILED_ENTRIES
        );
        assert_eq!(entries.len(), 20);
        assert_eq!(entries[0]["path"], "f0.rs");
        assert_eq!(entries[0]["status"], "VERIFICATION_ENTRY_STATUS_FAILED");
        assert_eq!(verification["failed_entries_total"], 31);
        assert_eq!(
            verification["head_sha"], "abc",
            "attested sha, not the gate sha"
        );

        let target = default_target(&daemon, &Actor::owner(), None, Some(node), None, None, None);
        let state = daemon.store.state.clone();
        let env = daemon.environment_id().to_owned();
        let typed = daemon
            .query_ledger(move |sql| {
                plan_engine::scope::lane_inspect(&state.read(), sql, &env, &target)
            })
            .await
            .expect("typed")
            .expect("lane")
            .verification
            .expect("verification");
        assert_eq!(entries.len(), typed.failed_entries.len());
        assert_eq!(
            verification["failed_entries_total"],
            typed.failed_entries_total
        );
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn plan_lane_inspect_surfaces_sorted_owner_stage_checks() {
        let (daemon, dir) = open_daemon("lane-inspect-stage-checks");
        let owner_agent = daemon
            .read(|state| {
                state
                    .get::<v1::PlanNode>(ids::NODE_LOCATION_STREAM)
                    .map(|n| n.owner.clone())
            })
            .expect("seeded lane");
        daemon
            .host(move |tx| {
                tx.put(v1::Stage {
                    r#ref: Some(tx.make_ref("stages", "stage-a", 1)),
                    owner: Some(tx.make_ref("agents", &owner_agent, 1)),
                    ordinal: 0,
                    name: "Delegate".into(),
                    ..Default::default()
                });
                tx.put(v1::Stage {
                    r#ref: Some(tx.make_ref("stages", "stage-other", 1)),
                    owner: Some(tx.make_ref("agents", ids::AGENT_CLIENT, 1)),
                    ordinal: 0,
                    name: "Foreign".into(),
                    ..Default::default()
                });
                tx.put(v1::StageCheck {
                    r#ref: Some(tx.make_ref("stage_checks", "chk-a", 3)),
                    stage_id: "stage-a".into(),
                    ordinal: 2,
                    name: "mark_done gate".into(),
                    expected_kind: "verification".into(),
                    required: true,
                    satisfied: true,
                    ..Default::default()
                });
                tx.put(v1::StageCheck {
                    r#ref: Some(tx.make_ref("stage_checks", "chk-z", 2)),
                    stage_id: "stage-a".into(),
                    ordinal: 1,
                    name: "pre-delegate".into(),
                    expected_kind: "artifact".into(),
                    required: true,
                    satisfied: false,
                    ..Default::default()
                });
                tx.put(v1::StageCheck {
                    r#ref: Some(tx.make_ref("stage_checks", "chk-foreign", 1)),
                    stage_id: "stage-other".into(),
                    ordinal: 0,
                    name: "other lead".into(),
                    expected_kind: "artifact".into(),
                    required: true,
                    satisfied: false,
                    ..Default::default()
                });
                Ok(())
            })
            .await
            .expect("host")
            .expect("seed stage checks");

        let payload = dispatch_mcp_tool(
            &daemon,
            &Actor::owner(),
            McpTool::PlanManage,
            Access::Full,
            &json!({ "action": "lane_inspect", "node_id": ids::NODE_LOCATION_STREAM }),
        )
        .await
        .expect("inspect");
        let checks = payload["stage_checks"].as_array().expect("stage_checks");
        assert_eq!(checks.len(), 2, "{payload}");
        assert_eq!(
            checks[0],
            json!({
                "check_id": "chk-z",
                "stage_id": "stage-a",
                "name": "pre-delegate",
                "ordinal": 1,
                "expected_kind": "artifact",
                "required": true,
                "satisfied": false,
                "waived": false,
                "expected_revision": 2,
            })
        );
        assert_eq!(
            checks[1],
            json!({
                "check_id": "chk-a",
                "stage_id": "stage-a",
                "name": "mark_done gate",
                "ordinal": 2,
                "expected_kind": "verification",
                "required": true,
                "satisfied": true,
                "waived": false,
                "expected_revision": 3,
            })
        );
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn plan_lane_inspect_surfaces_sorted_lane_file_locks() {
        let (daemon, dir) = open_daemon("lane-inspect-file-locks");
        daemon
            .host(move |tx| {
                tx.put(v1::FileLock {
                    r#ref: Some(tx.make_ref("file_locks", "lock-z", 1)),
                    repo_id: "repo-core".into(),
                    canonical_path: "crates/courier/src/z.rs".into(),
                    holder_lane_id: ids::NODE_LOCATION_STREAM.into(),
                    ownership_version: 1,
                    ..Default::default()
                });
                tx.put(v1::FileLock {
                    r#ref: Some(tx.make_ref("file_locks", "lock-a", 1)),
                    repo_id: "repo-core".into(),
                    canonical_path: "crates/courier/src/a.rs".into(),
                    holder_lane_id: ids::NODE_LOCATION_STREAM.into(),
                    ownership_version: 1,
                    ..Default::default()
                });
                tx.put(v1::FileLock {
                    r#ref: Some(tx.make_ref("file_locks", "lock-other", 1)),
                    repo_id: "repo-core".into(),
                    canonical_path: "crates/courier/src/other.rs".into(),
                    holder_lane_id: "other-lane".into(),
                    ownership_version: 1,
                    ..Default::default()
                });
                Ok(())
            })
            .await
            .expect("host")
            .expect("seed file locks");

        let payload = dispatch_mcp_tool(
            &daemon,
            &Actor::owner(),
            McpTool::PlanManage,
            Access::Full,
            &json!({ "action": "lane_inspect", "node_id": ids::NODE_LOCATION_STREAM }),
        )
        .await
        .expect("inspect");
        assert_eq!(
            payload["file_locks"],
            json!([
                "crates/courier/src/a.rs",
                "crates/courier/src/z.rs",
                "src/location/stream.rs"
            ]),
            "{payload}"
        );
        daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }
}
