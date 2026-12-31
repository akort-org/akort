//! Saving a role's rules: the draft stays unsaved until the host accepts exactly what was sent.

use super::*;
use crate::settings::parts::{SaveState, save_bar};
use akort_ui_kit::components::Tone;

pub(super) const ROLE_RULES_CHANGED: &str =
    "These rules changed while you were editing. Discard your changes to see them.";
const BAR: &str = "models-save";

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(super) enum RoleSave {
    #[default]
    Idle,
    Sending {
        edits: u64,
    },
    /// Accepted as `saved`, but the snapshot still shows the rules from before.
    Accepted {
        edits: u64,
        saved: Option<(String, u64)>,
        unread: bool,
    },
    Failed(String),
}

impl PolicyDraft {
    pub(super) fn mark_edited(&mut self) {
        self.dirty = true;
        self.edits = self.edits.wrapping_add(1);
    }

    pub(super) fn mark_chain_edited(&mut self) {
        self.chain_dirty = true;
        self.mark_edited();
    }

    /// Whether someone else's rules replaced the ones this draft started from.
    pub(super) fn outdated(&self, current: &Option<(String, u64)>) -> bool {
        !matches!(self.save, RoleSave::Sending { .. }) && self.base != *current
    }

    /// Why the draft cannot be sent while an earlier save is still settling.
    pub(super) fn save_wait(&self) -> Option<&'static str> {
        match self.save {
            RoleSave::Sending { .. } => Some("Waiting for the host to save these rules"),
            RoleSave::Accepted { .. } => Some("Saved. Loading the new rules"),
            RoleSave::Idle | RoleSave::Failed(_) => None,
        }
    }

    pub(super) fn needs_hydrate(&self, current: &Option<(String, u64)>) -> bool {
        !self.dirty && self.save_wait().is_none() && (current.is_none() || self.base != *current)
    }

    /// Once the snapshot shows the accepted rules, newer edits continue on top of them.
    pub(super) fn settle(&mut self, current: &Option<(String, u64)>) {
        let RoleSave::Accepted { edits, saved, .. } = &self.save else {
            return;
        };
        if self.base == *current {
            return;
        }
        if self.edits != *edits && saved.is_some() && saved == current {
            if self.base.is_none() || self.entries_loaded_revision.is_some() {
                self.entries_loaded_revision = current.as_ref().map(|(_, revision)| *revision);
            }
            self.base.clone_from(current);
        }
        self.save = RoleSave::Idle;
    }

    fn finish(&mut self, result: Result<Option<(String, u64)>, String>, unread: bool) {
        let RoleSave::Sending { edits } = self.save else {
            return;
        };
        self.save = match result {
            Ok(saved) => {
                if self.edits == edits {
                    self.dirty = false;
                    self.chain_dirty = false;
                }
                RoleSave::Accepted {
                    edits,
                    saved,
                    unread,
                }
            }
            Err(message) => RoleSave::Failed(message),
        };
    }
}

/// Why Save cannot run now although there are changes.
fn blocked(
    session: &DesktopSession,
    role_key: &str,
    draft: &PolicyDraft,
    cx: &App,
) -> Option<String> {
    if draft.dirty && draft.outdated(&role_policy_base(&session.snapshot, role_key)) {
        return Some(ROLE_RULES_CHANGED.to_owned());
    }
    if let Some(model) = approvals::rules_state(session, role_key, cx).outdated {
        let model = models_text::rule_model_label(&session.snapshot, &model);
        return Some(format!(
            "The approval rule for {model} changed while you were editing. Discard your changes to see it."
        ));
    }
    if let Some(waiting) = draft.save_wait() {
        return Some(waiting.to_owned());
    }
    if let Some(reason) = role_effort::unsupported_effort(&session.snapshot, draft) {
        return Some(reason);
    }
    (draft.dirty && draft.chain.is_empty()).then(|| "Add a model before saving".to_owned())
}

