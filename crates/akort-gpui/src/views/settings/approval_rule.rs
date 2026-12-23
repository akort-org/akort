//! The model approval rule being edited: which rule its values came from, and the RPCs behind it.

use std::collections::HashMap;

use super::*;

const ROLE_INPUT_KEY: &str = "settings-model-role-key";
const MODEL_INPUT_KEY: &str = "settings-model-model-key";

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

#[derive(Debug, Clone, PartialEq, Eq)]
struct RuleKeys {
    role: String,
    model: String,
}

impl RuleKeys {
    fn of(policy: &v1::ModelApprovalPolicy) -> Self {
        Self {
            role: policy.role_key.clone(),
            model: policy.model_key.clone(),
        }
    }

    fn label(&self) -> String {
        format!("{} on {}", self.role, self.model)
    }
}

/// One window's rule form; its values are only ever those of the rule in `loaded`, plus edits.
#[derive(Debug, Clone)]
pub(super) struct RuleEditor {
    role: String,
    model: String,
    require_approval: bool,
    min_quota_pct: Option<u32>,
    loaded: Option<(RuleKeys, u64)>,
    load_seq: u64,
    loading: bool,
    saving: bool,
    pub(super) error: Option<String>,
    pub(super) notice: Option<String>,
}

impl Default for RuleEditor {
    fn default() -> Self {
        Self {
            role: String::new(),
            model: String::new(),
            require_approval: true,
            min_quota_pct: None,
            loaded: None,
            load_seq: 0,
            loading: false,
            saving: false,
            error: None,
            notice: None,
        }
    }
}

impl RuleEditor {
    fn keys(&self) -> RuleKeys {
        RuleKeys {
            role: self.role.trim().to_owned(),
            model: self.model.trim().to_owned(),
        }
    }

    pub(super) fn require_approval(&self) -> bool {
        self.require_approval
    }

    pub(super) fn min_quota_pct(&self) -> Option<u32> {
        self.min_quota_pct
    }

    /// Drops the loaded rule with its values and any load in flight.
    fn unload(&mut self) {
        self.loaded = None;
        self.loading = false;
        self.load_seq = self.load_seq.wrapping_add(1);
        self.require_approval = true;
        self.min_quota_pct = None;
    }

    fn type_keys(&mut self, edit: impl FnOnce(&mut Self)) {
        let before = self.keys();
        edit(self);
        if self.keys() != before {
            self.unload();
            self.error = None;
            if !self.saving {
                self.notice = None;
            }
        }
    }

    fn adopt(&mut self, policy: &v1::ModelApprovalPolicy) {
        self.unload();
        self.require_approval = policy.require_owner_approval;
        self.min_quota_pct = policy.min_remaining_quota_pct;
        self.loaded = Some((RuleKeys::of(policy), policy.policy_revision.max(1)));
    }

    /// Revision the typed rule was loaded or last seen at; `None` until the host has reported it.
    fn known_revision(&self, session: &DesktopSession) -> Option<u64> {
        let keys = self.keys();
        let loaded = self
            .loaded
            .as_ref()
            .filter(|(loaded, _)| *loaded == keys)
            .map(|(_, revision)| *revision);
        let seen = session
            .model_approval_policy(&keys.role, &keys.model)
            .map(|p| p.policy_revision.max(1));
        loaded.max(seen)
    }

