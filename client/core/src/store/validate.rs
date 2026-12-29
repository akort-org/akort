use super::{
    MAX_BROWSER_ORIGIN_REQUEST_ROW_BYTES, MAX_MODEL_APPROVAL_REQUEST_ROW_BYTES,
    MAX_UPDATE_STATUS_ROW_BYTES, estimate_owner_request_row_bytes,
    estimate_update_status_row_bytes,
};
use crate::{ClientError, v1};

/// Admits model-approval, browser-origin and action-prompt bodies: required fields, closed enums and their byte budgets.
pub(super) fn check_owner_request(req: &v1::OwnerRequest) -> Result<(), ClientError> {
    use v1::owner_request::Body;
    let max = match &req.body {
        Some(Body::ModelApproval(body)) => {
            require_text("model_approval.role_key", &body.role_key)?;
            let binding = body.binding.as_ref().ok_or_else(|| {
                ClientError::InvalidArgument("model_approval.binding is required".into())
            })?;
            akort_proto::validate_model_approval_binding(binding)?;
            MAX_MODEL_APPROVAL_REQUEST_ROW_BYTES
        }
        Some(Body::BrowserOrigin(body)) => {
            let binding = body.binding.as_ref().ok_or_else(|| {
                ClientError::InvalidArgument("browser_origin.binding is required".into())
            })?;
            akort_proto::validate_tab_binding(binding)?;
            akort_proto::validate_browser_origin(
                "browser_origin.target_origin",
                &body.target_origin,
            )?;
            akort_proto::optional_enum::<v1::BrowserTool>("browser_origin.tool", body.tool)?;
            require_text("browser_origin.target_origin", &body.target_origin)?;
            MAX_BROWSER_ORIGIN_REQUEST_ROW_BYTES
        }
        Some(Body::ActionPrompt(prompt)) => {
            akort_proto::validate_action_prompt_body(prompt)?;
            akort_proto::validate_action_prompt_owner_request_budget(req)?;
            return Ok(());
        }
        _ => return Ok(()),
    };
    let bytes = estimate_owner_request_row_bytes(req);
    if bytes > max {
        return Err(ClientError::InvalidArgument(format!(
            "owner_request row is {bytes} bytes; maximum is {max}"
        )));
    }
    Ok(())
}

pub(super) fn validate_update_status(status: &v1::UpdateStatus) -> Result<(), ClientError> {
    require_text("current_version", &status.current_version)?;
    akort_proto::optional_enum::<v1::UpdatePhase>("phase", status.phase)?;
    akort_proto::optional_enum::<v1::UpdateApplyTarget>("pending_target", status.pending_target)?;
    if let Some(policy) = &status.policy {
        akort_proto::optional_enum::<v1::UpdateChannel>("policy.channel", policy.channel)?;
    }
    let bytes = estimate_update_status_row_bytes(status);
    if bytes > MAX_UPDATE_STATUS_ROW_BYTES {
        return Err(ClientError::InvalidArgument(format!(
            "update_status row is {bytes} bytes; maximum is {MAX_UPDATE_STATUS_ROW_BYTES}"
        )));
    }
    Ok(())
}

pub(super) fn require_text(field: &'static str, value: &str) -> Result<(), ClientError> {
    if value.trim().is_empty() {
        return Err(ClientError::InvalidArgument(format!("{field} is required")));
    }
    Ok(())
}

pub(super) fn non_empty(value: &str) -> Option<&str> {
    (!value.is_empty()).then_some(value)
}
