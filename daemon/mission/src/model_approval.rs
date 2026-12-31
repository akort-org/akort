use akort_proto::v1;
use rusqlite::{OptionalExtension, params};

use crate::error::Rejection;
use crate::mission::blockers::{Notice, close_request};
use crate::routing::governance::{
    ApprovalTuple, GovernanceError, decide_approval, exact_id, write_rejection,
};

/// F224: closes the matching `OwnerRequest` if one exists.
fn resolve_model_owner_request(
    tx: &mut crate::storage::Tx,
    request_id: &str,
    decision: v1::ApprovalDecision,
    approved_binding: Option<&ApprovalTuple>,
) -> Result<(), Rejection> {
    let Some(owner_request) = tx.get::<v1::OwnerRequest>(request_id).cloned() else {
        return Ok(());
    };
    if owner_request.resolution.is_some() {
        return Err(crate::error::revision_conflict(crate::mission::revision(
            &owner_request.r#ref,
        )));
    }
    let Some(v1::owner_request::Body::ModelApproval(body)) = owner_request.body.as_ref() else {
        return Ok(());
    };
    if let Some(expected) = approved_binding {
        let Some(binding) = body.binding.as_ref() else {
            return Err(crate::error::revision_conflict(crate::mission::revision(
                &owner_request.r#ref,
            )));
        };
        let tuple = ApprovalTuple::from_binding(binding).map_err(write_rejection)?;
        if &tuple != expected {
            return Err(crate::error::revision_conflict(crate::mission::revision(
                &owner_request.r#ref,
            )));
        }
    }
    let answer = v1::RequestAnswer {
        answer: Some(v1::request_answer::Answer::Approval(decision as i32)),
    };
    let notice = Notice {
        key: format!("model_approval:{request_id}"),
        text: format!("Your model approval request {request_id} was decided."),
    };
    close_request(tx, owner_request, answer, notice).map(drop)
}

#[doc(hidden)]
pub fn approve_model(
    tx: &mut crate::storage::Tx,
    request: &akort_proto::v1::ApproveModelRequest,
) -> crate::storage::Decision {
    let request_id = exact_id("request_id", &request.request_id).map_err(write_rejection)?;
    let binding = request.binding.as_ref().ok_or_else(crate::error::invalid)?;
    let tuple = ApprovalTuple::from_binding(binding).map_err(write_rejection)?;
    decide_approval(
        tx.sql,
        &binding.role_key,
        request_id,
        &tuple,
        true,
        tx.actor,
        tx.now.timestamp_millis(),
    )
    .map_err(write_rejection)?;
    resolve_model_owner_request(
        tx,
        request_id,
        v1::ApprovalDecision::AllowOnce,
        Some(&tuple),
    )?;
    let mission_id: Option<String> = tx
        .sql
        .prepare_cached(
            "SELECT requester_mission_id FROM model_approval_bindings WHERE approval_id = ?1",
        )
        .and_then(|mut statement| statement.query_row(params![request_id], |row| row.get(0)))
        .optional()
        .map_err(|error| write_rejection(GovernanceError::Db(error)))?;
    if let Some(mission_id) = mission_id.as_deref().filter(|m| !m.is_empty()) {
        crate::mission::person_work::stamp(tx, mission_id)?;
    }
    Ok(crate::storage::Accepted::completed(
        1,
        Some(tx.make_ref("model_approvals", request_id, 1)),
    ))
}

#[doc(hidden)]
pub fn deny_model(
    tx: &mut crate::storage::Tx,
    request: &akort_proto::v1::DenyModelRequest,
) -> crate::storage::Decision {
    let request_id = exact_id("request_id", &request.request_id).map_err(write_rejection)?;
    let changed = tx
        .sql
        .prepare_cached(
            "UPDATE model_approval_bindings SET state = 'denied', decided_at_ms = ?2, decided_by = ?3
             WHERE approval_id = ?1 AND state = 'pending'",
        )
        .and_then(|mut statement| {
            statement.execute(params![
                request_id,
                tx.now.timestamp_millis(),
                tx.actor,
            ])
        })
        .map_err(|error| write_rejection(GovernanceError::Db(error)))?;
    if changed == 0 {
        let exists = tx
            .sql
            .prepare_cached(
                "SELECT 1 FROM model_approval_bindings
                 WHERE approval_id = ?1",
            )
            .and_then(|mut statement| statement.exists(params![request_id]))
            .map_err(|error| write_rejection(GovernanceError::Db(error)))?;
        return Err(if exists {
            crate::error::issue(v1::IssueCode::RevisionConflict)
        } else {
            crate::error::not_found()
        });
    }
    resolve_model_owner_request(tx, request_id, v1::ApprovalDecision::Deny, None)?;
    Ok(crate::storage::Accepted::completed(
        1,
        Some(tx.make_ref("model_approvals", request_id, 1)),
    ))
}