    /// Why the values cannot be edited or saved right now.
    pub(super) fn blocked(&self, session: &DesktopSession) -> Option<&'static str> {
        let keys = self.keys();
        if self.saving {
            return Some("Waiting for the last change to be saved");
        }
        if self.loading {
            return Some("Loading the current rule");
        }
        if keys.role.is_empty() || keys.model.is_empty() {
            return Some("Enter a role and a model first");
        }
        match &self.loaded {
            Some((loaded, revision)) if *loaded == keys => (self.known_revision(session)
                > Some(*revision))
            .then_some("This rule changed after you loaded it. Load it again."),
            _ => Some("Load the current rule before changing it"),
        }
    }

    pub(super) fn strict_blocked(&self, session: &DesktopSession) -> Option<&'static str> {
        if self.saving || self.loading {
            return self.blocked(session);
        }
        self.known_revision(session)
            .is_none()
            .then_some("Load the current rule first")
    }

    pub(super) fn load_blocked(&self) -> Option<&'static str> {
        if self.saving {
            Some("Waiting for the last change to be saved")
        } else if self.loading {
            Some("Loading the current rule")
        } else {
            None
        }
    }
}

#[derive(Default)]
struct RuleEditors(HashMap<EntityId, RuleEditor>);

impl Global for RuleEditors {}

pub(super) fn rule_editor(session_id: EntityId, cx: &mut App) -> &mut RuleEditor {
    cx.default_global::<RuleEditors>()
        .0
        .entry(session_id)
        .or_default()
}

pub fn set_model_policy_editor_draft_for_test(
    session_id: EntityId,
    role_key: &str,
    model_key: &str,
    cx: &mut App,
) {
    let editor = rule_editor(session_id, cx);
    editor.type_keys(|e| {
        e.role = role_key.to_owned();
        e.model = model_key.to_owned();
    });
    editor.error = None;
    editor.notice = None;
}

pub fn model_policy_editor_feedback(
    session_id: EntityId,
    cx: &App,
) -> (Option<String>, Option<String>) {
    cx.try_global::<RuleEditors>()
        .and_then(|editors| editors.0.get(&session_id))
        .map(|editor| (editor.notice.clone(), editor.error.clone()))
        .unwrap_or_default()
}

/// Changes a value of the loaded rule; does nothing while the form is blocked.
pub(super) fn edit_rule_values(
    session: &DesktopSession,
    require_approval: Option<bool>,
    min_quota_pct: Option<Option<u32>>,
    cx: &mut Context<DesktopSession>,
) {
    let editor = rule_editor(cx.entity_id(), cx);
    if editor.blocked(session).is_some() {
        return;
    }
    if let Some(require) = require_approval {
        editor.require_approval = require;
    }
    if let Some(quota) = min_quota_pct {
        editor.min_quota_pct = quota;
    }
    cx.notify();
}

/// Opens a listed rule in the form together with its own revision.
pub(super) fn edit_listed_rule(policy: &v1::ModelApprovalPolicy, cx: &mut Context<DesktopSession>) {
    let editor = rule_editor(cx.entity_id(), cx);
    editor.role = policy.role_key.clone();
    editor.model = policy.model_key.clone();
    editor.adopt(policy);
    editor.error = None;
    if !editor.saving {
        editor.notice = None;
    }
    let (role_input, model_input) = (model_role_input(cx), model_key_input(cx));
    role_input.update(cx, |field, cx| field.sync_external(&policy.role_key, cx));
    model_input.update(cx, |field, cx| field.sync_external(&policy.model_key, cx));
    cx.notify();
}

/// Shows the rule of `role` and `model` in the form, asking the host for it when it is not known yet.
pub(in crate::views) fn open_rule(
    session: &DesktopSession,
    role: &str,
    model: &str,
    cx: &mut Context<DesktopSession>,
) {
    let (role, model) = (role.trim(), model.trim());
    if role.is_empty() || model.is_empty() {
        tracing::warn!(role, model, "a link to an approval rule names no rule");
        return;
    }
    if let Some(policy) = session.model_approval_policy(role, model) {
        edit_listed_rule(policy, cx);
        return;
    }
    rule_editor(cx.entity_id(), cx).type_keys(|editor| {
        editor.role = role.to_owned();
        editor.model = model.to_owned();
    });
    let (role_input, model_input) = (model_role_input(cx), model_key_input(cx));
    role_input.update(cx, |field, cx| field.sync_external(role, cx));
    model_input.update(cx, |field, cx| field.sync_external(model, cx));
    load_typed_rule(session, cx);
}

