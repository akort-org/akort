//! `tools/list` projection: one compact, byte-stable JSON schema per `McpTool`, narrowed by `Access`.

use super::*;
use crate::mcp::catalog::{Access, DELEGATE_CUSTOM_TOOL_NAME, McpTool, SLICE_CAP_MAX_FILES};

pub(super) const REVIEW_MAX_ANCHORS: usize = 8;

const BROWSER_TOOLS: [&str; 17] = crate::mcp::catalog::BROWSER_TOOLS;
const BROWSER_READ_ONLY_TOOLS: [&str; 10] = crate::mcp::catalog::BROWSER_READ_ONLY_TOOLS;

pub(super) fn ref_schema() -> Value {
    json!({
        "type": "object",
        "required": ["id"],
        "properties": { "kind": {}, "id": {} }
    })
}

fn string() -> Value {
    json!({ "type": "string" })
}

fn integer() -> Value {
    json!({ "type": "integer" })
}

fn strings() -> Value {
    json!({ "type": "array", "items": { "type": "string" } })
}

fn choice(values: &[&str]) -> Value {
    json!({ "type": "string", "enum": values })
}

fn object(required: &[&str], properties: Value) -> Value {
    if required.is_empty() {
        return json!({ "type": "object", "properties": properties });
    }
    json!({ "type": "object", "required": required, "properties": properties })
}

/// `mark_done` evidence mirroring proto `RedBeforeGreen`; untyped fields keep the schema small and the akort-proto validator enforces the rest.
fn red_before_green() -> Value {
    object(
        &[],
        json!({
            "test_command": {},
            "test_ids": {},
            "red_at_sha": {},
            "red_exit_code": {},
            "red_output_digest": {},
            "red_excerpt": {},
            "green_at_sha": {},
            "green_exit_code": {},
            "green_output_digest": {},
            "green_excerpt": {}
        }),
    )
}

fn merge(base: Value, extra: Value) -> Value {
    let (Value::Object(mut base), Value::Object(extra)) = (base, extra) else {
        unreachable!("schema fragments are objects");
    };
    base.extend(extra);
    Value::Object(base)
}

const PLAN_READ: &[&str] = &[
    "list_nodes",
    "list_edges",
    "list_findings",
    "get_lane_gate",
    "list_file_locks",
    "list_milestones",
    "lane_inspect",
    "validate",
];
const PLAN_SUBTREE: &[&str] = &[
    "list_nodes",
    "list_edges",
    "list_findings",
    "get_lane_gate",
    "list_file_locks",
    "list_milestones",
    "lane_inspect",
    "validate",
    "edit_node",
    "run_ready",
    "commit_dag",
];
const PLAN_FULL: &[&str] = &[
    "list_nodes",
    "list_edges",
    "list_findings",
    "get_lane_gate",
    "list_file_locks",
    "list_milestones",
    "lane_inspect",
    "validate",
    "edit_node",
    "run_ready",
    "commit_dag",
    "review_delta",
    "compact_plan",
    "adopt",
];
const SCOPE_READ: &[&str] = &["get", "check_criteria"];
const SCOPE_WRITE: &[&str] = &["get", "update", "check_criteria"];
const DOCS_READ: &[&str] = &["index", "for_files", "search", "read"];
const DOCS_FULL: &[&str] = &[
    "index",
    "for_files",
    "search",
    "read",
    "upsert",
    "mark_verified",
    "list_stale",
    "rebuild_index",
];
const WAVE: &[&str] = &["open", "seal", "list_members", "list"];
const AGENT_DESCENDANTS: &[&str] = &[
    "send",
    "queue",
    "steer",
    "resume",
    "restart",
    "stop",
    "stop_subtree",
    "pause_tree",
    "resume_tree",
];
const AGENT_FULL: &[&str] = &[
    "send",
    "queue",
    "steer",
    "resume",
    "restart",
    "stop",
    "stop_subtree",
    "stop_all",
    "pause_tree",
    "resume_tree",
];
const ASK_PARENT: &[&str] = &["ask", "answer"];
const ESCALATE: &[&str] = &["escalate", "answer"];
const SUBTREE: &[&str] = &["subtree", "ancestors", "list_waves", "read_transcript"];
const WATCHER: &[&str] = &["enable", "disable", "remove"];
const FILE_GRANT: &[&str] = &["grant", "release"];
const CONTRACT_READ: &[&str] = &["list"];
const CONTRACT_FULL: &[&str] = &["list", "publish"];
const LEASE: &[&str] = &["acquire", "release", "cancel_wait", "list"];
const VERIFY_READ: &[&str] = &["get_attestation"];
const VERIFY_FULL: &[&str] = &["verify", "get_attestation"];
const FINDING_UPDATE: &[&str] = &["update"];
const FINDING_FULL: &[&str] = &["triage", "update"];
const LANE_COMPLETE: &[&str] = &[
    "mark_done",
    "land_lane",
    "retry_landing",
    "mark_code_ready",
    "reconcile_upstream",
];
const PR_READ: &[&str] = &["list_prs", "list_checks", "list_threads"];
const PR_FULL: &[&str] = &[
    "list_prs",
    "list_checks",
    "list_threads",
    "reply",
    "resolve_thread",
];