/// Sends the unsaved approval rules and, once the host has all of them, the unsaved order.
pub(super) fn save_role(
    session: &DesktopSession,
    role_key: &str,
    cx: &mut Context<DesktopSession>,
) {
    let session_id = cx.entity_id();
    let draft = role_draft::hydrated_draft(session, role_key, cx);
    if blocked(session, role_key, &draft, cx).is_some() {
        cx.notify();
        return;
    }
    let policy = draft.dirty.then(|| {
        let ui = models_ui(session_id, cx);
        if let Some(draft) = ui.drafts.get_mut(role_key) {
            draft.save = RoleSave::Sending { edits: draft.edits };
        }
        build_fallback_policy_save(&session.snapshot, role_key, &draft)
    });
    let rules = approvals::begin_save(session_id, role_key, cx);
    let valid = approvals::rules_state(session, role_key, cx)
        .errors
        .is_empty();
    let (store, rt) = (session.store.clone(), session.rt.clone());
    let role_key = role_key.to_owned();
    cx.spawn(async move |this, cx| {
        let mut rules_saved = valid;
        if !rules.is_empty() {
            let sent = rt.spawn(approvals::send_rules(store.clone(), rules)).await;
            rules_saved &= approvals::all_saved(&sent);
            this.update(cx, |s, cx| {
                approvals::finish_save(s, &role_key, sent, cx);
                cx.notify();
            })
            .ok();
        }
        // The order may put a model into use, so it never goes out before the rules that guard it.
        if policy.is_some() && !rules_saved {
            this.update(cx, |s, cx| hold_order(s, &role_key, cx)).ok();
        } else if let Some((policy, entries)) = policy {
            let outcome = rt
                .spawn(async move {
                    let outcome = store.set_fallback_policy(policy, entries).await;
                    (outcome, read_back(&store).await)
                })
                .await;
            this.update(cx, |_, cx| {
                let unread = !matches!(outcome, Ok((_, true)));
                let result = policy_result(outcome.map(|(saved, _)| saved));
                if let Some(draft) = models_ui(session_id, cx).drafts.get_mut(&role_key) {
                    draft.finish(result, unread);
                }
                cx.notify();
            })
            .ok();
        }
    })
    .detach();
    cx.notify();
}

/// Keeps the unsaved order after a rule failed, and says which.
pub(super) fn hold_order(
    session: &DesktopSession,
    role_key: &str,
    cx: &mut Context<DesktopSession>,
) {
    let models: Vec<String> = approvals::rules_state(session, role_key, cx)
        .errors
        .iter()
        .map(|(model, _)| models_text::rule_model_label(&session.snapshot, model))
        .collect();
    let rules = match models.as_slice() {
        [] => "an approval rule was".to_owned(),
        [model] => format!("the approval rule for {model} was"),
        models => format!("the approval rules for {} were", models.join(", ")),
    };
    tracing::warn!(role_key, "the model order was not sent: {rules} not saved");
    let message = format!(
        "The model order and switching rules were not saved, because {rules} not saved. Your changes are kept."
    );
    if let Some(draft) = models_ui(session.entity_id, cx).drafts.get_mut(role_key) {
        draft.finish(Err(message), true);
    }
    cx.notify();
}

fn policy_result(
    outcome: Result<Result<v1::Receipt, akort_client::ClientError>, tokio::task::JoinError>,
) -> Result<Option<(String, u64)>, String> {
    match outcome {
        Ok(Ok(receipt)) => match classify_receipt("role rules", &receipt) {
            ReceiptOutcome::Accepted | ReceiptOutcome::Completed => {
                Ok(receipt.result.map(|r| (r.id, r.revision)))
            }
            ReceiptOutcome::Rejected(message) | ReceiptOutcome::Failed(message) => Err(format!(
                "The model order and switching rules were not saved: {message}. Your changes are kept."
            )),
        },
        Ok(Err(error)) => {
            tracing::warn!(%error, "role rules were not confirmed");
            Err("The model order and switching rules were not saved: the host did not confirm them. Your changes are kept.".to_owned())
        }
        Err(join) => {
            tracing::warn!(error = %join, "saving role rules stopped");
            Err("The model order and switching rules were not saved: saving stopped before the host answered. Your changes are kept.".to_owned())
        }
    }
}