/// "Load current rule": the form shows the rule's values once the host returns them.
pub(super) fn load_typed_rule(session: &DesktopSession, cx: &mut Context<DesktopSession>) {
    let editor = rule_editor(cx.entity_id(), cx);
    if editor.load_blocked().is_some() {
        return;
    }
    let keys = editor.keys();
    editor.notice = None;
    editor.error = None;
    if keys.role.is_empty() || keys.model.is_empty() {
        editor.error = Some("Enter a role and a model first".to_owned());
        cx.notify();
        return;
    }
    fetch_rule(session, keys, cx);
}

fn fetch_rule(session: &DesktopSession, keys: RuleKeys, cx: &mut Context<DesktopSession>) {
    let session_id = cx.entity_id();
    let editor = rule_editor(session_id, cx);
    editor.unload();
    editor.loading = true;
    let seq = editor.load_seq;
    let rpc = session.store.model_approval_policy(&keys.role, &keys.model);
    let handle = session.rt.spawn(rpc);
    cx.spawn(async move |this, cx| {
        let outcome = handle.await;
        this.update(cx, |_, cx| {
            let editor = rule_editor(session_id, cx);
            if editor.load_seq != seq || editor.keys() != keys {
                return;
            }
            let fetched = match outcome {
                Ok(Ok(policy)) if RuleKeys::of(&policy) == keys => Ok(policy),
                Ok(Ok(_)) => Err("the host returned a different rule".to_owned()),
                Ok(Err(error)) => Err(error.to_string()),
                Err(join) => Err(join.to_string()),
            };
            match fetched {
                Ok(policy) => editor.adopt(&policy),
                Err(reason) => {
                    tracing::warn!(%reason, "model approval rule did not load");
                    editor.unload();
                    editor.error = Some(format!(
                        "Could not load the rule for {}. You can save once it loads.",
                        keys.label()
                    ));
                }
            }
            cx.notify();
        })
        .ok();
    })
    .detach();
    cx.notify();
}

/// Saves the loaded rule's edited values under the revision they were loaded with.
pub(super) fn save_rule(session: &DesktopSession, cx: &mut Context<DesktopSession>) {
    let editor = rule_editor(cx.entity_id(), cx);
    let blocked = editor.blocked(session);
    let built = match (blocked, editor.loaded.clone()) {
        (None, Some((keys, policy_revision))) => build_model_approval_policy(&ModelPolicyDraft {
            role_key: keys.role,
            model_key: keys.model,
            require_owner_approval: editor.require_approval,
            min_remaining_quota_pct: editor.min_quota_pct,
            policy_revision,
        }),
        (reason, _) => Err(reason
            .unwrap_or("Load the current rule before changing it")
            .to_owned()),
    };
    match built {
        Ok(policy) => {
            let name = RuleKeys::of(&policy).label();
            let pending = format!("Saving the rule for {name}…");
            let done = format!("Saved the rule for {name}");
            dispatch_rule(session, policy, pending, done, cx);
        }
        Err(error) => {
            editor.notice = None;
            editor.error = Some(error);
            cx.notify();
        }
    }
}

pub fn reset_model_policy_editor_to_strict(
    session: &mut DesktopSession,
    cx: &mut Context<DesktopSession>,
) -> Result<v1::ModelApprovalPolicy, String> {
    let editor = rule_editor(cx.entity_id(), cx);
    let keys = editor.keys();
    let built = if keys.role.is_empty() || keys.model.is_empty() {
        Err("Role key and model key are required".to_owned())
    } else {
        match (
            editor.strict_blocked(session),
            editor.known_revision(session),
        ) {
            (None, Some(revision)) => Ok(strict_default_model_policy(
                &keys.role,
                &keys.model,
                revision,
            )),
            (reason, _) => Err(reason.unwrap_or("Load the current rule first").to_owned()),
        }
    };
    match built {
        Ok(policy) => {
            let name = keys.label();
            let pending = format!("Setting {name} to always ask…");
            let done = format!("{name} always asks for approval now");
            dispatch_rule(session, policy.clone(), pending, done, cx);
            Ok(policy)
        }
        Err(error) => {
            editor.notice = None;
            editor.error = Some(error.clone());
            cx.notify();
            Err(error)
        }
    }
}

