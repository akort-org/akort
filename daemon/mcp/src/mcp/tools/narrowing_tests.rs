use akort_daemon_authz::authz::{BuiltInTool, CanonicalRole};

use super::schema::tool_definition;
use super::{RoleSurface, ToolDefinition, authorize_call, project_tools_for_role, schema};
use crate::mcp::catalog::{self, Access, McpTool};

fn surface(entries: Option<&[&str]>) -> RoleSurface {
    RoleSurface {
        allowed_builtin_tools: entries
            .map(|entries| entries.iter().map(|entry| (*entry).to_owned()).collect()),
        custom_roles: Vec::new(),
    }
}

fn action_enum(tool: &ToolDefinition) -> Vec<String> {
    tool.input_schema["properties"]["action"]["enum"]
        .as_array()
        .expect("action enum")
        .iter()
        .map(|value| value.as_str().expect("string").to_owned())
        .collect()
}

#[test]
fn plan_read_grant_lists_reads_and_denies_run_ready() {
    let narrowed = surface(Some(&["plan_read"]));
    let tools = project_tools_for_role(CanonicalRole::Lead, &narrowed);
    let names: Vec<_> = tools.iter().map(|tool| tool.name.as_str()).collect();
    assert_eq!(names, ["akort.plan_manage", "akort.scope_manage"]);
    let plan = action_enum(&tools[0]);
    assert!(plan.contains(&"list_nodes".to_owned()));
    assert!(plan.contains(&"lane_inspect".to_owned()));
    for write in ["edit_node", "run_ready", "review_delta", "compact_plan"] {
        assert!(!plan.contains(&write.to_owned()), "{write}");
    }
    assert_eq!(action_enum(&tools[1]), ["get", "check_criteria"]);

    let lead = Some((CanonicalRole::Lead, &narrowed));
    let denied = authorize_call(lead, McpTool::PlanManage, Some("run_ready"))
        .expect_err("run_ready is narrowed away");
    assert_eq!(denied.code(), "PERMISSION_DENIED");
    assert_eq!(
        authorize_call(lead, McpTool::PlanManage, Some("list_nodes")).expect("read stays"),
        Access::Subtree
    );
    assert!(
        authorize_call(lead, McpTool::PlanManage, None).is_err(),
        "a missing action cannot ride a capability grant"
    );
    assert!(
        authorize_call(lead, McpTool::Implement, None).is_err(),
        "tools wholly outside the grant are denied"
    );
}

#[test]
fn no_override_leaves_the_surface_unchanged() {
    let every_capability: Vec<_> = BuiltInTool::ALL.iter().map(|cap| cap.name()).collect();
    for role in CanonicalRole::ALL {
        let baseline: Vec<_> = catalog::tools_for_role(role)
            .iter()
            .map(|&(tool, access)| tool_definition(tool, access))
            .collect();
        assert_eq!(
            project_tools_for_role(role, &surface(None)),
            baseline,
            "{}",
            role.as_str()
        );
        let granted = project_tools_for_role(role, &surface(Some(&every_capability)));
        let ungated = baseline.iter().filter(|tool| {
            !matches!(
                tool.name.as_str(),
                "akort.docs"
                    | "akort.browser"
                    | "akort.schedule_task"
                    | "akort.list_scheduled_tasks"
                    | "akort.delete_scheduled_task"
            )
        });
        assert!(
            granted.iter().eq(ungated),
            "{} keeps everything but the capability-less docs/browser/schedule tools",
            role.as_str()
        );
    }
}

#[test]
fn action_capabilities_stay_inside_the_catalog_row() {
    for role in CanonicalRole::ALL {
        for &(tool, access) in catalog::tools_for_role(role) {
            let row = catalog::capabilities(tool, access);
            let actions = schema::allowed_actions(tool, access)
                .map(|actions| actions.iter().copied().map(Some).collect())
                .unwrap_or_else(|| vec![None]);
            for action in actions {
                match catalog::action_capability(tool, action) {
                    Some(cap) => assert!(
                        row.contains(&cap),
                        "{} {} {action:?} needs {}",
                        role.as_str(),
                        tool.name(),
                        cap.name()
                    ),
                    None => assert!(
                        matches!(
                            tool,
                            McpTool::Docs
                                | McpTool::Browser
                                | McpTool::ScheduleTask
                                | McpTool::ListScheduledTasks
                                | McpTool::DeleteScheduledTask
                        ),
                        "{} {} {action:?} has no capability",
                        role.as_str(),
                        tool.name()
                    ),
                }
            }
        }
    }
}

#[test]
fn capability_less_docs_survives_only_unnarrowed() {
    let implementer = project_tools_for_role(CanonicalRole::Implementer, &surface(None));
    assert!(implementer.iter().any(|tool| tool.name == "akort.docs"));
    let narrowed =
        project_tools_for_role(CanonicalRole::Implementer, &surface(Some(&["plan_read"])));
    assert!(narrowed.iter().all(|tool| tool.name != "akort.docs"));
}
