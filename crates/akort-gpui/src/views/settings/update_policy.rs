//! Edits to the host's update policy, one at a time and always on top of the host's own copy.

use std::collections::HashMap;

use akort_client::AkortStore;

use super::*;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UpdatePolicyPatch {
    pub auto_check: Option<bool>,
    pub auto_stage: Option<bool>,
    pub channel: Option<v1::UpdateChannel>,
    pub drain_grace_secs: Option<u32>,
}

fn default_update_policy() -> v1::UpdatePolicy {
    v1::UpdatePolicy {
        auto_check: true,
        auto_stage: true,
        channel: Some(v1::UpdateChannel::Stable as i32),
        drain_grace_secs: DEFAULT_DRAIN_GRACE_SECS,
        manifest_url: None,
    }
}

pub fn build_updated_policy(
    current: Option<&v1::UpdatePolicy>,
    patch: UpdatePolicyPatch,
) -> v1::UpdatePolicy {
    let mut policy = current.cloned().unwrap_or_else(default_update_policy);
    if let Some(auto_check) = patch.auto_check {
        policy.auto_check = auto_check;
    }
    if let Some(auto_stage) = patch.auto_stage {
        policy.auto_stage = auto_stage;
    }
    if let Some(channel) = patch.channel {
        policy.channel = Some(channel as i32);
    }
    if let Some(grace) = patch.drain_grace_secs {
        policy.drain_grace_secs = grace;
    }
    policy.manifest_url = current.and_then(|current| current.manifest_url.clone());
    policy
}

/// The running policy edit of one window, or why the last one failed.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UpdatePolicyEdit {
    pub pending: bool,
    pub error: Option<String>,
}

#[derive(Default)]
struct UpdatePolicyEdits(HashMap<EntityId, UpdatePolicyEdit>);

impl Global for UpdatePolicyEdits {}

pub fn update_policy_edit(session_id: EntityId, cx: &App) -> UpdatePolicyEdit {
    cx.try_global::<UpdatePolicyEdits>()
        .and_then(|edits| edits.0.get(&session_id))
        .cloned()
        .unwrap_or_default()
}

fn edit_mut(session_id: EntityId, cx: &mut App) -> &mut UpdatePolicyEdit {
    cx.default_global::<UpdatePolicyEdits>()
        .0
        .entry(session_id)
        .or_default()
}

/// Reads the host's policy, applies `patch` to it, writes it back and reads the result.
async fn write_patch(store: AkortStore, patch: UpdatePolicyPatch) -> Result<(), String> {
    let status = store.refresh_update_status().await.map_err(|error| {
        tracing::warn!(%error, "update policy was not read before an edit");
        "Your change was not saved: the host's current settings could not be read.".to_owned()
    })?;
    let Some(current) = status.policy else {
        return Err(
            "Your change was not saved: the host did not report its update settings.".to_owned(),
        );
    };
    let receipt = store
        .set_update_policy(build_updated_policy(Some(&current), patch))
        .await
        .map_err(|error| {
            tracing::warn!(%error, "update policy write failed");
            "The host did not confirm your change. Refresh to see its current settings.".to_owned()
        })?;
    if let ReceiptOutcome::Rejected(message) | ReceiptOutcome::Failed(message) =
        classify_receipt("update policy", &receipt)
    {
        return Err(format!("Your change was not saved: {message}."));
    }
    store.refresh_update_status().await.map_err(|error| {
        tracing::warn!(%error, "update policy was not read back after an edit");
        "Your change was saved but could not be read back. Refresh to see it.".to_owned()
    })?;
    Ok(())
}

/// Starts one policy edit; ignored while another is running, when the controls are locked.
pub fn trigger_update_policy_edit(
    session: &DesktopSession,
    patch: UpdatePolicyPatch,
    cx: &mut Context<DesktopSession>,
) {
    let session_id = cx.entity_id();
    let edit = edit_mut(session_id, cx);
    if edit.pending {
        return;
    }
    *edit = UpdatePolicyEdit {
        pending: true,
        error: None,
    };
    let handle = session.rt.spawn(write_patch(session.store.clone(), patch));
    cx.spawn(async move |this, cx| {
        let outcome = handle.await;
        this.update(cx, |_, cx| {
            let error = match outcome {
                Ok(result) => result.err(),
                Err(join) => {
                    tracing::warn!(error = %join, "update policy edit stopped");
                    Some("The change stopped before the host confirmed it.".to_owned())
                }
            };
            *edit_mut(session_id, cx) = UpdatePolicyEdit {
                pending: false,
                error,
            };
            cx.notify();
        })
        .ok();
    })
    .detach();
    cx.notify();
}
