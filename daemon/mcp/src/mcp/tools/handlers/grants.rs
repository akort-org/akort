use akort_daemon_authz::authz::{self, ReadScope};
use akort_proto::v1;
use serde_json::{Map, Value, json};

use crate::daemon::{Actor, AkortDaemon};
use crate::mcp::McpError;
use crate::mcp::tools::labels::receipt_to_json;
use crate::mcp::tools::{
    JsonRef, build_meta, default_target, opt_ref, opt_str, opt_u64, reject_unknown_keys, req_str,
    req_u64,
};
use crate::state::ref_id;

pub(super) async fn dispatch_file_grant(
    daemon: &AkortDaemon,
    actor: &Actor,
    args: &Map<String, Value>,
    request_id: &str,
) -> Result<(Value, bool), McpError> {
    reject_unknown_keys(
        args,
        &[
            "action",
            "node_id",
            "repo_id",
            "ownership_version",
            "paths",
            "batch_ref",
            "grant_ref",
            "expected_revision",
            "client_request_id",
        ],
    )?;
    let action = req_str(args, "action")?;
    let node_id = opt_str(args, "node_id")?;
    let expected_revision = opt_u64(args, "expected_revision")?.unwrap_or(0);
    let target = default_target(daemon, actor, None, node_id, None, None, None);
    let meta = build_meta(request_id, actor, target, expected_revision);
    let receipt = match action {
        "grant" => {
            let repo_id = req_str(args, "repo_id")?.to_owned();
            let ownership_version = opt_u64(args, "ownership_version")?.unwrap_or(0);
            let batch_ref = opt_ref(args, "batch_ref")?;
            let paths: Vec<String> = match args.get("paths") {
                None | Some(Value::Null) => Vec::new(),
                Some(raw) => serde_json::from_value(raw.clone())
                    .map_err(|err| McpError::InvalidArgument(format!("invalid paths: {err}")))?,
            };
            daemon
                .submit(
                    actor,
                    v1::GrantFilesRequest {
                        meta,
                        repo_id,
                        ownership_version,
                        paths,
                        batch_ref,
                    },
                )
                .await?
        }
        "release" => {
            let grant_ref = opt_ref(args, "grant_ref")?
                .ok_or_else(|| McpError::InvalidArgument("grant_ref is required".into()))?;
            let repo_id = opt_str(args, "repo_id")?.unwrap_or_default().to_owned();
            let ownership_version = opt_u64(args, "ownership_version")?.unwrap_or(0);
            daemon
                .submit(
                    actor,
                    v1::ReleaseFilesRequest {
                        meta,
                        grant_ref: Some(grant_ref),
                        repo_id,
                        ownership_version,
                    },
                )
                .await?
        }
        other => {
            return Err(McpError::InvalidArgument(format!(
                "unknown file_grant action {other:?}"
            )));
        }
    };
    Ok(receipt_to_json(&receipt))
}

pub(super) async fn dispatch_contract_read(
    daemon: &AkortDaemon,
    actor: &Actor,
    args: &Map<String, Value>,
) -> Result<(Value, bool), McpError> {
    reject_unknown_keys(args, &["mission_id", "name"])?;
    let mission_id = opt_str(args, "mission_id")?.map(str::to_owned);
    let name_filter = opt_str(args, "name")?.map(str::to_owned);
    let mission_filter = mission_id.clone();
    let payload = daemon
        .read_visible(
            actor,
            ReadScope::Contracts { mission_id },
            move |state, viewer| {
                let contracts: Vec<Value> = state
                    .tables
                    .contracts
                    .values()
                    .filter(|c| {
                        authz::contract_in_mission(viewer, c)
                            && mission_filter.as_deref().is_none_or(|m| c.mission_id == m)
                            && name_filter.as_deref().is_none_or(|n| c.name == n)
                    })
                    .map(|c| {
                        json!({
                            "contract_id": ref_id(&c.r#ref),
                            "name": c.name,
                            "version": c.version,
                            "mission_id": c.mission_id,
                            "publisher_node_id": c.publisher_node_id,
                            "signature_ref": c.signature_ref.as_ref().map(JsonRef::from),
                        })
                    })
                    .collect();
                json!({ "contracts": contracts })
            },
        )
        .await?;
    Ok((payload, false))
}

pub(super) async fn dispatch_contract_publish(
    daemon: &AkortDaemon,
    actor: &Actor,
    args: &Map<String, Value>,
    request_id: &str,
) -> Result<(Value, bool), McpError> {
    reject_unknown_keys(
        args,
        &[
            "node_id",
            "name",
            "expected_version",
            "signature_ref",
            "expected_revision",
            "client_request_id",
        ],
    )?;
    let node_id = req_str(args, "node_id")?;
    let name = req_str(args, "name")?.to_owned();
    let expected_version = req_u64(args, "expected_version")?;
    let signature_ref = opt_ref(args, "signature_ref")?
        .ok_or_else(|| McpError::InvalidArgument("signature_ref is required".into()))?;
    let expected_revision = opt_u64(args, "expected_revision")?.unwrap_or(0);
    let target = default_target(daemon, actor, None, Some(node_id), None, None, None);
    let receipt = daemon
        .submit(
            actor,
            v1::PublishContractRequest {
                meta: build_meta(request_id, actor, target, expected_revision),
                signature_ref: Some(signature_ref),
                name,
                expected_version,
            },
        )
        .await?;
    Ok(receipt_to_json(&receipt))
}