/// Every `action` value the tool accepts for any role; `None` when the tool has no `action` argument.
pub(super) fn action_universe(tool: McpTool) -> Option<&'static [&'static str]> {
    use McpTool as M;
    match tool {
        M::PlanManage => Some(PLAN_FULL),
        M::ScopeManage => Some(SCOPE_WRITE),
        M::Docs => Some(DOCS_FULL),
        M::WaveManage => Some(WAVE),
        M::AskParent => Some(ASK_PARENT),
        M::Escalate => Some(ESCALATE),
        M::AgentControl => Some(AGENT_FULL),
        M::SubtreeRead => Some(SUBTREE),
        M::WatcherSet => Some(WATCHER),
        M::FileGrant => Some(FILE_GRANT),
        M::ContractManage => Some(CONTRACT_FULL),
        M::LeaseManage => Some(LEASE),
        M::LaneVerify => Some(VERIFY_FULL),
        M::FindingManage => Some(FINDING_FULL),
        M::LaneComplete => Some(LANE_COMPLETE),
        M::PrManage => Some(PR_FULL),
        M::TodoUpdate => Some(TODO_ACTIONS),
        _ => None,
    }
}

const TODO_ACTIONS: &[&str] = &[
    "add", "start", "complete", "block", "unblock", "cancel", "reopen",
];

/// The `action` values `access` exposes on `tool`; the single source for `tools/list` and `tools/call`.
pub(super) fn allowed_actions(tool: McpTool, access: Access) -> Option<&'static [&'static str]> {
    use McpTool as M;
    let readonly = matches!(access, Access::ReadOnly | Access::ReadOnlyGrantable);
    Some(match tool {
        M::PlanManage => match access {
            Access::Full => PLAN_FULL,
            Access::Subtree => PLAN_SUBTREE,
            _ => PLAN_READ,
        },
        M::ScopeManage if readonly => SCOPE_READ,
        M::ScopeManage => SCOPE_WRITE,
        M::Docs if readonly => DOCS_READ,
        M::Docs => DOCS_FULL,
        M::AgentControl if access == Access::DirectDescendants => AGENT_DESCENDANTS,
        M::ContractManage if access == Access::ReadOnly => CONTRACT_READ,
        M::LaneVerify if access == Access::ReadOnly => VERIFY_READ,
        M::FindingManage if access == Access::UpdateOnly => FINDING_UPDATE,
        M::PrManage if access == Access::ReadOnly => PR_READ,
        _ => return action_universe(tool),
    })
}

fn writes(access: Access) -> bool {
    !matches!(access, Access::ReadOnly | Access::ReadOnlyGrantable)
}

fn with_action(tool: McpTool, access: Access, mut schema: Value) -> Value {
    let actions = allowed_actions(tool, access).expect("tool has an action argument");
    schema["properties"]["action"] = choice(actions);
    schema
}

