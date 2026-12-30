use akort_daemon_authz::authz::CanonicalRole;

use crate::mcp::catalog::{DELEGATE_CUSTOM_TOOL_NAME, McpTool};
use crate::mcp::tools::{RoleSurface, project_tools_for_role};

#[test]
fn no_spawn_tool_schema_exposes_model_provider_or_effort() {
    const FORBIDDEN: [&str; 8] = [
        "model",
        "model_key",
        "provider",
        "effort",
        "effort_key",
        "reasoning_effort",
        "harness_key",
        "pool_key",
    ];
    fn walk(value: &serde_json::Value, path: &str, found: &mut Vec<String>) {
        match value {
            serde_json::Value::Object(map) => {
                for (key, child) in map {
                    let here = format!("{path}.{key}");
                    if FORBIDDEN.contains(&key.as_str()) {
                        found.push(here.clone());
                    }
                    walk(child, &here, found);
                }
            }
            serde_json::Value::Array(items) => {
                items.iter().for_each(|item| walk(item, path, found));
            }
            _ => {}
        }
    }
    let surface = RoleSurface {
        allowed_builtin_tools: None,
        custom_roles: vec!["docs-writer".into()],
    };
    let mut checked = std::collections::BTreeSet::new();
    for role in CanonicalRole::ALL {
        for tool in project_tools_for_role(role, &surface) {
            let spawns = McpTool::from_name(&tool.name).is_some_and(|t| t.spawn_action().is_some());
            if !(spawns || tool.name == DELEGATE_CUSTOM_TOOL_NAME) {
                continue;
            }
            let mut found = Vec::new();
            walk(&tool.input_schema, &tool.name, &mut found);
            assert!(found.is_empty(), "spawn tool exposes overrides: {found:?}");
            checked.insert(tool.name);
        }
    }
    assert_eq!(
        checked.len(),
        10,
        "nine spawn tools plus delegate_custom: {checked:?}"
    );
}
