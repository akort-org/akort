use akort_daemon_authz::authz::ActorKind;
use akort_proto::v1;
use serde_json::{Map, Value, json};

use crate::daemon::{Actor, AkortDaemon};
use crate::mcp::McpError;
use crate::mcp::catalog::{self, Access};
use crate::mcp::tools::{JsonRef, default_target, opt_str, opt_u32, reject_unknown_keys};

fn browser_attachment_json(attachment: &v1::Attachment) -> Value {
    let mut out = Map::new();
    out.insert("id".into(), attachment.id.clone().into());
    out.insert("media_type".into(), attachment.media_type.clone().into());
    out.insert("byte_size".into(), attachment.byte_size.into());
    out.insert("sha256".into(), attachment.sha256.clone().into());
    out.insert("name".into(), attachment.name.clone().into());
    if let Some(width) = attachment.width {
        out.insert("width".into(), width.into());
    }
    if let Some(height) = attachment.height {
        out.insert("height".into(), height.into());
    }
    if let Some(artifact) = &attachment.artifact {
        out.insert(
            "artifact".into(),
            serde_json::to_value(JsonRef::from(artifact)).expect("JsonRef serializes"),
        );
    }
    Value::Object(out)
}

fn browser_tool_kind(name: &str) -> Result<v1::BrowserTool, McpError> {
    Ok(match name {
        "tabs_context" => v1::BrowserTool::TabsContext,
        "tabs_create" => v1::BrowserTool::TabsCreate,
        "navigate" => v1::BrowserTool::Navigate,
        "resize_window" => v1::BrowserTool::ResizeWindow,
        "read_page" => v1::BrowserTool::ReadPage,
        "find" => v1::BrowserTool::Find,
        "get_page_text" => v1::BrowserTool::GetPageText,
        "screenshot" => v1::BrowserTool::Screenshot,
        "computer" => v1::BrowserTool::Computer,
        "form_input" => v1::BrowserTool::FormInput,
        "javascript_tool" => v1::BrowserTool::JavascriptTool,
        "upload_image" => v1::BrowserTool::UploadImage,
        "read_console_messages" => v1::BrowserTool::ReadConsoleMessages,
        "read_network_requests" => v1::BrowserTool::ReadNetworkRequests,
        "clip_capture" => v1::BrowserTool::ClipCapture,
        "gif_capture" => v1::BrowserTool::GifCapture,
        other => {
            return Err(McpError::InvalidArgument(format!(
                "unknown akort.browser tool {other:?}"
            )));
        }
    })
}

fn parse_browser_binding(
    actor: &Actor,
    args: &Map<String, Value>,
) -> Result<Option<v1::BrowserTabBinding>, McpError> {
    let Some(raw) = args.get("binding").filter(|raw| !raw.is_null()) else {
        return Ok(None);
    };
    let fields = raw
        .as_object()
        .ok_or_else(|| McpError::InvalidArgument("binding must be an object".into()))?;
    reject_unknown_keys(
        fields,
        &[
            "binding_id",
            "actor_id",
            "mission_id",
            "profile_id",
            "tab_id",
            "frame_id",
            "document_id",
            "origin",
            "attachment",
            "external_origin_approval",
        ],
    )?;
    let binding_id = opt_str(fields, "binding_id")?
        .or(opt_str(args, "binding_id")?)
        .filter(|id| !id.is_empty())
        .map(str::to_owned);
    let field = |key: &str| -> Result<String, McpError> {
        Ok(opt_str(fields, key)?.unwrap_or_default().to_owned())
    };
    let default_mission = match &actor.kind {
        ActorKind::Agent { mission_id, .. } => mission_id.as_str(),
        ActorKind::Owner | ActorKind::Device | ActorKind::Bridge { .. } => "",
    };
    let actor_id = {
        let value = field("actor_id")?;
        if value.is_empty() {
            actor.principal.clone()
        } else {
            value
        }
    };
    let mission_id = {
        let value = field("mission_id")?;
        if value.is_empty() {
            default_mission.to_owned()
        } else {
            value
        }
    };
    let attachment = opt_str(fields, "attachment")?
        .map(|value| match value {
            "akort_tab_group" => Ok(v1::BrowserTabAttachment::AkortTabGroup as i32),
            "user_attached" => Ok(v1::BrowserTabAttachment::UserAttached as i32),
            other => Err(McpError::InvalidArgument(format!(
                "unknown binding attachment {other:?}"
            ))),
        })
        .transpose()?;
    let external_origin_approval = opt_str(fields, "external_origin_approval")?
        .map(|value| match value {
            "not_required" => Ok(v1::ExternalOriginApproval::NotRequired as i32),
            "pending" => Ok(v1::ExternalOriginApproval::Pending as i32),
            "approved" => Ok(v1::ExternalOriginApproval::Approved as i32),
            "denied" => Ok(v1::ExternalOriginApproval::Denied as i32),
            other => Err(McpError::InvalidArgument(format!(
                "unknown external_origin_approval {other:?}"
            ))),
        })
        .transpose()?
        .or(Some(v1::ExternalOriginApproval::NotRequired as i32));
    Ok(Some(v1::BrowserTabBinding {
        r#ref: binding_id.map(|id| v1::Ref {
            kind: crate::browser::BINDING_REF_KIND.into(),
            id,
            ..Default::default()
        }),
        actor_id,
        mission_id,
        profile_id: field("profile_id")?,
        tab_id: field("tab_id")?,
        frame_id: field("frame_id")?,
        document_id: field("document_id")?,
        origin: field("origin")?,
        attachment,
        external_origin_approval,
    }))
}

