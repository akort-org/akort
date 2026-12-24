use akort_proto::v1;
use rusqlite::params;

use crate::error::Rejection;
use crate::routing::governance::{
    ApprovalTuple, GovernanceError, decide_approval, exact_id, write_rejection,
};

/// F224: resolves the matching `OwnerRequest` if one exists, waking a parked source agent when no blocker remains.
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
    let mut owner_request = owner_request;
    owner_request.resolution = Some(v1::RequestResolution {
        actor_id: tx.actor.to_owned(),
        device_id: tx.device.to_owned(),
        resolved_at: Some(crate::clock::ts(tx.now)),
        answer: Some(v1::RequestAnswer {
            answer: Some(v1::request_answer::Answer::Approval(decision as i32)),
        }),
    });
    crate::mission::bump(&mut owner_request.r#ref);
    let source = owner_request.source_id.clone();
    tx.put(owner_request);
    let still_blocked = tx
        .rows::<v1::OwnerRequest>()
        .values()
        .any(|other| other.source_id == source && other.blocking && other.resolution.is_none());
    if !still_blocked {
        crate::scheduler::resume_after_model_approval(tx, &source, request_id)?;
    }
    if let Some(mission_id) = crate::mission::mission_of_agent(tx.state(), &source) {
        crate::mission::refresh_mission(tx, &mission_id);
    }
    Ok(())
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
             WHERE approval_id = ?1 AND state = 'pending'
               AND requester_mission_id <> '' AND requester_agent_id <> ''",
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
                 WHERE approval_id = ?1
                   AND requester_mission_id <> '' AND requester_agent_id <> ''",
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