fn plan_manage(access: Access) -> Value {
    let mut properties = json!({
        "mission_id": {},
        "node_id": {},
        "repo_id": {}
    });
    if matches!(access, Access::Subtree | Access::Full) {
        properties = merge(
            properties,
            json!({
                "expected_revision": integer(),
                "patch_ref": {},
                "selection_ref": {},
                "nodes": {
                    "type": "array",
                    "items": object(
                        &["id", "title", "kind"],
                        json!({
                            "id": string(),
                            "title": string(),
                            "kind": choice(&["seam", "lane", "build", "review"]),
                            "owned_files": strings(),
                            "summary": string()
                        })
                    )
                },
                "edges": {
                    "type": "array",
                    "items": object(
                        &["prerequisite_id", "dependent_id"],
                        json!({
                            "prerequisite_id": string(),
                            "dependent_id": string(),
                            "required_output": {
                                "type": "string",
                                "description": "contract:<slug>@>=1 for lane/seam edges"
                            },
                            "unlock_on": choice(&["verified", "code_ready"])
                        })
                    )
                },
                "contracts": {
                    "type": "array",
                    "items": object(
                        &["name", "publisher_node_id"],
                        json!({
                            "name": { "type": "string", "description": "slug, no whitespace" },
                            "publisher_node_id": string(),
                            "version": integer()
                        })
                    )
                },
                "dry_run": { "type": "boolean" },
                "quote": {
                    "type": "string",
                    "description": "owner's message asking for the steps; copy the words exactly"
                }
            }),
        );
    }
    if access == Access::Full {
        properties = merge(
            properties,
            json!({
                "structural_revision": {},
                "review_generation": {},
                "decision": choice(&["approve", "reject"]),
                "milestone_id": {},
                "agent_id": {},
                "plan_id": {},
                "selection": {
                    "type": "array",
                    "items": object(
                        &["node_id", "expected_revision"],
                        json!({ "node_id": {}, "expected_revision": integer() })
                    )
                }
            }),
        );
    }
    object(&["action"], properties)
}

fn scope_manage(access: Access) -> Value {
    let mut properties = json!({ "mission_id": {}, "agent_id": {} });
    if writes(access) {
        properties = merge(
            properties,
            json!({
                "expected_revision": {},
                "objective": {},
                "in_scope": {},
                "non_goals": {},
                "locked_decisions": {},
                "invariants": {},
                "wave_entry": {},
                "acceptance_criteria": {
                    "type": "array",
                    "items": object(
                        &["id"],
                        json!({
                            "id": {},
                            "description": {},
                            "status": choice(&["open", "verified", "waived"]),
                            "evidence_ref": {},
                            "waived_by": {},
                            "reason": {}
                        })
                    )
                }
            }),
        );
    }
    object(&["action"], properties)
}

fn docs(access: Access) -> Value {
    let mut properties = json!({
        "kind": {},
        "paths": strings(),
        "query": {},
        "limit": {},
        "id": {},
        "section": {}
    });
    if access == Access::Full {
        properties = merge(
            properties,
            json!({
                "rel_path": {},
                "expected_revision": {},
                "title": {},
                "summary": {},
                "body": {},
                "owns_paths": {},
                "tags": {},
                "head_sha": {}
            }),
        );
    }
    object(&["action"], properties)
}

fn contract_manage(access: Access) -> Value {
    let mut properties = json!({ "mission_id": {}, "name": {} });
    if access != Access::ReadOnly {
        properties = merge(
            properties,
            json!({
                "node_id": {},
                "expected_version": {},
                "signature_ref": {},
                "expected_revision": {}
            }),
        );
    }
    object(&["action"], properties)
}

fn lane_verify(access: Access) -> Value {
    let mut properties = json!({ "node_id": {} });
    if access != Access::ReadOnly {
        properties = merge(properties, json!({ "baseline_ref": {}, "head_sha": {} }));
    }
    object(&["action", "node_id"], properties)
}

fn finding_manage(access: Access) -> Value {
    let mut properties = json!({
        "finding_id": {},
        "expected_revision": integer(),
        "state": choice(&["open", "assigned", "resolved", "deferred"]),
        "node_id": {},
        "evidence_ref": {}
    });
    if access != Access::UpdateOnly {
        properties = merge(
            properties,
            json!({
                "disposition": choice(&["fix_now", "bound_lane", "deferred", "hotfix_spawned"]),
                "assignee": {},
                "reason": {},
                "revisit_when": {},
                "prerequisite": {}
            }),
        );
    }
    object(&["action", "finding_id", "expected_revision"], properties)
}

fn review_submit() -> Value {
    let item = |severity_key: &str, severities: Value| {
        json!({
            "type": "array",
            "items": {
                "type": "object",
                "required": [severity_key, "summary", "affected_node_id"],
                "additionalProperties": false,
                "properties": {
                    severity_key: severities,
                    "summary": {},
                    "affected_node_id": {},
                    "evidence_ref": {},
                    "code_kind": choice(&["production", "test_harness", "tooling", "local_cache_sidecar"]),
                    "anchors": { "type": "array", "maxItems": REVIEW_MAX_ANCHORS, "items": string() },
                    "silent_false_pass": { "type": "boolean" }
                }
            }
        })
    };
    json!({
        "type": "object",
        "required": ["node_id", "expected_revision", "reviewed_sha", "review_slot_id", "review_generation", "review_round", "verdict"],
        "additionalProperties": false,
        "properties": {
            "node_id": {},
            "expected_revision": integer(),
            "reviewed_sha": {},
            "review_slot_id": {},
            "review_generation": integer(),
            "review_round": integer(),
            "verdict": choice(&["approve", "request_changes", "reject"]),
            "blocking_findings": item("severity", choice(&["p0", "p1", "p2"])),
            "follow_ups": item("kind", choice(&["correctness_edge", "test_gap", "invariant", "cleanup"])),
            "batch_ref": {}
        }
    })
}

