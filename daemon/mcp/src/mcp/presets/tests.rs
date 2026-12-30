// SPDX-License-Identifier: AGPL-3.0-only
use super::*;

#[test]
fn the_preset_runs_a_subcommand_of_akortd() {
    let exe = std::env::current_exe().unwrap().canonicalize().unwrap();
    let (binary, encoded, transport_key) = prepare_preset_payload(Ok(exe.clone())).unwrap();
    assert_eq!((binary, &*transport_key), (exe.clone(), "stdio"));
    let config =
        ExternalMcpServerConfig::parse(AKORT_DESIGN_SERVER_KEY, encoded.as_bytes()).unwrap();
    let ExternalMcpTransport::Stdio { command, args, env } = config.transport else {
        panic!("the preset must use stdio");
    };
    assert_eq!(command, exe.to_str().unwrap());
    assert_eq!(args, [ConfigValue::Plain("design-mcp".into())]);
    assert!(env.is_empty());
    assert_eq!(config.workspace_root_flag.as_deref(), Some("--root"));
}

#[test]
fn a_missing_akortd_and_an_unsupported_platform_give_the_reason() {
    let gone = prepare_preset_payload(Ok(PathBuf::from("/nowhere/akortd (deleted)")));
    assert!(gone.unwrap_err().contains("/nowhere/akortd (deleted)"));
    let refused = prepare_preset_payload(Err("why".to_owned()));
    assert_eq!(refused.unwrap_err(), "why");
    if cfg!(unix) {
        assert!(own_binary().is_ok());
    } else {
        assert!(own_binary().unwrap_err().contains("not supported"));
    }
}

#[cfg(unix)]
#[test]
fn the_served_tools_are_the_allowed_ones_and_fit_the_budgets() {
    use crate::design::mcp::WorkspaceDesignService;
    use crate::harness::session_store::test_support::TempDir;
    use crate::mcp::{ToolDefinition, estimate_schema_tokens, format_external_tool_name};

    let dir = TempDir::new("design-mcp-tools");
    let service = WorkspaceDesignService::open(&dir.0.canonicalize().unwrap()).unwrap();
    let mut reply = Vec::new();
    let request = "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}\n";
    service.serve(request.as_bytes(), &mut reply).unwrap();
    let reply: serde_json::Value = serde_json::from_slice(&reply).unwrap();
    let tool = |item: &serde_json::Value, name: String| {
        let description = item["description"].as_str().unwrap().to_owned();
        ToolDefinition::new(name, description, item["inputSchema"].clone())
    };
    let listed = reply["result"]["tools"].as_array().unwrap();
    let names: Vec<&str> = listed
        .iter()
        .map(|item| item["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, AKORT_DESIGN_READ_ONLY_TOOLS);

    let own = listed.iter().zip(&names);
    let raw: Vec<_> = own.map(|(item, name)| tool(item, (*name).into())).collect();
    let tokens = estimate_schema_tokens(&raw);
    assert!(tokens <= AKORT_DESIGN_RAW_SCHEMA_TOKEN_BUDGET, "{tokens}");
    let namespaced: Vec<_> = listed
        .iter()
        .zip(&names)
        .map(|(item, name)| {
            let name = format_external_tool_name(AKORT_DESIGN_SERVER_KEY, name).unwrap();
            tool(item, name)
        })
        .collect();
    let tokens = estimate_schema_tokens(&namespaced);
    assert!(tokens <= AKORT_DESIGN_SCHEMA_TOKEN_BUDGET, "{tokens}");
}
