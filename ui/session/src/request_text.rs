//! What an owner request asks, allows and was answered, in plain words, and the browser tabs it can name.

use crate::v1;
use crate::v1::owner_request::Body;
use crate::v1::request_answer::Answer;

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

#[doc(hidden)]
pub fn display_effort(value: &str) -> Option<&str> {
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

#[doc(hidden)]
pub fn binding_id(binding: &v1::BrowserTabBinding) -> &str {
    binding.r#ref.as_ref().map_or("", |r| r.id.as_str())
}

pub fn active_browser_tab_bindings(
    snapshot: &akort_client::StoreSnapshot,
) -> Vec<&v1::BrowserTabBinding> {
    let mut rows: Vec<&v1::BrowserTabBinding> = snapshot.tab_bindings.values().collect();
    rows.sort_by(|a, b| binding_id(a).cmp(binding_id(b)));
    rows
}

/// The request in the words its card asks it, if it has any.
#[doc(hidden)]
pub fn request_question(req: &v1::OwnerRequest) -> Option<String> {
    let text = match req.body.as_ref()? {
        Body::Decision(b) => b.question.clone(),
        Body::Escalation(b) => b.question.clone(),
        Body::Grant(b) => b.reason.clone(),
        Body::Approval(b) => b.summary.clone(),
        Body::FailedCi(b) if b.check_name.trim().is_empty() => String::new(),
        Body::FailedCi(b) => format!("{} failed", b.check_name.trim()),
        Body::ModelApproval(b) => format!("{}?", format_model_approval_labels(b).allow_label),
        Body::BrowserOrigin(b) if !b.summary.trim().is_empty() => b.summary.clone(),
        Body::BrowserOrigin(b) if !b.target_origin.trim().is_empty() => {
            format!("Allow the browser to open {}?", b.target_origin.trim())
        }
        Body::BrowserOrigin(_) => String::new(),
        Body::ActionPrompt(prompt) => prompt.title.clone(),
    };
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// A recorded answer in plain words, such as "Allowed" or "Answered: Every 5s".
pub(crate) fn outcome_label(req: &v1::OwnerRequest, answer: Option<&Answer>) -> String {
    let label = match answer {
        Some(Answer::Approval(raw)) => match v1::ApprovalDecision::try_from(*raw) {
            Ok(v1::ApprovalDecision::AllowScope)
                if matches!(req.body, Some(Body::BrowserOrigin(_))) =>
            {
                "Allowed for this tab"
            }
            Ok(v1::ApprovalDecision::AllowOnce | v1::ApprovalDecision::AllowScope) => "Allowed",
            Ok(v1::ApprovalDecision::Deny) => "Denied",
            Err(_) => "Answered",
        },
        Some(Answer::OptionKey(key)) => match (&req.body, key.as_str()) {
            (Some(Body::FailedCi(_)), "assign-lead") => "Assigned to lead",
            (Some(Body::FailedCi(_)), "defer") => "Deferred",
            (Some(Body::Escalation(_)), "ack") => "Acknowledged",
            (Some(Body::Decision(decision)), _) => {
                let option = decision.options.iter().find(|o| o.option_key == *key);
                return format!("Answered: {}", option.map_or(key.as_str(), |o| &o.label));
            }
            (Some(Body::ActionPrompt(prompt)), _) => {
                let action = prompt.actions.iter().find(|a| a.action_id == *key);
                return action.map_or_else(|| format!("Answered: {key}"), |a| a.label.clone());
            }
            _ => return format!("Answered: {key}"),
        },
        Some(Answer::CustomRef(text)) if text.kind == "custom_answer" => {
            return format!("Answered: {}", text.id);
        }
        Some(Answer::CustomRef(_)) | None => "Answered",
    };
    label.to_owned()
}
