use akort_proto::v1;
use akort_proto::v1::IssueCode;

use super::blockers;
use super::browser_grants::{
    BROWSER_NO_TAB_ATTACHED_CATEGORY, BROWSER_POPUP_TAB_ACTION_PREFIX, grant_popup_tab_for_answer,
};
use super::{owner_words, person_work};
use crate::error::{Rejection, conflict_with, invalid, issue, not_found};
use crate::ledger::{enum_field, expect_revision, meta, mission_of_agent, revision};
use crate::storage::{Accepted, Decision, Tx};

const MODEL_CARD_ANSWER_REASON: &str =
    "This request asks for a model approval. Approve or deny the model instead of answering it.";

/// `CustomRef.kind` of an answer in the answerer's own words, carried in `id`.
const CUSTOM_ANSWER_KIND: &str = "custom_answer";
const MAX_CUSTOM_ANSWER_BYTES: usize = 32 * 1024;
const UNREADABLE_ANSWER_REASON: &str = "The answer points to something the agent cannot read. Send the text itself as a custom_answer.";

/// Checks a free-text answer and masks its bearers; any other reference is refused, because nobody resolves it.
fn checked_answer(mut answer: v1::RequestAnswer) -> Result<v1::RequestAnswer, Rejection> {
    if let Some(v1::request_answer::Answer::CustomRef(custom)) = &mut answer.answer {
        if custom.kind != CUSTOM_ANSWER_KIND {
            tracing::warn!(
                code = "answer_reference_unreadable",
                "an answer without readable text was refused; the request stays open"
            );
            return Err(invalid().with_reason(UNREADABLE_ANSWER_REASON));
        }
        if custom.id.trim().is_empty() {
            return Err(invalid().with_reason("The answer is empty."));
        }
        if custom.id.len() > MAX_CUSTOM_ANSWER_BYTES {
            return Err(invalid().with_reason("The answer is longer than 32 KiB."));
        }
        custom.id = akort_daemon_kernel::redact::redact_bearers(&custom.id).into_owned();
    }
    Ok(answer)
}

#[doc(hidden)]
pub fn answer_request(tx: &mut Tx, request: &v1::AnswerRequestRequest) -> Decision {
    let owner_request = tx
        .get::<v1::OwnerRequest>(&request.request_id)
        .cloned()
        .ok_or_else(not_found)?;
    if owner_request.resolution.is_some() {
        let winner = owner_request.r#ref.clone().unwrap_or_default();
        return Err(conflict_with(IssueCode::RevisionConflict, winner));
    }
    // Only approve and deny record the decision dispatch checks; a plain answer would close the card undecided.
    if matches!(
        owner_request.body,
        Some(v1::owner_request::Body::ModelApproval(_))
    ) {
        return Err(issue(IssueCode::GateBlocked).with_reason(MODEL_CARD_ANSWER_REASON));
    }
    // MCP retries send 0 for a stable digest: it skips only the CAS, never the resolved check above.
    if meta(&request.meta)?.expected_revision != 0 {
        expect_revision(&request.meta, revision(&owner_request.r#ref))?;
    }
    let answer = checked_answer(request.answer.clone().ok_or_else(invalid)?)?;
    let mut action_prompt_label = None;
    let mut popup_tab_answer_key = None;
    match (&owner_request.body, &answer.answer) {
        (Some(v1::owner_request::Body::ActionPrompt(prompt)), _) => {
            akort_proto::validate_action_prompt_answer(prompt, &answer).map_err(|_| invalid())?;
            if let Some(v1::request_answer::Answer::OptionKey(key)) = &answer.answer {
                action_prompt_label = prompt
                    .actions
                    .iter()
                    .find(|action| &action.action_id == key)
                    .map(|action| action.label.clone())
                    .or_else(|| Some(key.clone()));
                if prompt.category == BROWSER_NO_TAB_ATTACHED_CATEGORY
                    && key.starts_with(BROWSER_POPUP_TAB_ACTION_PREFIX)
                {
                    popup_tab_answer_key = Some(key.clone());
                }
            }
        }
        (
            Some(v1::owner_request::Body::Decision(decision)),
            Some(v1::request_answer::Answer::OptionKey(key)),
        ) => {
            if !decision
                .options
                .iter()
                .any(|option| &option.option_key == key)
            {
                return Err(invalid());
            }
        }
        (_, Some(v1::request_answer::Answer::Approval(raw))) => {
            let _: v1::ApprovalDecision = enum_field("answer.approval", Some(*raw))?;
        }
        (_, Some(_)) => {}
        (_, None) => return Err(invalid()),
    }
    let source = owner_request.source_id.clone();
    let source_mission_id = owner_request.source_mission_id.clone();
    let mission_id = mission_of_agent(tx.state(), &source)
        .filter(|m| !m.is_empty())
        .or_else(|| source_mission_id.filter(|m| !m.is_empty()));
    if let Some(option_key) = popup_tab_answer_key {
        let Some(mission_id) = mission_id.as_deref() else {
            tracing::warn!(source_id = %source, "cannot grant popup tabs: agent mission unknown");
            return Err(not_found());
        };
        grant_popup_tab_for_answer(tx.sql, mission_id, &source, &option_key)?;
    }
    let summary = match (action_prompt_label, &answer.answer) {
        (Some(label), _) => label,
        (None, Some(v1::request_answer::Answer::OptionKey(key))) => format!("option {key}"),
        (None, Some(v1::request_answer::Answer::CustomRef(r))) => r.id.clone(),
        (None, Some(v1::request_answer::Answer::Approval(raw))) => {
            format!("approval decision {raw}")
        }
        (None, None) => "no answer".to_owned(),
    };
    let typed = match &answer.answer {
        Some(v1::request_answer::Answer::CustomRef(r)) => Some(r.id.clone()),
        _ => None,
    };
    let request_id = &request.request_id;
    let notice = blockers::Notice {
        key: format!("request_answer:{request_id}"),
        text: format!("Your request {request_id} was answered: {summary}"),
    };
    let result = blockers::close_request(tx, owner_request, answer, notice)?;
    if let Some(mission_id) = mission_id.as_deref() {
        if let Some(text) = &typed {
            owner_words::record(tx, mission_id, None, text)?;
        }
        person_work::stamp(tx, mission_id)?;
    }
    Ok(Accepted::completed(revision(&result), result))
}