fn input_schema(tool: McpTool, access: Access) -> Value {
    use McpTool as M;
    let schema = match tool {
        M::StageUpdate => object(
            &["check_id"],
            json!({
                "check_id": {},
                "evidence_ref": ref_schema(),
                "waive_reason": {},
                "expected_revision": integer()
            }),
        ),
        M::TodoUpdate => object(
            &["action"],
            json!({
                "todo_id": {},
                "title": {},
                "agent_id": {},
                "expected_revision": integer(),
                "reason": {},
                "unblock_when": {}
            }),
        ),
        M::AskParent => object(
            &[],
            json!({
                "question": {},
                "context_ref": ref_schema(),
                "request_id": {},
                "option_key": {},
                "text": {},
                "expected_revision": {}
            }),
        ),
        M::Escalate => object(
            &["request_id"],
            json!({
                "request_id": {},
                "entity_id": {},
                "option_key": {},
                "text": {},
                "expected_revision": {}
            }),
        ),
        M::SpawnCoordinator => object(
            &["task", "systems"],
            json!({
                "task": {},
                "systems": { "type": "array", "minItems": 3, "items": { "type": "string" } }
            }),
        ),
        M::SpawnLead => object(&["task"], json!({ "task": {}, "wave_id": string() })),
        M::Implement => object(
            &["owned_files", "task"],
            json!({
                "owned_files": {
                    "type": "array",
                    "minItems": 1,
                    "maxItems": SLICE_CAP_MAX_FILES,
                    "items": { "type": "string" }
                },
                "task": {},
                "hard": { "type": "boolean" },
                "wave_id": { "type": "string", "description": "wave_manage id only; never node_id" }
            }),
        ),
        M::Fanout => object(
            &["recipe", "instances"],
            json!({
                "recipe": {},
                "instances": { "type": "array", "minItems": 1, "items": { "type": "object" } },
                "wave_id": string()
            }),
        ),
        M::Research => object(&["question"], json!({ "question": {} })),
        M::Spec => object(&["goal"], json!({ "goal": {} })),
        M::RequestSpecReview => object(&["plan_id"], json!({ "plan_id": {} })),
        M::RequestReview => object(
            &["lane_id", "head_sha"],
            json!({ "lane_id": {}, "head_sha": {} }),
        ),
        M::RunTests => object(
            &["commands", "targets"],
            json!({
                "commands": { "type": "array", "minItems": 1, "items": { "type": "string" } },
                "targets": strings(),
                "worktree_path": {}
            }),
        ),
        M::WaveManage => object(
            &["action"],
            json!({
                "wave_id": {},
                "parent_id": {},
                "rule": choice(&["all", "any", "quorum"]),
                "expected_count": {},
                "expected_generation": {},
                "failure_policy": choice(&["fail_fast", "wait_all_terminal", "require_excuse"])
            }),
        ),
        M::AgentControl => object(
            &["action"],
            json!({
                "agent_id": {},
                "thread_id": {},
                "turn_id": {},
                "message_ref": {},
                "checkpoint_ref": {},
                "scope_ref": {},
                "context_policy": choice(&["keep", "compact", "fresh"]),
                "steer_method": choice(&["send_now", "safe_restart"]),
                "promote_item_id": {},
                "mission_id": {}
            }),
        ),
        M::SubtreeRead => object(
            &[],
            json!({
                "root_id": {},
                "agent_id": {},
                "min_depth": {},
                "max_depth": {},
                "thread_id": {},
                "after_ordinal": integer(),
                "tail": integer(),
                "max_tokens": integer(),
                "max_items": integer()
            }),
        ),
        M::WatcherSet => object(&["action"], json!({ "watcher_id": {}, "rule_ref": {} })),
        M::WatcherNotify => object(
            &["watcher_id", "watcher_generation", "trigger_key"],
            json!({
                "watcher_id": {},
                "watcher_generation": integer(),
                "trigger_key": {},
                "notification_idempotency_key": {},
                "result_ref": {}
            }),
        ),
        M::PlanManage => plan_manage(access),
        M::ScopeManage => scope_manage(access),
        M::Docs => docs(access),
        M::FileGrant => object(
            &["action"],
            json!({
                "node_id": {},
                "repo_id": {},
                "ownership_version": {},
                "paths": strings(),
                "batch_ref": {},
                "grant_ref": {},
                "expected_revision": {}
            }),
        ),
        M::ContractManage => contract_manage(access),
        M::LeaseManage => object(
            &["action"],
            json!({
                "resource_key": {},
                "holder_id": {},
                "slots": integer(),
                "phase": choice(&["build", "verify", "gate"]),
                "plan_node_id": {},
                "lease_id": {},
                "fence": integer(),
                "waiter_id": {}
            }),
        ),
        M::LaneVerify => lane_verify(access),
        M::ReviewSubmit => review_submit(),
        M::FindingManage => finding_manage(access),
        M::LaneComplete => object(
            &["action"],
            json!({
                "node_id": {},
                "expected_revision": {},
                "head_sha": {},
                "attestation_ref": {},
                "stage_receipt": {},
                "branch": {},
                "red_before_green": red_before_green()
            }),
        ),
        M::PrManage => object(
            &["action"],
            json!({
                "pr_id": {},
                "thread_id": {},
                "head_sha": {},
                "message_ref": {},
                "resolved": { "type": "boolean" }
            }),
        ),
        M::Browser => object(
            &["tool"],
            json!({
                "tool": choice(match access {
                    Access::ReadOnly | Access::ReadOnlyGrantable => &BROWSER_READ_ONLY_TOOLS,
                    _ => &BROWSER_TOOLS,
                }),
                "binding": {},
                "arguments": {}
            }),
        ),
        M::ScheduleTask => object(
            &[],
            json!({
                "scheduled_task_id": {},
                "project_id": {},
                "title": {},
                "prompt": {},
                "schedule": object(
                    &["type"],
                    json!({
                        "type": choice(&["interval", "fixed_time", "cron", "once"]),
                        "every_ms": integer(),
                        "time_of_day": {},
                        "weekdays": { "type": "array", "items": integer() },
                        "timezone": {},
                        "expression": {},
                        "run_at_ms": integer()
                    })
                ),
                "enabled": { "type": "boolean" },
                "bind_to_current_thread": { "type": "boolean" },
                "fresh_session": { "type": "boolean" },
                "max_iterations": {},
                "clear_max_iterations": { "type": "boolean" },
                "client_request_id": {}
            }),
        ),
        M::ListScheduledTasks => object(
            &[],
            json!({
                "project_id": {},
                "scheduled_task_id": {},
                "enabled_only": { "type": "boolean" }
            }),
        ),
        M::DeleteScheduledTask => object(
            &["scheduled_task_id"],
            json!({
                "scheduled_task_id": {},
                "client_request_id": {}
            }),
        ),
        M::AttachDesign => object(&["node_id", "path"], json!({ "node_id": {}, "path": {} })),
    };
    if action_universe(tool).is_some() {
        with_action(tool, access, schema)
    } else {
        schema
    }
}

