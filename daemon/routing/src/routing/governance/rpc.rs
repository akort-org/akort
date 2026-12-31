use super::*;

#[doc(hidden)]
pub fn write_rejection(error: GovernanceError) -> Rejection {
    match error {
        GovernanceError::InvalidTuple(_) => crate::error::invalid(),
        GovernanceError::Stale => crate::error::issue(v1::IssueCode::RevisionConflict),
        GovernanceError::Rejected(reason) => crate::error::issue(match reason {
            RejectReason::HardCap
            | RejectReason::AccountIneligible
            | RejectReason::UnsupportedBinding { .. } => v1::IssueCode::GateBlocked,
            RejectReason::FallbackOnly => v1::IssueCode::PermissionDenied,
            RejectReason::EndpointChanged => v1::IssueCode::RevisionConflict,
            RejectReason::AccountNotRegistered => v1::IssueCode::NotFound,
        }),
        other => {
            tracing::error!(%other, "model governance write failed");
            crate::error::issue(v1::IssueCode::Unsupported)
        }
    }
}

#[doc(hidden)]
pub fn set_model_approval_policy(
    tx: &mut crate::storage::Tx,
    request: &akort_proto::v1::SetModelApprovalPolicyRequest,
) -> crate::storage::Decision {
    let policy = request.policy.as_ref().ok_or_else(crate::error::invalid)?;
    let current =
        load_policy(tx.sql, &policy.role_key, &policy.model_key).map_err(write_rejection)?;
    let expected_revision = request
        .meta
        .as_ref()
        .map_or(0, |meta| meta.expected_revision);
    if expected_revision != 0 && expected_revision != current.policy_revision {
        return Err(crate::error::revision_conflict(current.policy_revision));
    }
    let min_pct = policy
        .min_remaining_quota_pct
        .map(|pct| u8::try_from(pct).map_err(|_| crate::error::invalid()))
        .transpose()?;
    let rev = put_policy(
        tx.sql,
        &policy.role_key,
        &policy.model_key,
        policy.require_owner_approval,
        min_pct,
        tx.now.timestamp_millis(),
    )
    .map_err(write_rejection)?;
    Ok(crate::storage::Accepted::completed(
        rev,
        Some(tx.make_ref(
            "model_approval_policies",
            &format!("{}/{}", policy.role_key, policy.model_key),
            rev,
        )),
    ))
}

pub fn get_model_approval_policy(
    sql: &rusqlite::Connection,
    request: &akort_proto::v1::GetModelApprovalPolicyRequest,
) -> Result<akort_proto::v1::ModelApprovalPolicy, crate::error::DaemonError> {
    let policy =
        load_policy(sql, &request.role_key, &request.model_key).map_err(|error| match error {
            GovernanceError::InvalidTuple(field) => {
                crate::error::DaemonError::Invalid(format!("governance field {field} is invalid"))
            }
            GovernanceError::Db(error) => crate::error::DaemonError::Sqlite(error),
            other => crate::error::DaemonError::Invalid(other.to_string()),
        })?;
    Ok(v1::ModelApprovalPolicy {
        role_key: request.role_key.clone(),
        model_key: request.model_key.clone(),
        require_owner_approval: policy.require_owner_approval,
        min_remaining_quota_pct: policy.min_remaining_quota_pct.map(u32::from),
        policy_revision: policy.policy_revision,
    })
}