/// Drops everything unsaved about the role and shows what the host has.
pub(super) fn discard_role(role_key: &str, cx: &mut Context<DesktopSession>) {
    let session_id = cx.entity_id();
    models_ui(session_id, cx).drafts.remove(role_key);
    approvals::discard_rules(session_id, role_key, cx);
    cx.notify();
}

/// The host only announces that rules changed, so the client has to ask for them.
async fn read_back(store: &akort_client::AkortStore) -> bool {
    match store.refresh_policies().await {
        Ok(listed) if listed.complete => true,
        Ok(_) => {
            tracing::warn!("role rules were only partly read after a save");
            false
        }
        Err(error) => {
            tracing::warn!(%error, "role rules were not read after a save");
            false
        }
    }
}

/// Asks for saved rules again after they could not be read back.
fn retry_read_back(session: &DesktopSession, role_key: &str, cx: &mut Context<DesktopSession>) {
    let role_key = role_key.to_owned();
    let set_unread = move |value: bool, cx: &mut Context<DesktopSession>| {
        let ui = models_ui(cx.entity_id(), cx);
        if let Some(draft) = ui.drafts.get_mut(&role_key)
            && let RoleSave::Accepted { unread, .. } = &mut draft.save
        {
            *unread = value;
        }
    };
    set_unread(false, cx);
    let store = session.store.clone();
    let handle = session.rt.spawn(async move { read_back(&store).await });
    cx.spawn(async move |this, cx| {
        let read = handle.await.unwrap_or(false);
        this.update(cx, |_, cx| {
            set_unread(!read, cx);
            cx.notify();
        })
        .ok();
    })
    .detach();
    cx.notify();
}

/// What was not saved, each part on its own line.
fn render_outcome(
    session: &DesktopSession,
    draft: &PolicyDraft,
    role_key: &str,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Vec<Div> {
    let mut notices = Vec::new();
    match &draft.save {
        RoleSave::Failed(message) => notices.push(
            notice(Tone::Danger, message.clone(), bump)
                .debug_selector(|| "role-save-error".to_owned()),
        ),
        RoleSave::Accepted { unread: true, .. } => {
            let key = role_key.to_owned();
            let retry = components::secondary_button("role-save-reread", "Try again")
                .debug_selector(|| "role-save-reread".to_owned())
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                    retry_read_back(s, &key, cx);
                }));
            notices.push(
                notice(
                    Tone::Warn,
                    "These rules were saved, but could not be loaded back.",
                    bump,
                )
                .child(retry),
            );
        }
        _ => {}
    }
    for (model, reason) in approvals::rules_state(session, role_key, cx).errors {
        let model = models_text::rule_model_label(&session.snapshot, &model);
        let text =
            format!("The approval rule for {model} was not saved: {reason}. Your change is kept.");
        notices.push(
            notice(Tone::Danger, text, bump).debug_selector(|| "approval-save-error".to_owned()),
        );
    }
    notices
}

/// What went wrong and, while something is unsaved, Discard and Save.
pub(super) fn render_footer(
    session: &DesktopSession,
    role_key: &str,
    draft: &PolicyDraft,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<Div> {
    let notices = render_outcome(session, draft, role_key, bump, cx);
    let saving = matches!(draft.save, RoleSave::Sending { .. })
        || approvals::rules_state(session, role_key, cx).sending;
    let dirty = role_draft::is_unsaved(session.entity_id, role_key, cx);
    let reason = blocked(session, role_key, draft, cx).filter(|_| dirty && !saving);
    let (discarded, saved) = (role_key.to_owned(), role_key.to_owned());
    let bar = match reason {
        Some(reason) => Some(blocked_bar(reason, discarded, bump, cx)),
        None => save_bar(
            BAR,
            SaveState {
                dirty,
                saving,
                ..Default::default()
            },
            move |_, cx| discard_role(&discarded, cx),
            move |s, cx| save_role(s, &saved, cx),
            bump,
            cx,
        ),
    };
    (bar.is_some() || !notices.is_empty())
        .then(|| col().gap(px(12.0)).children(notices).children(bar))
}

/// As the save bar, with Save off and the reason in its place.
fn blocked_bar(
    reason: String,
    role_key: String,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let discard = components::ghost_button("models-save-discard", "Discard")
        .debug_selector(|| format!("{BAR}-discard"))
        .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| discard_role(&role_key, cx)));
    let save = components::disabled_cta("models-save-save", "Save changes", reason.clone())
        .debug_selector(|| format!("{BAR}-save"));
    row()
        .debug_selector(|| "models-save-blocked".to_owned())
        .flex_wrap()
        .justify_between()
        .gap(px(12.0))
        .child(
            components::metadata(theme::size::NODE_TITLE + bump, reason)
                .flex_1()
                .min_w(px(240.0)),
        )
        .child(row().flex_none().gap(px(8.0)).child(discard).child(save))
}

