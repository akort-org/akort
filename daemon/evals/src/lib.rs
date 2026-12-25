// SPDX-License-Identifier: AGPL-3.0-only
pub mod behavioral;
pub mod cases;
pub mod cli;
pub mod gate;
pub mod mcp_driver;
pub mod plan_grade;
pub mod provider;
pub mod red_first;
pub mod redact;
pub mod report;

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use akort_daemon::authz::CanonicalRole;
use akort_daemon::mcp::tools::ToolDefinition;
use akort_daemon::mcp::{
    MAX_COORDINATOR_SCHEMA_TOKENS, MAX_WORKER_SCHEMA_TOKENS, estimate_schema_tokens,
    list_tools_for_role,
};

pub const EXPECTED_COUNTS: [usize; 11] = [23, 22, 27, 11, 11, 11, 8, 12, 9, 11, 7];

/// The harness key of every production provider.
pub fn adapters() -> Vec<&'static str> {
    let port = akort_daemon::harness::providers::account_port();
    let entries = port.catalog().entries().iter();
    entries.map(|entry| entry.meta.harness_key).collect()
}

pub const fn is_coordinator(role: CanonicalRole) -> bool {
    matches!(
        role,
        CanonicalRole::Root | CanonicalRole::SubCoordinator | CanonicalRole::Lead
    )
}

pub const fn schema_token_cap(role: CanonicalRole) -> usize {
    if is_coordinator(role) {
        MAX_COORDINATOR_SCHEMA_TOKENS
    } else {
        MAX_WORKER_SCHEMA_TOKENS
    }
}

pub fn listed_tools(role: CanonicalRole) -> Vec<ToolDefinition> {
    list_tools_for_role(role)
}

pub fn listed_tool_names(role: CanonicalRole) -> BTreeSet<String> {
    listed_tools(role).into_iter().map(|t| t.name).collect()
}

pub fn schema_tokens(role: CanonicalRole) -> usize {
    estimate_schema_tokens(&listed_tools(role))
}

pub fn role_tools_case() -> BTreeMap<String, Vec<String>> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../evals/cases/role_tools.json");
    let text = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {path:?}: {e}"));
    let doc: serde_json::Value = serde_json::from_str(&text).expect("role_tools.json parses");
    serde_json::from_value(doc["roles"].clone()).expect("roles is a role -> names map")
}
