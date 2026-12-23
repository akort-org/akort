use akort_proto::ConversionError;
use tonic::Status;

use crate::v1;

fn admitted(result: Result<(), ConversionError>) -> Result<(), Status> {
    result.map_err(|error| Status::invalid_argument(error.to_string()))
}

fn present<'a, T>(value: &'a Option<T>, field: &'static str) -> Result<&'a T, ConversionError> {
    value.as_ref().ok_or(ConversionError::Missing { field })
}

pub fn add_account_source(request: &v1::AddAccountSourceRequest) -> Result<(), Status> {
    let source = present(&request.source, "source")
        .map_err(|error| Status::invalid_argument(error.to_string()))?;
    let is_local = source.kind == Some(v1::AccountSourceKind::Local as i32);
    if let Some(raw) = request.import_source_path.as_deref() {
        if raw.trim().is_empty() || raw != raw.trim() {
            return Err(Status::invalid_argument(
                "import_source_path must not be empty or have leading/trailing whitespace",
            ));
        }
        if !is_local {
            return Err(Status::invalid_argument(
                "import_source_path is only supported for Local account sources",
            ));
        }
        if !matches!(source.harness_key.as_str(), "claude" | "codex") {
            return Err(Status::invalid_argument(format!(
                "import_source_path is not supported for provider {:?}",
                source.harness_key
            )));
        }
        if raw.contains('\0') || raw.len() > akort_proto::MAX_ACCOUNT_HOME_PATH_BYTES {
            return Err(Status::invalid_argument(
                "import_source_path must not contain NUL bytes or exceed 4096 bytes",
            ));
        }
        let path = std::path::Path::new(raw);
        if !path.is_absolute() {
            return Err(Status::invalid_argument(
                "import_source_path must be an absolute path",
            ));
        }
        if path.components().any(|c| {
            matches!(
                c,
                std::path::Component::CurDir | std::path::Component::ParentDir
            )
        }) || raw.split(['/', '\\']).any(|s| matches!(s, "." | ".."))
        {
            return Err(Status::invalid_argument(
                "import_source_path must not contain `.` or `..` components",
            ));
        }
    }
    if is_local && source.home_path.as_deref().is_none_or(str::is_empty) {
        crate::routing::accounts::single_component("harness_key", &source.harness_key)
            .map_err(|error| Status::invalid_argument(error.to_string()))?;
        if let Some(id) = source
            .r#ref
            .as_ref()
            .map(|r| r.id.as_str())
            .filter(|id| !id.is_empty())
        {
            crate::routing::accounts::single_component("account_id", id)
                .map_err(|error| Status::invalid_argument(error.to_string()))?;
        }
        let mut derived = source.clone();
        derived.home_path = Some(if cfg!(windows) {
            r"C:\akort-derived".into()
        } else {
            "/akort-derived".into()
        });
        return admitted(akort_proto::validate_account_source(&derived));
    }
    admitted(akort_proto::validate_account_source(source))
}

/// Only the name is vetted here, so its refusal reaches the client with a reason.
pub fn launch_local_account_login(
    request: &v1::LaunchLocalAccountLoginRequest,
) -> Result<(), Status> {
    let Some(name) = request.account_name.as_deref() else {
        return Ok(());
    };
    if !request.source_id.is_empty() {
        return Err(Status::invalid_argument(
            "account_name names a new account, so source_id must be empty",
        ));
    }
    akort_proto::account_name::named_account(&request.provider_key, name)
        .map(drop)
        .map_err(Status::invalid_argument)
}

pub fn update_account_source(request: &v1::UpdateAccountSourceRequest) -> Result<(), Status> {
    admitted(present(&request.source, "source").and_then(akort_proto::validate_account_source))
}

pub fn set_model_approval_policy(
    request: &v1::SetModelApprovalPolicyRequest,
) -> Result<(), Status> {
    admitted(
        present(&request.policy, "policy").and_then(akort_proto::validate_model_approval_policy),
    )
}

pub fn approve_model(request: &v1::ApproveModelRequest) -> Result<(), Status> {
    admitted(akort_proto::validate_approve_model(request))
}

pub fn attach_design(request: &v1::AttachDesignRequest) -> Result<(), Status> {
    admitted(akort_proto::validate_attach_design(request))
}

pub fn waive_design_gate(request: &v1::WaiveDesignGateRequest) -> Result<(), Status> {
    admitted(akort_proto::validate_waive_design_gate(request))
}

pub fn approve_design(request: &v1::ApproveDesignRequest) -> Result<(), Status> {
    admitted(akort_proto::validate_approve_design(request))
}

pub fn revise_design(request: &v1::ReviseDesignRequest) -> Result<(), Status> {
    admitted(akort_proto::validate_revise_design(request))
}

pub fn create_thread_read_grant(request: &v1::CreateThreadReadGrantRequest) -> Result<(), Status> {
    admitted(akort_proto::validate_create_thread_read_grant(request))
}

pub fn bind_tab(request: &v1::BindTabRequest) -> Result<(), Status> {
    admitted(akort_proto::validate_bind_tab(request))
}

pub fn send(request: &v1::SendRequest) -> Result<(), Status> {
    admitted(akort_proto::validate_send_request(request))
}

pub fn send_with_attachments(request: &v1::SendWithAttachmentsRequest) -> Result<(), Status> {
    admitted(akort_proto::validate_send_with_attachments_request(request))
}

pub fn rename_mission(request: &v1::RenameMissionRequest) -> Result<(), Status> {
    admitted(akort_proto::validate_rename_mission_request(request))
}

pub fn regenerate_mission_title(request: &v1::RegenerateMissionTitleRequest) -> Result<(), Status> {
    admitted(akort_proto::validate_regenerate_mission_title_request(
        request,
    ))
}

pub fn clear_context(request: &v1::ClearContextRequest) -> Result<(), Status> {
    admitted(akort_proto::validate_clear_context_request(request))
}
