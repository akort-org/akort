//! The model approval rule being edited and its RPCs.

use super::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelPolicyDraft {
    pub role_key: String,
    pub model_key: String,
    pub require_owner_approval: bool,
    pub min_remaining_quota_pct: Option<u32>,
    pub policy_revision: u64,
}

pub fn build_model_approval_policy(
    draft: &ModelPolicyDraft,
) -> Result<v1::ModelApprovalPolicy, String> {
    let role_key = draft.role_key.trim();
    let model_key = draft.model_key.trim();
    if role_key.is_empty() || model_key.is_empty() {
        return Err("Role key and model key are required".to_owned());
    }
    if let Some(pct) = draft.min_remaining_quota_pct
        && pct > 100
    {
        return Err("Minimum remaining quota must be between 0% and 100%".to_owned());
    }
    Ok(v1::ModelApprovalPolicy {
        role_key: role_key.to_owned(),
        model_key: model_key.to_owned(),
        require_owner_approval: draft.require_owner_approval,
        min_remaining_quota_pct: draft.min_remaining_quota_pct,
        policy_revision: draft.policy_revision,
    })
}

pub fn strict_default_model_policy(
    role_key: &str,
    model_key: &str,
    policy_revision: u64,
) -> v1::ModelApprovalPolicy {
    v1::ModelApprovalPolicy {
        role_key: role_key.trim().to_owned(),
        model_key: model_key.trim().to_owned(),
        require_owner_approval: true,
        min_remaining_quota_pct: None,
        policy_revision,
    }
}

pub fn set_model_policy_editor_draft_for_test(
    role_key: &str,
    model_key: &str,
    require_owner_approval: bool,
    min_remaining_quota_pct: Option<u32>,
    cx: &mut App,
) {
    let ui = cx.default_global::<SettingsUiState>();
    ui.model_role_draft = role_key.to_owned();
    ui.model_model_draft = model_key.to_owned();
    ui.model_require_approval = require_owner_approval;
    ui.model_min_quota_pct = min_remaining_quota_pct;
    ui.model_policy_error = None;
    ui.model_policy_notice = None;
}

pub fn model_policy_editor_feedback(cx: &App) -> (Option<String>, Option<String>) {
    cx.try_global::<SettingsUiState>()
        .map(|ui| {
            (
                ui.model_policy_notice.clone(),
                ui.model_policy_error.clone(),
            )
        })
        .unwrap_or((None, None))
}

pub(super) fn dispatch_model_policy_update(
    session: &mut DesktopSession,
    policy: v1::ModelApprovalPolicy,
    pending_notice: String,
    success_notice: String,
    cx: &mut Context<DesktopSession>,
) {
    let (role_key, model_key) = (policy.role_key.clone(), policy.model_key.clone());
    let seq = {
        let ui = cx.default_global::<SettingsUiState>();
        ui.model_policy_req_seq = ui.model_policy_req_seq.wrapping_add(1);
        let seq = ui.model_policy_req_seq;
        ui.model_policy_error = None;
        ui.model_policy_notice = Some(pending_notice);
        seq
    };
    let rpc = session.store.set_model_approval_policy(policy);
    let handle = session.rt.spawn(rpc);
    cx.spawn(async move |this, cx| {
        let outcome = handle.await;
        this.update(cx, |session, cx| {
            if cx.default_global::<SettingsUiState>().model_policy_req_seq != seq {
                return;
            }
            match outcome {
                Ok(Ok(receipt)) => match classify_receipt("model approval policy", &receipt) {
                    ReceiptOutcome::Accepted | ReceiptOutcome::Completed => {
                        {
                            let ui = cx.default_global::<SettingsUiState>();
                            ui.model_policy_error = None;
                            ui.model_policy_notice = Some(success_notice);
                        }
                        session.last_error = None;
                        session.refresh_model_approval_policy(&role_key, &model_key, cx);
                    }
                    ReceiptOutcome::Rejected(message) | ReceiptOutcome::Failed(message) => {
                        let ui = cx.default_global::<SettingsUiState>();
                        ui.model_policy_notice = None;
                        ui.model_policy_error = Some(message);
                    }
                },
                Ok(Err(error)) => {
                    let ui = cx.default_global::<SettingsUiState>();
                    ui.model_policy_notice = None;
                    ui.model_policy_error = Some(format!("model approval policy: {error}"));
                }
                Err(join) => {
                    let ui = cx.default_global::<SettingsUiState>();
                    ui.model_policy_notice = None;
                    ui.model_policy_error = Some(format!("model approval policy: {join}"));
                }
            }
            cx.notify();
        })
        .ok();
    })
    .detach();
    cx.notify();
}

