//! Role rules for the capture boards; the simulated host starts without any.

use akort_client::shadow::atlas::{
    ENV_LOCAL, ENV_STUDIO, HARNESS_ANTIGRAVITY, HARNESS_CLAUDE, HARNESS_CODEX, HARNESS_LOCAL_V1,
    MODEL_CLAUDE_OPUS, MODEL_GPT5, MODEL_NEON, MODEL_QWEN, POOL_ANTIGRAVITY, POOL_CLAUDE,
    POOL_CODEX_ATLAS, POOL_STUDIO_GPU,
};
use akort_client::{AkortStore, ClientError};

use super::{DesktopSession, ReceiptOutcome, classify_receipt};
use crate::v1;

/// Harness, model and pool of a route; the Studio GPU is the only one on another machine.
type Route = (&'static str, &'static str, &'static str);

const OPUS: Route = (HARNESS_CLAUDE, MODEL_CLAUDE_OPUS, POOL_CLAUDE);
const GPT5: Route = (HARNESS_CODEX, MODEL_GPT5, POOL_CODEX_ATLAS);
const NEON: Route = (HARNESS_ANTIGRAVITY, MODEL_NEON, POOL_ANTIGRAVITY);
const QWEN: Route = (HARNESS_LOCAL_V1, MODEL_QWEN, POOL_STUDIO_GPU);

const ROLES: [(&str, &[Route]); 5] = [
    ("coordinator", &[OPUS]),
    ("lead", &[OPUS, GPT5]),
    ("implementer", &[GPT5, OPUS]),
    ("reviewer", &[GPT5, OPUS, NEON, QWEN]),
    ("tester", &[GPT5]),
];

impl DesktopSession {
    /// Stores a few role rules on the simulated host. A real host is never written to.
    pub(super) fn seed_shadow_role_rules(&mut self) {
        if !self.is_shadow() {
            tracing::warn!("role rules are only seeded on the simulated host; nothing was written");
            return;
        }
        if tokio::runtime::Handle::try_current().is_ok() {
            tracing::warn!("role rules cannot be seeded from inside the runtime");
            return;
        }
        let store = self.store.clone();
        if let Err(error) = self.rt.block_on(seed(&store)) {
            tracing::warn!(%error, "the capture's role rules were not stored");
        }
        self.snapshot = self.store.snapshot();
    }
}

async fn seed(store: &AkortStore) -> Result<(), ClientError> {
    for (role, routes) in ROLES {
        let routes: Vec<v1::RouteTarget> = routes.iter().copied().map(route_target).collect();
        let entries = routes
            .iter()
            .zip(1u64..)
            .map(|(route, ordinal)| v1::FallbackEntry {
                r#ref: None,
                ordinal,
                route: Some(route.clone()),
                trigger_override: None,
            })
            .collect();
        let policy = v1::FallbackPolicy {
            r#ref: Some(v1::Ref {
                kind: "policy".to_owned(),
                id: format!("policy-role-{role}"),
                revision: 0,
                environment_id: ENV_LOCAL.to_owned(),
            }),
            scope: Some(v1::fallback_policy::Scope::RoleKey(role.to_owned())),
            primary: routes.first().cloned(),
            chain: None,
            trigger: Some(v1::FallbackTrigger {
                on_macro_quota: true,
                on_provider_outage_after_secs: Some(60),
                on_model_error: false,
                on_offline_use_local: false,
            }),
            failback: Some(v1::FailbackPolicy::FailbackNewAgentsImmediately as i32),
        };
        accepted(&store.set_fallback_policy(policy, entries).await?)?;
    }
    let ask_for_opus = v1::ModelApprovalPolicy {
        role_key: "implementer".to_owned(),
        model_key: MODEL_CLAUDE_OPUS.to_owned(),
        require_owner_approval: true,
        min_remaining_quota_pct: Some(20),
        policy_revision: 1,
    };
    accepted(&store.set_model_approval_policy(ask_for_opus).await?)?;
    for (role, routes) in ROLES {
        for (_, model, _) in routes {
            store.model_approval_policy(role, model).await?;
        }
    }
    store.refresh_policies().await?;
    Ok(())
}

fn accepted(receipt: &v1::Receipt) -> Result<(), ClientError> {
    match classify_receipt("capture role rules", receipt) {
        ReceiptOutcome::Accepted | ReceiptOutcome::Completed => Ok(()),
        ReceiptOutcome::Rejected(message) | ReceiptOutcome::Failed(message) => {
            Err(ClientError::InvalidArgument(message))
        }
    }
}

fn route_target((harness, model, pool): Route) -> v1::RouteTarget {
    let remote = pool == POOL_STUDIO_GPU;
    let mode = if remote {
        v1::RouteExecutionMode::RemoteInferenceLocalExecution
    } else {
        v1::RouteExecutionMode::LocalExecution
    };
    v1::RouteTarget {
        environment_id: if remote { ENV_STUDIO } else { ENV_LOCAL }.to_owned(),
        harness_key: harness.to_owned(),
        model_key: model.to_owned(),
        pool_key: pool.to_owned(),
        effort_key: None,
        execution_mode: Some(mode as i32),
    }
}