pub(super) fn build_fallback_policy_save(
    snapshot: &StoreSnapshot,
    role_key: &str,
    draft: &PolicyDraft,
) -> (v1::FallbackPolicy, Vec<v1::FallbackEntry>) {
    let existing = find_policy_for_role(snapshot, role_key);
    let existing_rev = existing
        .and_then(|p| p.r#ref.as_ref())
        .map_or(0, |r| r.revision);
    let policy_id = existing
        .and_then(|p| p.r#ref.as_ref())
        .map_or_else(|| format!("policy-role-{role_key}"), |r| r.id.clone());
    let env_id = existing
        .and_then(|p| p.r#ref.as_ref())
        .map(|r| r.environment_id.clone())
        .filter(|e| !e.is_empty())
        .or_else(|| (!snapshot.environment_id.is_empty()).then(|| snapshot.environment_id.clone()))
        .unwrap_or_else(|| ENV_LOCAL.to_owned());

    let replace_chain = draft.chain_dirty && chain_edits_ready(snapshot, role_key, draft);
    let stored_primary = existing.and_then(|p| p.primary.clone());
    let first = draft.chain.first().map(chain_draft_to_route);
    let primary_route = if replace_chain {
        first.or(stored_primary)
    } else {
        stored_primary.or(first)
    };

    let outage_secs = draft
        .outage_after_secs
        .map(|s| s.max(MIN_OUTAGE_FAILOVER_SECS));

    let policy = v1::FallbackPolicy {
        r#ref: Some(v1::Ref {
            kind: "policy".to_owned(),
            id: policy_id,
            revision: existing_rev,
            environment_id: env_id,
        }),
        scope: Some(v1::fallback_policy::Scope::RoleKey(role_key.to_owned())),
        primary: primary_route,
        chain: None,
        trigger: Some(v1::FallbackTrigger {
            on_macro_quota: draft.on_macro_quota,
            on_provider_outage_after_secs: outage_secs,
            on_model_error: draft.on_model_error,
            on_offline_use_local: draft.on_offline_use_local,
        }),
        failback: Some(draft.failback_policy as i32),
    };

    if !replace_chain {
        return (policy, Vec::new());
    }

    let mut seen_routes = HashSet::new();
    let mut entries = Vec::new();
    for item in &draft.chain {
        let key = format!(
            "{}|{}|{}|{}|{}",
            item.environment_id,
            item.harness_key,
            item.model_key,
            item.pool_key,
            item.effort_key.as_deref().unwrap_or("")
        );
        if !seen_routes.insert(key) {
            continue;
        }
        let ordinal = (entries.len() + 1) as u64;
        let trigger_override = item.trigger_override.map(|mut trig| {
            trig.on_provider_outage_after_secs = trig
                .on_provider_outage_after_secs
                .map(|s| s.max(MIN_OUTAGE_FAILOVER_SECS));
            trig
        });
        entries.push(v1::FallbackEntry {
            r#ref: None,
            ordinal,
            route: Some(chain_draft_to_route(item)),
            trigger_override,
        });
    }

    (policy, entries)
}

#[cfg(test)]
mod tests;
