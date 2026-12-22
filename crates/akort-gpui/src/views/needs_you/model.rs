//! Pure projections of owner requests, policies and tab bindings.

use super::request_id;
use crate::v1;

pub fn request_matches_approvals_filter(req: &v1::OwnerRequest) -> bool {
    matches!(
        req.body,
        Some(
            v1::owner_request::Body::Approval(_)
                | v1::owner_request::Body::Grant(_)
                | v1::owner_request::Body::ModelApproval(_)
                | v1::owner_request::Body::BrowserOrigin(_)
        )
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelApprovalLabels {
    pub allow_label: String,
    pub fallback_label: String,
    pub route_spec: String,
    pub account_id: String,
    pub policy_revision: u64,
    pub account_generation: u64,
}

const ABSENT_EFFORT: &str = "<absent>";

pub(super) fn display_effort(value: &str) -> Option<&str> {
    let trimmed = value.trim();
    (!trimmed.is_empty() && trimmed != ABSENT_EFFORT).then_some(trimmed)
}

pub fn format_model_approval_labels(body: &v1::ModelApprovalBody) -> ModelApprovalLabels {
    let binding = body.binding.as_ref();
    let selected_model = binding
        .map(|b| b.selected_model.trim())
        .filter(|model| !model.is_empty())
        .unwrap_or_else(|| body.primary_model.trim());
    let effort = binding.and_then(|b| display_effort(&b.reasoning_effort));
    let allow_label = match (selected_model.is_empty(), effort) {
        (false, Some(effort)) => format!("Allow {selected_model} ({effort})"),
        (false, None) => format!("Allow {selected_model}"),
        (true, _) => "Allow model".to_owned(),
    };
    let role_label = if body.role_key.trim().is_empty() {
        "role"
    } else {
        body.role_key.trim()
    };
    let primary_label = body.primary_model.trim();
    let fallback_label = if primary_label.is_empty() {
        format!("Use standard {role_label}")
    } else {
        format!("Use standard {role_label} ({primary_label})")
    };
    ModelApprovalLabels {
        allow_label,
        fallback_label,
        route_spec: binding.map(|b| b.route_spec.clone()).unwrap_or_default(),
        account_id: binding.map(|b| b.account_id.clone()).unwrap_or_default(),
        policy_revision: binding.map_or(0, |b| b.policy_revision),
        account_generation: binding.map_or(0, |b| b.account_generation),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserOriginCardView {
    pub tool_label: &'static str,
    pub bound_origin: String,
    pub target_origin: String,
    pub binding_id: String,
    pub profile_id: String,
    pub tab_id: String,
    pub frame_id: String,
    pub attachment_label: &'static str,
    pub summary: String,
}

pub(super) fn browser_tool_label(tool: Option<i32>) -> &'static str {
    match tool.and_then(|raw| v1::BrowserTool::try_from(raw).ok()) {
        Some(v1::BrowserTool::TabsContext) => "Tabs context",
        Some(v1::BrowserTool::TabsCreate) => "Tabs create",
        Some(v1::BrowserTool::Navigate) => "Navigate",
        Some(v1::BrowserTool::ResizeWindow) => "Resize window",
        Some(v1::BrowserTool::ReadPage) => "Read page",
        Some(v1::BrowserTool::Find) => "Find",
        Some(v1::BrowserTool::GetPageText) => "Get page text",
        Some(v1::BrowserTool::Screenshot) => "Screenshot",
        Some(v1::BrowserTool::Computer) => "Computer",
        Some(v1::BrowserTool::FormInput) => "Form input",
        Some(v1::BrowserTool::JavascriptTool) => "JavaScript tool",
        Some(v1::BrowserTool::UploadImage) => "Upload image",
        Some(v1::BrowserTool::ReadConsoleMessages) => "Read console messages",
        Some(v1::BrowserTool::ReadNetworkRequests) => "Read network requests",
        Some(v1::BrowserTool::ClipCapture) => "Clip capture",
        Some(v1::BrowserTool::GifCapture) => "GIF capture",
        None => "Browser tool",
    }
}

pub(super) fn attachment_label(attachment: Option<i32>) -> &'static str {
    match attachment.and_then(|raw| v1::BrowserTabAttachment::try_from(raw).ok()) {
        Some(v1::BrowserTabAttachment::AkortTabGroup) => "Akort tab group",
        Some(v1::BrowserTabAttachment::UserAttached) => "User-attached tab",
        None => "Unknown attachment",
    }
}

pub(super) fn external_origin_approval_label(approval: Option<i32>) -> &'static str {
    match approval.and_then(|raw| v1::ExternalOriginApproval::try_from(raw).ok()) {
        Some(v1::ExternalOriginApproval::NotRequired) => "Not required",
        Some(v1::ExternalOriginApproval::Pending) => "Pending",
        Some(v1::ExternalOriginApproval::Approved) => "Approved",
        Some(v1::ExternalOriginApproval::Denied) => "Denied",
        None => "Unknown",
    }
}

pub(super) fn binding_id(binding: &v1::BrowserTabBinding) -> &str {
    binding.r#ref.as_ref().map_or("", |r| r.id.as_str())
}

pub fn format_browser_origin_card(body: &v1::BrowserOriginApprovalBody) -> BrowserOriginCardView {
    let binding = body.binding.as_ref();
    BrowserOriginCardView {
        tool_label: browser_tool_label(body.tool),
        bound_origin: binding.map(|b| b.origin.clone()).unwrap_or_default(),
        target_origin: body.target_origin.clone(),
        binding_id: binding.map(binding_id).unwrap_or_default().to_owned(),
        profile_id: binding.map(|b| b.profile_id.clone()).unwrap_or_default(),
        tab_id: binding.map(|b| b.tab_id.clone()).unwrap_or_default(),
        frame_id: binding.map(|b| b.frame_id.clone()).unwrap_or_default(),
        attachment_label: attachment_label(binding.and_then(|b| b.attachment)),
        summary: body.summary.clone(),
    }
}

pub(super) fn resolved_timestamp_key(resolution: &v1::RequestResolution) -> (i64, i32) {
    resolution
        .resolved_at
        .as_ref()
        .map_or((0, 0), |ts| (ts.seconds, ts.nanos))
}

pub fn resolved_model_approvals(
    snapshot: &akort_client::StoreSnapshot,
) -> Vec<(
    &v1::OwnerRequest,
    &v1::ModelApprovalBody,
    &v1::RequestResolution,
)> {
    let mut rows: Vec<(
        &v1::OwnerRequest,
        &v1::ModelApprovalBody,
        &v1::RequestResolution,
    )> = snapshot
        .requests
        .values()
        .filter_map(|req| {
            let Some(v1::owner_request::Body::ModelApproval(body)) = &req.body else {
                return None;
            };
            let resolution = req.resolution.as_ref()?;
            Some((req, body, resolution))
        })
        .collect();
    rows.sort_by(|a, b| {
        resolved_timestamp_key(b.2)
            .cmp(&resolved_timestamp_key(a.2))
            .then_with(|| request_id(b.0).cmp(&request_id(a.0)))
    });
    rows
}

pub fn active_browser_tab_bindings(
    snapshot: &akort_client::StoreSnapshot,
) -> Vec<&v1::BrowserTabBinding> {
    let mut rows: Vec<&v1::BrowserTabBinding> = snapshot.tab_bindings.values().collect();
    rows.sort_by(|a, b| binding_id(a).cmp(binding_id(b)));
    rows
}

pub(super) fn approval_preview_lines(approval: &v1::ApprovalBody) -> Option<Vec<(String, bool)>> {
    let mut lines = Vec::new();
    if let Some(cmd) = approval
        .command_preview
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        lines.push((cmd.to_owned(), true));
    }
    if let Some(payload) = approval
        .payload_preview
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        lines.push((payload.to_owned(), false));
    }
    (!lines.is_empty()).then_some(lines)
}

pub(super) fn failed_ci_display(ci: &v1::FailedCiBody) -> (Option<&str>, Option<&str>) {
    let location = ci
        .location
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let excerpt = ci
        .excerpt
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    (location, excerpt)
}
