//! Saving a role's rules: the draft stays unsaved until the host accepts exactly what was sent.

use super::*;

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

/// Sends the role's draft; it is only marked saved when the host accepts it unchanged.
pub(super) fn save_role(
    session: &DesktopSession,
    role: &str,
    role_key: &str,
    cx: &mut Context<DesktopSession>,
) {
    let draft_key = (cx.entity_id(), role_key.to_owned());
    let current = role_policy_base(&session.snapshot, role_key);
    let sent = {
        let mut st = ui_state().lock();
        let Some(draft) = st.role_drafts.get_mut(&draft_key) else {
            return;
        };
        if draft.save_wait().is_some() || draft.outdated(&current) {
            cx.notify();
            return;
        }
        draft.save = RoleSave::Sending { edits: draft.edits };
        draft.clone()
    };
    let (policy, entries) = build_fallback_policy_save(&session.snapshot, role, &sent);
    let store = session.store.clone();
    let handle = session.rt.spawn(async move {
        let outcome = store.set_fallback_policy(policy, entries).await;
        (outcome, read_back(&store).await)
    });
    cx.spawn(async move |this, cx| {
        let outcome = handle.await;
        this.update(cx, |_, cx| {
            let unread = !matches!(outcome, Ok((_, true)));
            let result = match outcome.map(|(saved, _)| saved) {
                Ok(Ok(receipt)) => match classify_receipt("role rules", &receipt) {
                    ReceiptOutcome::Accepted | ReceiptOutcome::Completed => {
                        Ok(receipt.result.map(|r| (r.id, r.revision)))
                    }
                    ReceiptOutcome::Rejected(message) | ReceiptOutcome::Failed(message) => {
                        Err(format!("These rules were not saved: {message}."))
                    }
                },
                Ok(Err(error)) => {
                    tracing::warn!(%error, "role rules were not confirmed");
                    Err("The host did not confirm these rules. Your changes are kept.".to_owned())
                }
                Err(join) => {
                    tracing::warn!(error = %join, "saving role rules stopped");
                    Err(
                        "Saving stopped before the host answered. Your changes are kept."
                            .to_owned(),
                    )
                }
            };
            if let Some(draft) = ui_state().lock().role_drafts.get_mut(&draft_key) {
                draft.finish(result, unread);
            }
            cx.notify();
        })
        .ok();
    })
    .detach();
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
    let draft_key = (cx.entity_id(), role_key.to_owned());
    let set_unread = move |value: bool| {
        if let Some(draft) = ui_state().lock().role_drafts.get_mut(&draft_key)
            && let RoleSave::Accepted { unread, .. } = &mut draft.save
        {
            *unread = value;
        }
    };
    set_unread(false);
    let store = session.store.clone();
    let handle = session.rt.spawn(async move { read_back(&store).await });
    cx.spawn(async move |this, cx| {
        let read = handle.await.unwrap_or(false);
        this.update(cx, |_, cx| {
            set_unread(!read);
            cx.notify();
        })
        .ok();
    })
    .detach();
    cx.notify();
}

/// What went wrong with the last save, if anything.
pub(super) fn render_outcome(
    draft: &PolicyDraft,
    role_key: &str,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<Div> {
    use crate::components::Tone;
    match &draft.save {
        RoleSave::Failed(message) => Some(
            notice(Tone::Danger, message.clone(), bump)
                .debug_selector(|| "role-save-error".to_owned()),
        ),
        RoleSave::Accepted { unread: true, .. } => {
            let key = role_key.to_owned();
            Some(
                notice(
                    Tone::Warn,
                    "These rules were saved, but could not be loaded back.",
                    bump,
                )
                .child(
                    components::secondary_button("role-save-reread", "Try again")
                        .debug_selector(|| "role-save-reread".to_owned())
                        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
                            retry_read_back(s, &key, cx);
                        })),
                ),
            )
        }
        _ => None,
    }
}
