//! Edits to the host's update policy.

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