pub fn reset_model_policy_editor_to_strict(
    session: &mut DesktopSession,
    cx: &mut Context<DesktopSession>,
) -> Result<v1::ModelApprovalPolicy, String> {
    let (role, model) = {
        let ui = cx.default_global::<SettingsUiState>();
        ui.model_require_approval = true;
        ui.model_min_quota_pct = None;
        (
            ui.model_role_draft.trim().to_owned(),
            ui.model_model_draft.trim().to_owned(),
        )
    };
    let loaded = session
        .model_approval_policy(&role, &model)
        .map(|p| p.policy_revision)
        .unwrap_or(0);
    let draft = ModelPolicyDraft {
        role_key: role,
        model_key: model,
        require_owner_approval: true,
        min_remaining_quota_pct: None,
        policy_revision: loaded.max(1),
    };
    match build_model_approval_policy(&draft) {
        Ok(policy) => {
            let pending = format!(
                "Resetting {} · {} to strict policy — awaiting daemon confirmation",
                policy.role_key, policy.model_key
            );
            let done = format!(
                "Reset {} · {} to strict policy",
                policy.role_key, policy.model_key
            );
            dispatch_model_policy_update(session, policy.clone(), pending, done, cx);
            Ok(policy)
        }
        Err(error) => {
            let ui = cx.default_global::<SettingsUiState>();
            ui.model_policy_notice = None;
            ui.model_policy_error = Some(error.clone());
            cx.notify();
            Err(error)
        }
    }
}

pub(super) fn model_role_input(cx: &mut Context<DesktopSession>) -> Entity<TextInput> {
    let mut cfg = TextInputConfig::single_line("Role key (e.g. builder)");
    cfg.monospace = true;
    cfg.font_size = theme::size::MONO_LOG;
    cfg.line_height = theme::size::MONO_LOG_LINE;
    let input = input_for(SETTINGS_MODEL_ROLE_KEY, cfg, cx);
    let id = input.entity_id();
    let is_new = subscribed_inputs().lock().insert(id);
    if is_new {
        let initial = cx
            .try_global::<SettingsUiState>()
            .map(|ui| ui.model_role_draft.clone())
            .unwrap_or_default();
        input.update(cx, |field, cx| field.sync_external(&initial, cx));
        cx.subscribe(&input, |_, _entity, event, cx| {
            if let TextInputEvent::Change(next) = event {
                cx.default_global::<SettingsUiState>().model_role_draft = next.clone();
                cx.notify();
            }
        })
        .detach();
    }
    input
}

pub(super) fn model_key_input(cx: &mut Context<DesktopSession>) -> Entity<TextInput> {
    let mut cfg = TextInputConfig::single_line("Model key (e.g. gpt-6.3-astra)");
    cfg.monospace = true;
    cfg.font_size = theme::size::MONO_LOG;
    cfg.line_height = theme::size::MONO_LOG_LINE;
    let input = input_for(SETTINGS_MODEL_MODEL_KEY, cfg, cx);
    let id = input.entity_id();
    let is_new = subscribed_inputs().lock().insert(id);
    if is_new {
        let initial = cx
            .try_global::<SettingsUiState>()
            .map(|ui| ui.model_model_draft.clone())
            .unwrap_or_default();
        input.update(cx, |field, cx| field.sync_external(&initial, cx));
        cx.subscribe(&input, |_, _entity, event, cx| {
            if let TextInputEvent::Change(next) = event {
                cx.default_global::<SettingsUiState>().model_model_draft = next.clone();
                cx.notify();
            }
        })
        .detach();
    }
    input
}
