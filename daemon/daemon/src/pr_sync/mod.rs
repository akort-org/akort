// SPDX-License-Identifier: AGPL-3.0-only
//! PR forge decisions of the plan-engine crate, plus the poller and the outbox that need a daemon.

pub mod github;

pub use crate::bound::forge_outbox::{
    drain_default_github_outbox, drain_forge_outbox, has_active_poller, host_vault,
};
pub use crate::pr_poller::{
    PrSync, forge_credential_status, observe, observe_with_files, provision_forge_tokens, spawn,
    spawn_github,
};
pub use akort_daemon_plan_engine::pr_sync::{
    BASE_BACKOFF, ForgeApprovePayload, ForgeChangedFile, ForgeCheck, ForgeClient,
    ForgeCredentialSource, ForgeCredentialStatus, ForgeError, ForgeHunk, ForgeMergeOutcome,
    ForgeOutboxReport, ForgePr, ForgePrState, ForgeReplyPayload, ForgeResolvePayload, ForgeToken,
    GITHUB, MAX_BACKOFF, MIN_POLL_INTERVAL, OUTBOX_KIND_FORGE_APPROVE, OUTBOX_KIND_FORGE_REPLY,
    OUTBOX_KIND_FORGE_RESOLVE, OUTBOX_KIND_LAND_LANE, OUTBOX_KIND_RETRY_LANDING, Observed,
    RunReport, SECONDARY_LIMIT_FLOOR, check_id, clear_pr_files, is_forge_outbox_kind,
    is_valid_env_name, is_valid_secret_path, legacy_check_id, rate_limited, token_key,
    validate_token, wake_forge_outbox,
};

pub mod repo {
    pub use akort_daemon_plan_engine::pr_sync::repo::github_slug;
}