pub(super) async fn handle_browser(
    daemon: &AkortDaemon,
    actor: &Actor,
    access: Access,
    tool_name: &str,
    args: &Map<String, Value>,
) -> Result<(Value, bool), McpError> {
    reject_unknown_keys(
        args,
        &[
            "tool",
            "binding",
            "binding_id",
            "call_id",
            "arguments",
            "mission_id",
            "client_request_id",
            "page_token",
            "limit",
        ],
    )?;
    if matches!(access, Access::ReadOnly | Access::ReadOnlyGrantable)
        && !catalog::BROWSER_READ_ONLY_TOOLS.contains(&tool_name)
    {
        return Err(McpError::PermissionDenied(format!(
            "akort.browser tool {tool_name:?} is not permitted under {access:?} access"
        )));
    }
    if tool_name == "list_bindings" {
        let mission_override = opt_str(args, "mission_id")?;
        let target = default_target(daemon, actor, mission_override, None, None, None, None);
        let response = daemon
            .read_tab_bindings(
                actor,
                v1::ListTabBindingsRequest {
                    window: Some(v1::Window {
                        target: Some(target),
                        page: Some(v1::PageRequest {
                            page_size: opt_u32(args, "limit")?.unwrap_or_default(),
                            page_token: opt_str(args, "page_token")?.unwrap_or_default().to_owned(),
                        }),
                        ..Default::default()
                    }),
                },
            )
            .await?;
        let bindings: Vec<Value> = response
            .rows
            .iter()
            .map(crate::browser::binding_json)
            .collect();
        let page = response.page.as_ref().map(|page| {
            json!({
                "next_page_token": page.next_page_token,
                "has_more": page.has_more,
                "total_count_hint": page.total_count_hint,
            })
        });
        return Ok((json!({ "bindings": bindings, "page": page }), false));
    }
    let tool = browser_tool_kind(tool_name)?;
    let binding = parse_browser_binding(actor, args)?;
    let call_id = opt_str(args, "call_id")?
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| uuid::Uuid::now_v7().to_string());
    let arguments_json = match args.get("arguments") {
        None | Some(Value::Null) => "{}".to_owned(),
        Some(Value::Object(map)) => serde_json::to_string(map)?,
        Some(_) => {
            return Err(McpError::InvalidArgument(
                "arguments must be an object".into(),
            ));
        }
    };
    let mission_id = opt_str(args, "mission_id")?
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .or_else(|| match &actor.kind {
            // An owner-attached binding names the `user-attached` mission, never the calling agent's.
            ActorKind::Agent { mission_id, .. } => Some(mission_id.clone()),
            ActorKind::Owner | ActorKind::Device | ActorKind::Bridge { .. } => binding
                .as_ref()
                .filter(|b| !b.mission_id.is_empty())
                .map(|b| b.mission_id.clone()),
        });
    let request = v1::BrowserToolRequest {
        target: Some(v1::Target {
            environment_id: daemon.environment_id().to_owned(),
            mission_id,
            ..Default::default()
        }),
        call_id,
        tool: Some(tool as i32),
        binding,
        arguments_json,
    };
    let response = daemon.invoke_browser_tool(actor, request).await?;
    let attachments: Vec<Value> = response
        .attachments
        .iter()
        .map(browser_attachment_json)
        .collect();
    let payload = match response.outcome {
        Some(v1::browser_tool_response::Outcome::ResultJson(raw)) => {
            let result = serde_json::from_str::<Value>(&raw).unwrap_or(Value::String(raw));
            json!({
                "call_id": response.call_id,
                "outcome": "ok",
                "result": result,
                "attachments": attachments,
            })
        }
        Some(v1::browser_tool_response::Outcome::ApprovalRequest(reference)) => json!({
            "call_id": response.call_id,
            "outcome": "approval_request",
            "approval_request": serde_json::to_value(JsonRef::from(&reference)).expect("JsonRef serializes"),
            "attachments": attachments,
        }),
        Some(v1::browser_tool_response::Outcome::Error(error)) => json!({
            "call_id": response.call_id,
            "outcome": "error",
            "error": { "code": error.code, "message": error.message },
            "attachments": attachments,
        }),
        None => {
            return Err(McpError::Internal(
                "daemon returned no browser tool outcome".into(),
            ));
        }
    };
    Ok((payload, false))
}