const fn description(tool: McpTool, access: Access) -> &'static str {
    use McpTool as M;
    match tool {
        M::StageUpdate => "Stage (evidence_ref|waive_reason)",
        M::TodoUpdate => "Todo (add: title; others: todo_id, expected_revision)",
        M::AskParent => "Ask (ask: question, no request_id; answer: option_key|text)",
        M::Escalate => "Esc",
        M::SpawnCoordinator => "Sub",
        M::SpawnLead => "Lead (wave_id if wave)",
        M::Implement => "Impl",
        M::Fanout => "Fanout",
        M::Research => "Res",
        M::Spec => "Spec",
        M::RequestSpecReview => "Rev",
        M::RequestReview => "Rev",
        M::RunTests => "Test",
        M::WaveManage => "Wave (open w/o expected_count; spawn+seal w/ wave_id)",
        M::AgentControl => "Agent",
        M::SubtreeRead => "read_transcript(tail=int,max_tokens<=2000,max_items<=64)",
        M::WatcherSet => "Watch",
        M::WatcherNotify => "Notify",
        M::PlanManage => "Plan (validate: no repo_id)",
        M::ScopeManage => match access {
            Access::ReadOnly | Access::ReadOnlyGrantable => "Scope",
            _ => "Scope (rotated: check_criteria->lane_verify)",
        },
        M::Docs => "Docs",
        M::FileGrant => "Lock",
        M::ContractManage => "Contract",
        M::LeaseManage => "Lease (acquire->release w/ lease_id same turn; omit holder_id)",
        M::LaneVerify => match access {
            Access::ReadOnly => "Verify",
            _ => "Verify (verify:{action:\"verify\",node_id})",
        },
        M::ReviewSubmit => {
            "akort.review_submit: verdict (p0/p1->blocking; test gaps->follow_ups; anchors<=8)"
        }
        M::FindingManage => match access {
            Access::UpdateOnly => "Find",
            _ => "Find (fix_now: omit assignee=self)",
        },
        M::LaneComplete => "Lane (nudge: stage_update->retry mark_done)",
        M::PrManage => "PR",
        M::Browser => {
            "list_bindings row=binding;page_token,limit;read_network_requests redacts auth/cookies"
        }
        M::ScheduleTask => "Create/update scheduled task (interval|fixed_time|cron|once)",
        M::ListScheduledTasks => "List scheduled tasks",
        M::DeleteScheduledTask => "Delete scheduled task",
        M::AttachDesign => "Attach .akd|.akdesign|.fig",
    }
}