fn dispatch_rule(
    session: &DesktopSession,
    policy: v1::ModelApprovalPolicy,
    pending_notice: String,
    success_notice: String,
    cx: &mut Context<DesktopSession>,
) {
    let session_id = cx.entity_id();
    let keys = RuleKeys::of(&policy);
    let editor = rule_editor(session_id, cx);
    editor.saving = true;
    editor.error = None;
    editor.notice = Some(pending_notice);
    let rpc = session.store.set_model_approval_policy(policy);
    let handle = session.rt.spawn(rpc);
    cx.spawn(async move |this, cx| {
        let outcome = handle.await;
        this.update(cx, |session, cx| {
            let result = match outcome {
                Ok(Ok(receipt)) => match classify_receipt("model approval policy", &receipt) {
                    ReceiptOutcome::Accepted | ReceiptOutcome::Completed => Ok(()),
                    ReceiptOutcome::Rejected(message) | ReceiptOutcome::Failed(message) => {
                        Err(message)
                    }
                },
                Ok(Err(error)) => Err(format!("model approval policy: {error}")),
                Err(join) => Err(format!("model approval policy: {join}")),
            };
            let editor = rule_editor(session_id, cx);
            editor.saving = false;
            let saved = result.is_ok();
            match result {
                Ok(()) => {
                    editor.notice = Some(success_notice);
                    editor.error = None;
                }
                Err(message) => {
                    editor.notice = None;
                    editor.error = Some(format!("{} was not saved. {message}", keys.label()));
                }
            }
            let still_open = editor.keys() == keys;
            if saved {
                session.last_error = None;
            }
            if saved && still_open {
                fetch_rule(session, keys, cx);
            } else {
                session.refresh_model_approval_policy(&keys.role, &keys.model, cx);
            }
            cx.notify();
        })
        .ok();
    })
    .detach();
    cx.notify();
}

fn rule_key_input(
    key: &'static str,
    placeholder: &'static str,
    field: fn(&mut RuleEditor) -> &mut String,
    cx: &mut Context<DesktopSession>,
) -> Entity<TextInput> {
    let session_id = cx.entity_id();
    let mut cfg = TextInputConfig::single_line(placeholder);
    cfg.monospace = true;
    cfg.font_size = theme::size::MONO_LOG;
    cfg.line_height = theme::size::MONO_LOG_LINE;
    let input = input_for(&format!("{key}-{session_id}"), cfg, cx);
    if needs_subscription(&input, cx) {
        let initial = field(rule_editor(session_id, cx)).clone();
        input.update(cx, |input, cx| input.sync_external(&initial, cx));
        cx.subscribe(&input, move |_, _entity, event, cx| {
            if let TextInputEvent::Change(next) = event {
                rule_editor(session_id, cx).type_keys(|editor| *field(editor) = next.clone());
                cx.notify();
            }
        })
        .detach();
    }
    input
}

pub(super) fn model_role_input(cx: &mut Context<DesktopSession>) -> Entity<TextInput> {
    rule_key_input(
        ROLE_INPUT_KEY,
        "Role key (e.g. builder)",
        |editor| &mut editor.role,
        cx,
    )
}

pub(super) fn model_key_input(cx: &mut Context<DesktopSession>) -> Entity<TextInput> {
    rule_key_input(
        MODEL_INPUT_KEY,
        "Model key (e.g. gpt-6.3-astra)",
        |editor| &mut editor.model,
        cx,
    )
}