pub(super) fn tool_definition(tool: McpTool, access: Access) -> ToolDefinition {
    ToolDefinition::new(
        tool.name().to_owned(),
        description(tool, access).to_owned(),
        input_schema(tool, access),
    )
}

pub(super) fn delegate_custom_definition(custom_roles: &[String]) -> ToolDefinition {
    ToolDefinition::new(
        DELEGATE_CUSTOM_TOOL_NAME.to_owned(),
        "Spawn an owner-configured custom role.".to_owned(),
        object(
            &["role_key", "task"],
            json!({
                "role_key": { "type": "string", "enum": custom_roles },
                "task": string()
            }),
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn actions_of(schema: &Value) -> Vec<&str> {
        schema["properties"]["action"]["enum"]
            .as_array()
            .expect("action enum")
            .iter()
            .filter_map(Value::as_str)
            .collect()
    }

    #[test]
    fn adopt_is_offered_to_full_plan_access_only() {
        let full = input_schema(McpTool::PlanManage, Access::Full);
        assert!(actions_of(&full).contains(&"adopt"));
        for key in ["agent_id", "node_id", "plan_id"] {
            assert!(full["properties"][key].is_object(), "{key}");
        }
        for access in [Access::Subtree, Access::ReadOnly] {
            let narrowed = input_schema(McpTool::PlanManage, access);
            assert!(!actions_of(&narrowed).contains(&"adopt"), "{access:?}");
        }
    }

    #[test]
    fn read_transcript_description_states_the_proto_bounds() {
        let schema = input_schema(McpTool::SubtreeRead, Access::DirectDescendants);
        assert!(actions_of(&schema).contains(&"read_transcript"));
        let props = &schema["properties"];
        for key in [
            "thread_id",
            "after_ordinal",
            "tail",
            "max_tokens",
            "max_items",
        ] {
            assert!(props[key].is_object(), "{key}");
        }
        let described = description(McpTool::SubtreeRead, Access::DirectDescendants);
        assert!(described.contains(&format!(
            "max_tokens<={}",
            akort_proto::MAX_TRANSCRIPT_READ_TOKENS
        )));
        assert!(described.contains(&format!(
            "max_items<={}",
            akort_proto::MAX_TRANSCRIPT_READ_ITEMS
        )));
    }

    #[test]
    fn lane_complete_red_before_green_mirrors_the_proto_record() {
        let schema = input_schema(McpTool::LaneComplete, Access::Subtree);
        let record = &schema["properties"]["red_before_green"];
        assert_eq!(record["type"], "object");
        let fields = record["properties"].as_object().expect("fields");
        for key in [
            "test_command",
            "test_ids",
            "red_at_sha",
            "red_exit_code",
            "red_output_digest",
            "red_excerpt",
            "green_at_sha",
            "green_exit_code",
            "green_output_digest",
            "green_excerpt",
        ] {
            assert!(fields.contains_key(key), "{key}");
        }
        assert!(
            !schema["required"]
                .as_array()
                .expect("required")
                .iter()
                .any(|k| k == "red_before_green")
        );
    }
}
